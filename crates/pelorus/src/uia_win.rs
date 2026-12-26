/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! UI Automation asked for a window's controls, which [`crate::uia`] makes a tree of.
//!
//! Every question crosses to the program that owns the window, so a control's children come with
//! everything said of them in one answer (a cache request). The questions are asked on a thread of
//! their own: a program that hangs holds that thread until Windows gives the question up
//! ([`ANSWER`]), and never the caller, who is told after [`PATIENCE`].

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationValuePattern, TreeScope_Children,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_HasKeyboardFocusPropertyId,
    UIA_HelpTextPropertyId, UIA_IsEnabledPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
    UIA_IsRangeValuePatternAvailablePropertyId, UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId, UIA_IsValuePatternAvailablePropertyId,
    UIA_NamePropertyId, UIA_PROPERTY_ID, UIA_RangeValueValuePropertyId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_TextPatternId, UIA_ToggleToggleStatePropertyId,
    UIA_ValueIsReadOnlyPropertyId, UIA_ValuePatternId,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::core::Error;

use crate::element::{Element, Miss, Rect};
use crate::uia::{self, Node, Source, TEXT_LIMIT};

/// How long a program may take over one question.
const ANSWER: Duration = Duration::from_secs(1);

/// How long the questions of one window go on, after which what was read is the answer.
const READ: Duration = Duration::from_secs(4);

/// How long the caller waits: the last question may begin just as the time is over.
const PATIENCE: Duration = Duration::from_secs(6);

/// What a control is asked for. No value is among them: a password's would come with the others'.
const TOLD: [UIA_PROPERTY_ID; 19] = [
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_HelpTextPropertyId,
    UIA_IsEnabledPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_IsRangeValuePatternAvailablePropertyId,
    UIA_RangeValueValuePropertyId,
    UIA_IsValuePatternAvailablePropertyId,
    UIA_ValueIsReadOnlyPropertyId,
];

/// The controls of the window `window`, at most `budget` of them, in the screen's pixels.
///
/// # Errors
/// [`Miss::Hung`] where the program does not answer, [`Miss::Absent`] where it says nothing.
pub fn window_tree(window: isize, budget: usize) -> Result<Element, Miss> {
    let (answer, answered) = mpsc::channel();
    let reader = std::thread::Builder::new().name("pelorus-uia".into());
    let started = reader.spawn(move || {
        let _ = answer.send(read(HWND(window as *mut _), budget));
    });
    started.map_err(|_| Miss::Absent)?;
    match answered.recv_timeout(PATIENCE) {
        Ok(Ok(Some(tree))) => Ok(tree),
        Ok(Ok(None)) => Err(Miss::Absent),
        Ok(Err(error)) => {
            log::debug!(target: "pelorus", "UI Automation read no window: {error}");
            Err(Miss::Absent)
        }
        Err(_) => Err(Miss::Hung),
    }
}

/// COM on a thread that does nothing else, until the value drops.
struct Apartment;

impl Apartment {
    fn enter() -> Result<Self, Error> {
        // SAFETY: ended by `Drop` on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: entered on this thread, and every interface is given back before.
        unsafe { CoUninitialize() };
    }
}

/// Read a window on a thread of its own.
fn read(window: HWND, budget: usize) -> Result<Option<Element>, Error> {
    let _com = Apartment::enter()?;
    // SAFETY: a setting of this thread's: rectangles in the monitors' own pixels.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let program = Program::new()?;
    // SAFETY: a window that is gone is an error, and the request is this thread's.
    let root = unsafe {
        let root = program.automation.ElementFromHandle(window)?;
        root.BuildUpdatedCache(&program.request)
    }?;
    Ok(uia::read(&program, &root, budget))
}

/// The program behind a window, as UI Automation reaches it.
struct Program {
    automation: IUIAutomation2,
    /// What is told of a control in the answer that names it.
    request: IUIAutomationCacheRequest,
    /// The controls a user would call controls, not what they are drawn with.
    shown: IUIAutomationCondition,
    until: Instant,
}

impl Program {
    fn new() -> Result<Self, Error> {
        let limit = ANSWER.as_millis() as u32;
        // SAFETY: the class is the system's, and the interfaces are used on this thread alone.
        unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            // Without them the caller's own patience ends the wait.
            let _ = automation.SetConnectionTimeout(limit);
            let _ = automation.SetTransactionTimeout(limit);
            let request = automation.CreateCacheRequest()?;
            for property in TOLD {
                request.AddProperty(property)?;
            }
            Ok(Self {
                shown: automation.ControlViewCondition()?,
                automation,
                request,
                until: Instant::now() + READ,
            })
        }
    }
}

/// What the last answer said of a control; `None` where it did not, or not in these terms.
fn told<T: for<'a> TryFrom<&'a VARIANT>>(
    item: &IUIAutomationElement,
    what: UIA_PROPERTY_ID,
) -> Option<T> {
    // SAFETY: reads what the answer brought, on the thread it came to.
    let value = unsafe { item.GetCachedPropertyValue(what) }.ok()?;
    T::try_from(&value).ok()
}

impl Source for Program {
    type Item = IUIAutomationElement;

    fn node(&self, item: &IUIAutomationElement) -> Option<Node> {
        // A control that cannot do a thing has a value for its state all the same.
        let state = |can, what| told::<bool>(item, can).unwrap_or(false).then_some(what);
        // SAFETY: every call reads what the last answer brought, on the thread it came to.
        let (kind, name, help, bounds) = unsafe {
            (
                item.CachedControlType().ok()?.0,
                item.CachedName().unwrap_or_default().to_string(),
                item.CachedHelpText().unwrap_or_default().to_string(),
                item.CachedBoundingRectangle().unwrap_or_default(),
            )
        };
        let RECT {
            left,
            top,
            right,
            bottom,
        } = bounds;
        Some(Node {
            kind,
            name,
            help,
            enabled: told(item, UIA_IsEnabledPropertyId).unwrap_or(true),
            focused: told(item, UIA_HasKeyboardFocusPropertyId).unwrap_or(false),
            offscreen: told(item, UIA_IsOffscreenPropertyId).unwrap_or(false),
            // One that does not say is taken for one.
            password: told(item, UIA_IsPasswordPropertyId).unwrap_or(true),
            invokes: told(item, UIA_IsInvokePatternAvailablePropertyId).unwrap_or(false),
            takes_text: state(
                UIA_IsValuePatternAvailablePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
            )
            .and_then(|what| told(item, what))
                == Some(false),
            toggle: state(
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_ToggleToggleStatePropertyId,
            )
            .and_then(|what| told(item, what)),
            selected: state(
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
            )
            .and_then(|what| told(item, what)),
            expand: state(
                UIA_IsExpandCollapsePatternAvailablePropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
            )
            .and_then(|what| told(item, what)),
            number: state(
                UIA_IsRangeValuePatternAvailablePropertyId,
                UIA_RangeValueValuePropertyId,
            )
            .and_then(|what| told(item, what)),
            bounds: Rect {
                x: left,
                y: top,
                w: right - left,
                h: bottom - top,
            },
        })
    }

    fn children(&self, item: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
        // SAFETY: the interfaces are this thread's; a control that is gone is an error.
        unsafe {
            let found = item.FindAllBuildCache(TreeScope_Children, &self.shown, &self.request);
            let Ok(children) = found else {
                return Vec::new();
            };
            (0..children.Length().unwrap_or(0))
                .filter_map(|at| children.GetElement(at).ok())
                .collect()
        }
    }

    fn text(&self, item: &IUIAutomationElement) -> Option<String> {
        // SAFETY: as above. A text of any length is asked for its start alone where it can be.
        unsafe {
            let text = item.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId);
            match text.and_then(|text| text.DocumentRange()) {
                Ok(range) => Some(range.GetText(TEXT_LIMIT as i32).ok()?.to_string()),
                Err(_) => self.value(item),
            }
        }
    }

    fn value(&self, item: &IUIAutomationElement) -> Option<String> {
        // SAFETY: as above.
        unsafe {
            let value = item.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId);
            Some(value.ok()?.CurrentValue().ok()?.to_string())
        }
    }

    fn late(&self) -> bool {
        Instant::now() >= self.until
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Sender;

    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, ES_PASSWORD, GetMessageW, MSG, PostThreadMessageW,
        WINDOW_STYLE, WM_QUIT, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    use super::*;

    /// A window with a button and a password field, whose thread answers or sleeps; the
    /// three handles and the thread are told to `told`.
    fn window(answers: bool, told: &Sender<([isize; 3], u32)>) {
        let part = |class: PCWSTR, text: PCWSTR, style: WINDOW_STYLE, y: i32, parent| {
            // SAFETY: classes of the system's, the parent a window of this thread.
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    class,
                    text,
                    style | WS_VISIBLE,
                    40,
                    y,
                    300,
                    60,
                    parent,
                    None,
                    None,
                    None,
                )
            }
            .unwrap()
        };
        let top = part(w!("#32770"), w!("Log in"), WS_OVERLAPPEDWINDOW, 50, None);
        let button = part(w!("BUTTON"), w!("Go on"), WS_CHILD, 0, Some(top));
        let password = WINDOW_STYLE(ES_PASSWORD as u32) | WS_CHILD;
        let field = part(w!("EDIT"), w!("hunter2"), password, 70, Some(top));
        let parts = [top, button, field].map(|part| part.0 as isize);
        // SAFETY: only asks for the thread's number.
        told.send((parts, unsafe { GetCurrentThreadId() })).unwrap();
        if !answers {
            std::thread::sleep(PATIENCE * 2);
            return;
        }
        let mut message = MSG::default();
        // SAFETY: the thread's own queue, until it is told to quit.
        unsafe {
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                DispatchMessageW(&message);
            }
        }
    }

    #[test]
    fn a_window_is_read_and_never_its_password() {
        let (told, tell) = mpsc::channel();
        let owner = std::thread::spawn(move || window(true, &told));
        let (parts, thread) = tell.recv().unwrap();
        let read = parts.map(|part| window_tree(part, 100));
        // SAFETY: the thread is one of the test's, waiting for its messages.
        unsafe { PostThreadMessageW(thread, WM_QUIT, Default::default(), Default::default()) }
            .unwrap();
        owner.join().unwrap();
        let [top, button, field] = read.map(Result::unwrap);
        assert_eq!(top.name, "Log in");
        assert_eq!(
            (button.role.as_str(), button.name.as_str()),
            ("button", "Go on")
        );
        let place = button.bounds.unwrap();
        assert_eq!((place.w, place.h), (300, 60));
        assert_eq!(field.role, "password text");
        for tree in [top, field] {
            let tree = format!("{tree:?}");
            assert!(!tree.contains("hunter2"), "{tree}");
        }
    }

    #[test]
    fn a_program_that_hangs_holds_the_caller_no_longer_than_its_patience() {
        let (told, tell) = mpsc::channel();
        std::thread::spawn(move || window(false, &told));
        let ([handle, ..], _) = tell.recv().unwrap();
        let asked = Instant::now();
        assert!(window_tree(handle, 100).is_err());
        assert!(asked.elapsed() < PATIENCE + ANSWER);
    }
}
