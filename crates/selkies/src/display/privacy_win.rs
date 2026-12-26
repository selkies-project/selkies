/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The privacy screen (`privacy_screen`): while a page streams, the host's own monitors are black
//! and its keyboard and mouse do nothing, though the stream shows the desktop as it is.
//!
//! One window covers every monitor, and Windows leaves it out of whatever captures the desktop. It
//! lets clicks through, and says so in its style, which also keeps browsers from taking what lies
//! under it for hidden and no longer drawing it. Hooks drop what the keyboard and the mouse do
//! unless a program injected it, as the server does; what they release passes, so that nothing held
//! as the screen went black stays down.
//!
//! Window and hooks belong to one thread and go with it, so a server that ends in any way leaves
//! neither behind, and Windows keeps Ctrl+Alt+Del from every hook. The lock screen and the prompts
//! for administrator rights are on a desktop of their own, which this window is not on.

use std::sync::mpsc;
use std::thread::JoinHandle;

use log::{info, warn};
use parking_lot::Mutex;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    LLMHF_INJECTED, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowsHookExW, UnhookWindowsHookEx, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOWS_HOOK_ID, WM_DISPLAYCHANGE, WM_KEYUP, WM_LBUTTONUP, WM_MBUTTONUP, WM_QUIT, WM_RBUTTONUP,
    WM_SYSKEYUP, WM_TIMER, WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::settings::settings;

/// The build of Windows from which a window can be left out of a capture. One before it blackens
/// the capture too, and says nothing of it.
const LEAVES_OUT: u32 = 19_041;

const CLASS: PCWSTR = w!("SelkiesPrivacyScreen");

/// How often the window goes back above others that ask to be on top as well, in milliseconds.
const ON_TOP_EVERY: u32 = 1000;

enum Screen {
    Clear,
    Covered {
        _cover: Cover,
    },
    /// Windows refused, which is said once for the pages that stream now.
    Refused,
}

static SCREEN: Mutex<Screen> = Mutex::new(Screen::Clear);

/// Cover the monitors where the operator asked for it and they are not covered yet.
pub fn cover() {
    if !settings().privacy_screen().on {
        return;
    }
    let mut screen = SCREEN.lock();
    if !matches!(*screen, Screen::Clear) {
        return;
    }
    *screen = match Cover::new() {
        Ok(cover) => {
            info!(target: "display", "The host's monitors are black and its keyboard and mouse have no effect while a page streams (privacy_screen).");
            Screen::Covered { _cover: cover }
        }
        Err(error) => {
            warn!(target: "display", "No privacy screen: {error}. The host's monitors show the session, and its keyboard and mouse work.");
            Screen::Refused
        }
    };
}

/// Clear the monitors, with no page left.
pub fn uncover() {
    let before = std::mem::replace(&mut *SCREEN.lock(), Screen::Clear);
    if matches!(before, Screen::Covered { .. }) {
        info!(target: "display", "The host's monitors and its own input are back.");
    }
}

/// The black window and the hooks, there until this is dropped.
struct Cover {
    /// The thread both are of, by the number messages reach it under.
    id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Cover {
    fn new() -> Result<Self, String> {
        let build = build();
        if build < LEAVES_OUT {
            return Err(format!(
                "it takes Windows 10 version 2004, build {LEAVES_OUT}, and this is build {build}"
            ));
        }
        let (ready, told) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("privacy".into())
            .spawn(move || run(&ready))
            .map_err(|error| error.to_string())?;
        match told.recv() {
            Ok(Ok(id)) => Ok(Self {
                id,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("its thread ended".into()),
        }
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        // SAFETY: a message to a thread by its number; one that ended takes none.
        let _ = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The build of this Windows; 0 where it does not say.
fn build() -> u32 {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure says its own size.
    match unsafe { RtlGetVersion(&mut version) } {
        status if status.is_ok() => version.dwBuildNumber,
        _ => 0,
    }
}

/// Whether what a local device does is dropped, by the window message it would become: all but
/// letting go of a key or a button.
fn dropped(message: u32, injected: bool) -> bool {
    let released = matches!(
        message,
        WM_KEYUP | WM_SYSKEYUP | WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP
    );
    !injected && !released
}

/// A hook, there until this is dropped.
struct Hook(HHOOK);

impl Hook {
    fn new(
        kind: WINDOWS_HOOK_ID,
        module: HINSTANCE,
        of: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
    ) -> windows::core::Result<Self> {
        // SAFETY: the procedure is of this module and lives as long as it.
        unsafe { SetWindowsHookExW(kind, Some(of), Some(module), 0) }.map(Self)
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: the hook made in `new`, taken away once.
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
    }
}

/// The window, there until this is dropped by the thread that made it.
struct Window(HWND);

impl Window {
    /// The window, not shown yet.
    fn new(module: HINSTANCE) -> windows::core::Result<Self> {
        let style =
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        // SAFETY: the class and its procedure live as long as the module; a class that is there
        // already is this one. The window is destroyed once by its owner.
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                lpszClassName: CLASS,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            RegisterClassW(&class);
            let title = w!("Selkies privacy screen");
            let window = CreateWindowExW(
                style,
                CLASS,
                title,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module),
                None,
            )?;
            let window = Self(window);
            SetLayeredWindowAttributes(window.0, COLORREF(0), 255, LWA_ALPHA)?;
            Ok(window)
        }
    }

    /// Have Windows leave the window out of whatever captures the desktop.
    fn leave_out(&self) -> windows::core::Result<()> {
        // SAFETY: the window is this process's.
        unsafe { SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE) }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the window made in `new`, by this thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Lay the window over every monitor there is, above the other windows.
fn lay(window: HWND) -> windows::core::Result<()> {
    // SAFETY: numbers of the system's, and a window of this thread's.
    unsafe {
        SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    }
}

/// Have the window and the hooks until the thread is told to quit; `ready` learns the thread's
/// number once they are in force, or why they are not.
fn run(ready: &mpsc::Sender<Result<u32, String>>) {
    let up = || -> Result<(Window, [Hook; 2]), String> {
        let failed = |what: &str| {
            let what = what.to_string();
            move |error: windows::core::Error| format!("{what}: {}", error.message())
        };
        // SAFETY: calls on this thread, and the handle of this very module.
        let module = unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            HINSTANCE(GetModuleHandleW(None).map_err(failed("no module"))?.0)
        };
        let window = Window::new(module).map_err(failed("no window"))?;
        let out = window.leave_out();
        out.map_err(failed("the stream would go black too"))?;
        // Before the screen goes black: one that can be typed into blind is worse than none.
        let hooks = [
            Hook::new(WH_KEYBOARD_LL, module, keyboard).map_err(failed("no keyboard hook"))?,
            Hook::new(WH_MOUSE_LL, module, mouse).map_err(failed("no mouse hook"))?,
        ];
        lay(window.0).map_err(failed("the window was not shown"))?;
        // SAFETY: a timer of this thread's window, which goes with it.
        unsafe { SetTimer(Some(window.0), 1, ON_TOP_EVERY, None) };
        Ok((window, hooks))
    };
    let held = match up() {
        Ok(held) => held,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // SAFETY: the messages of this thread; the hooks are called from within the wait for one.
    unsafe {
        let _ = ready.send(Ok(GetCurrentThreadId()));
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
    drop(held);
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if matches!(message, WM_TIMER | WM_DISPLAYCHANGE) {
        let _ = lay(window);
        return LRESULT(0);
    }
    // SAFETY: the message as it came.
    unsafe { DefWindowProcW(window, message, w, l) }
}

unsafe extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: with this code Windows hands over the event the pointer is to.
    let injected = || unsafe {
        (*(l.0 as *const KBDLLHOOKSTRUCT))
            .flags
            .contains(LLKHF_INJECTED)
    };
    hooked(code, w, l, injected)
}

unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: as for the keyboard.
    let injected = || unsafe { (*(l.0 as *const MSLLHOOKSTRUCT)).flags & LLMHF_INJECTED != 0 };
    hooked(code, w, l, injected)
}

/// Answer a hook: 1 for an event that goes no further.
fn hooked(code: i32, w: WPARAM, l: LPARAM, injected: impl FnOnce() -> bool) -> LRESULT {
    if code == HC_ACTION as i32 && dropped(w.0 as u32, injected()) {
        return LRESULT(1);
    }
    // SAFETY: the event as it came.
    unsafe { CallNextHookEx(None, code, w, l) }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, WM_KEYDOWN, WM_LBUTTONDOWN,
        WM_MOUSEMOVE, WM_MOUSEWHEEL,
    };

    use super::*;

    #[test]
    fn local_input_is_dropped_but_what_lets_go() {
        for message in [WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL] {
            assert!(dropped(message, false));
            assert!(!dropped(message, true), "the server's own");
        }
        for message in [WM_KEYUP, WM_SYSKEYUP, WM_LBUTTONUP, WM_XBUTTONUP] {
            assert!(!dropped(message, false));
        }
    }

    fn there() -> Option<HWND> {
        unsafe { FindWindowW(CLASS, None) }.ok()
    }

    /// The window lies over every monitor and passes clicks on, and the hooks go in. A cover that
    /// Windows takes is there until it is dropped, and one it does not take leaves nothing behind.
    /// One test, since both look for the one window.
    #[test]
    fn a_cover_comes_and_goes() {
        let module = HINSTANCE(unsafe { GetModuleHandleW(None) }.unwrap().0);
        // A session without a desktop makes no window.
        let Ok(window) = Window::new(module) else {
            return eprintln!("no window here");
        };
        lay(window.0).unwrap();
        let mut at = Default::default();
        unsafe { GetWindowRect(window.0, &mut at) }.unwrap();
        let all = [SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN].map(|m| unsafe { GetSystemMetrics(m) });
        assert_eq!([at.right - at.left, at.bottom - at.top], all);
        let style = unsafe { GetWindowLongW(window.0, GWL_EXSTYLE) }.cast_unsigned();
        assert_ne!(style & WS_EX_TRANSPARENT.0, 0);
        for (kind, of) in [
            (
                WH_KEYBOARD_LL,
                keyboard as unsafe extern "system" fn(_, _, _) -> _,
            ),
            (WH_MOUSE_LL, mouse),
        ] {
            drop(Hook::new(kind, module, of).unwrap());
        }
        drop(window);
        assert!(there().is_none());

        match Cover::new() {
            Ok(cover) => {
                assert!(there().is_some());
                drop(cover);
            }
            Err(error) => eprintln!("no cover here: {error}"),
        }
        assert!(there().is_none());
    }
}
