/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session as Pelorus asks it, on Windows: the desktop for its windows, UI Automation for their
//! controls, and `cmd` for a command.
//!
//! Windows has its own window manager and shell, which are asked and told like any program asks
//! them. Everything is in the monitors' own pixels, so an output's scale is 1 here. A window's
//! rectangle is its whole frame without the shadow, since the buttons of the title bar are
//! controls of the program's as the others are.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use ::pelorus::{Element, Miss, Placement, uia_win};
use pixelflux::wm::{
    DesktopView, OutputInfo, Rect, Request, States, WindowId, WindowInfo, WindowType, WindowView,
};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWINDOWATTRIBUTE, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, NULLREGION, RGN_ERROR};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_MOUSE, SendInput};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic,
    IsWindowVisible, IsZoomed, PostMessageW, SHOW_WINDOW_CMD, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SetForegroundWindow, ShowWindowAsync, WINDOW_EX_STYLE, WM_CLOSE, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::surfaces::Shell;
use super::{TREE_BUDGET, Unreadable};

/// Why there is no view of the desktop, as a caller is told.
pub const NO_VIEW: &str = "No monitor shows the desktop";

/// What a caller could change about it.
pub const NO_VIEW_HINT: &str = "";

/// The most characters of a window's title read.
const TITLE_LIMIT: usize = 512;

/// The monitors' own pixels for the calling thread until the guard drops.
struct Physical(DPI_AWARENESS_CONTEXT);

impl Physical {
    fn enter() -> Self {
        // SAFETY: a setting of the calling thread's, put back by `Drop`.
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for Physical {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: the context this thread had.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

/// A window by its number: a handle has 32 bits that count, and is told apart by them.
fn handle(id: WindowId) -> HWND {
    HWND(id as i32 as isize as *mut _)
}

fn number(window: HWND) -> WindowId {
    window.0 as usize as u32
}

/// Append one window to the vector `data` points at.
unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `windows` hands its vector over for the length of the enumeration.
    unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(window);
    true.into()
}

/// The most windows walked, since one that moves in the stack meanwhile may be met again.
const MOST_WALKED: usize = 10_000;

/// Every top-level window of the desktop, top of the stack first.
fn windows() -> Vec<HWND> {
    let mut found: Vec<HWND> = Vec::new();
    // SAFETY: the callback runs within the call, on the vector it borrows.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM((&raw mut found) as isize)) };
    // It leaves out what the shell has above the programs: the Start menu, the search, and the
    // taskbar while one of them is open. The search for a window by name goes through these too.
    // SAFETY: each call names a window or none, and one that has gone ends the walk.
    let below = |last| unsafe { FindWindowExW(None, last, PCWSTR::null(), PCWSTR::null()) }.ok();
    let mut all: Vec<HWND> = Vec::new();
    for window in std::iter::successors(below(None), |last| below(Some(*last))).take(MOST_WALKED) {
        if !found.contains(&window) && !all.contains(&window) {
            all.push(window);
        }
    }
    all.append(&mut found);
    all
}

/// What the compositor says of a window.
fn attribute<T: Default>(window: HWND, which: DWMWINDOWATTRIBUTE) -> Option<T> {
    let mut value = T::default();
    // SAFETY: the call writes the value whose size it is told.
    unsafe {
        DwmGetWindowAttribute(
            window,
            which,
            (&raw mut value).cast(),
            size_of::<T>() as u32,
        )
    }
    .ok()?;
    Some(value)
}

/// What a call that fills a buffer of UTF-16 wrote of it.
fn text(size: usize, fill: impl FnOnce(&mut [u16]) -> i32) -> String {
    let mut units = vec![0; size];
    let length = usize::try_from(fill(&mut units)).unwrap_or(0);
    String::from_utf16_lossy(units.get(..length).unwrap_or_default())
}

/// The name of a process's program, without its folder and `.exe`.
fn program(pid: u32) -> String {
    let mut path = [0; 1024];
    let mut length = path.len() as u32;
    // SAFETY: the handle is closed here, and the buffer is as long as said.
    let named = unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let buffer = PWSTR(path.as_mut_ptr());
        let named =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer, &mut length).is_ok();
        let _ = CloseHandle(process);
        named
    };
    let path = path.get(..length as usize).filter(|_| named);
    PathBuf::from(OsString::from_wide(path.unwrap_or_default()))
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What a window is by its class, and the name of one that has no title but is known.
fn kind(class: &str) -> (WindowType, &'static str) {
    match class {
        "Progman" | "WorkerW" => (WindowType::Desktop, ""),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => (WindowType::Normal, "Taskbar"),
        "#32768" => (WindowType::PopupMenu, "Menu"),
        "ComboLBox" => (WindowType::Combo, ""),
        "tooltips_class32" | "Xaml_WindowedPopupClass_Tooltip" => (WindowType::Tooltip, ""),
        "#32770" => (WindowType::Dialog, ""),
        _ => (WindowType::Normal, ""),
    }
}

fn rect(of: RECT) -> Rect {
    Rect::new(of.left, of.top, of.right - of.left, of.bottom - of.top)
}

/// A window as the rest of Pelorus knows one; `None` for one nobody sees or can click: hidden, on
/// another virtual desktop, without a size, one that lets the pointer through, or one of the process
/// `own`, the server's.
fn view(window: HWND, outputs: &[OutputInfo], own: u32) -> Option<WindowView> {
    // SAFETY: every call reads what the system keeps of the window and asks its program nothing,
    // so none waits for it; one that is gone is an error or a zero.
    let (style, title, class, pid, minimized, maximized) = unsafe {
        if !IsWindowVisible(window).as_bool()
            || attribute::<u32>(window, DWMWA_CLOAKED).unwrap_or(0) != 0
        {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        (
            WINDOW_EX_STYLE(GetWindowLongPtrW(window, GWL_EXSTYLE) as u32),
            text(TITLE_LIMIT, |units| GetWindowTextW(window, units)),
            text(256, |units| GetClassNameW(window, units)),
            pid,
            IsIconic(window).as_bool(),
            IsZoomed(window).as_bool(),
        )
    };
    let (window_type, name) = kind(&class);
    let title = if title.trim().is_empty() {
        name.to_string()
    } else {
        title
    };
    let through = style.contains(WS_EX_LAYERED | WS_EX_TRANSPARENT);
    let helper =
        title.is_empty() && window_type == WindowType::Normal && style.contains(WS_EX_TOOLWINDOW);
    let whole = || {
        let mut bounds = RECT::default();
        // SAFETY: the call writes the rectangle it is handed.
        unsafe { GetWindowRect(window, &mut bounds) }.ok()?;
        Some(rect(bounds))
    };
    // Outside its region a window is neither seen nor clicked: the Start menu's window spans the
    // monitor, and the region of the search is empty while it takes the keys for the Start menu.
    let mut region = RECT::default();
    // SAFETY: the call writes the rectangle it is handed.
    let rect = match unsafe { GetWindowRgnBox(window, &mut region) } {
        NULLREGION => return None,
        RGN_ERROR => attribute(window, DWMWA_EXTENDED_FRAME_BOUNDS)
            .map(rect)
            .or_else(whole)?,
        _ => {
            let (at, seen) = (whole()?, rect(region));
            Rect::new(at.x + seen.x, at.y + seen.y, seen.w, seen.h)
        }
    };
    if through || helper || rect.w <= 0 || rect.h <= 0 || pid == own {
        return None;
    }
    let (x, y) = (rect.x + rect.w / 2, rect.y + rect.h / 2);
    let output = outputs.iter().find(|o| o.rect.contains(x, y));
    Some(WindowView {
        info: WindowInfo {
            id: number(window),
            window_type,
            title,
            app_id: program(pid),
            output: output.map_or(0, |o| o.id),
            pid: Some(pid),
            ..WindowInfo::default()
        },
        rect,
        origin: (rect.x, rect.y),
        states: States {
            minimized,
            maximized,
            fullscreen: !maximized && output.is_some_and(|o| o.rect == rect),
            ..States::default()
        },
        mapped: true,
        listed: window_type == WindowType::Normal,
        ..WindowView::default()
    })
}

/// The desktop's windows, bottom of the stack first; `None` where no monitor shows it.
pub fn desktop_view() -> Option<DesktopView> {
    desktop_without(std::process::id())
}

/// [`desktop_view`] without the windows of the process `own`.
fn desktop_without(own: u32) -> Option<DesktopView> {
    let _pixels = Physical::enter();
    let outputs: Vec<OutputInfo> = (0..)
        .zip(pixelflux::displays())
        .map(|(id, display)| {
            let (x, y, w, h) = display.bounds;
            OutputInfo {
                id,
                rect: Rect::new(x, y, w, h),
                workarea: Rect::new(x, y, w, h),
                scale: 1.0,
                primary: display.primary,
                agent: false,
            }
        })
        .collect();
    if outputs.is_empty() {
        return None;
    }
    let windows: Vec<WindowView> = windows()
        .into_iter()
        .rev()
        .filter_map(|window| view(window, &outputs, own))
        .collect();
    // SAFETY: a read of the session's state.
    let focus = number(unsafe { GetForegroundWindow() });
    Some(DesktopView {
        focus: windows.iter().any(|w| w.info.id == focus).then_some(focus),
        outputs,
        windows,
        desktop_count: 1,
        ..DesktopView::default()
    })
}

/// Have Windows act on a window; whether there is one of that number on the desktop. Nothing waits
/// for the window's program, which may hang.
pub fn window_request(id: WindowId, request: Request) -> bool {
    let window = handle(id);
    // SAFETY: a handle that names no window is refused by every call, and none takes a pointer.
    let show = |how: SHOW_WINDOW_CMD| unsafe { ShowWindowAsync(window, how) }.as_bool();
    // SAFETY: as above.
    let (known, minimized, maximized) = unsafe {
        (
            IsWindowVisible(window).as_bool() && windows().contains(&window),
            IsIconic(window).as_bool(),
            IsZoomed(window).as_bool(),
        )
    };
    if !known {
        return false;
    }
    match request {
        // Restoring is also what makes a maximized window small again.
        Request::Unminimize if minimized => drop(show(SW_RESTORE)),
        Request::Unmaximize if maximized => drop(show(SW_RESTORE)),
        Request::Minimize => drop(show(SW_MINIMIZE)),
        Request::Maximize => drop(show(SW_MAXIMIZE)),
        Request::Activate => activate(window),
        Request::Close => {
            // SAFETY: as above.
            let asked = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            if let Err(error) = asked {
                log::warn!(target: "pelorus", "window #{id} takes no request: {error}");
            }
        }
        _ => {}
    }
    true
}

/// Bring a window to the front. Windows lets the program that made the last input do that, which a
/// move of the pointer by nothing makes this one.
fn activate(window: HWND) {
    let nowhere = [INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    }];
    // SAFETY: the call reads the input whose size it is told, and the window is only named.
    unsafe {
        if GetForegroundWindow() == window {
            return;
        }
        SendInput(&nowhere, size_of::<INPUT>() as i32);
        if !SetForegroundWindow(window).as_bool() {
            log::debug!(target: "pelorus", "Windows keeps another window in front of #{}", number(window));
        }
    }
}

/// The controls of a window, as its program tells them to UI Automation.
pub fn window_tree(window: &WindowView, _placement: &Placement) -> Result<Element, Unreadable> {
    let window = handle(window.info.id);
    // SAFETY: a read of what the system noticed of the window's program.
    if unsafe { IsHungAppWindow(window) }.as_bool() {
        return Err(Unreadable::Miss(Miss::Hung));
    }
    uia_win::window_tree(window.0 as isize, TREE_BUDGET).map_err(Unreadable::Miss)
}

/// Nothing more than the command itself is ended here, which its owner sees to.
pub struct Ending;

impl Ending {
    pub fn of(_child: &tokio::process::Child) -> Ending {
        Ending
    }

    pub fn over(self) {}
}

/// What runs a command line as the session's user, without a console window.
pub fn shell(command: &str) -> tokio::process::Command {
    let mut shell = crate::input::command::shell(command);
    shell.creation_flags(CREATE_NO_WINDOW.0);
    shell
}

/// The shell of Windows describes itself to UI Automation, its taskbar and menus being windows.
pub fn read_shell() -> Option<Shell> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
        PostQuitMessage, RegisterClassW, WINDOW_STYLE, WM_DESTROY, WNDCLASSW, WS_CHILD,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    use super::*;

    unsafe extern "system" fn act(
        window: HWND,
        message: u32,
        wide: WPARAM,
        long: LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: what the window was sent goes on to the system's own answer.
        unsafe {
            match message {
                WM_CLOSE => {
                    let _ = DestroyWindow(window);
                }
                WM_DESTROY => PostQuitMessage(0),
                _ => return DefWindowProcW(window, message, wide, long),
            }
        }
        Default::default()
    }

    /// A window titled `title` with one button, on a thread that serves it until it is closed.
    fn open(title: &str) -> (WindowId, std::thread::JoinHandle<()>) {
        let (told, tell) = mpsc::channel();
        let title = HSTRING::from(title);
        let thread = std::thread::spawn(move || {
            let class = w!("SelkiesPelorusTest");
            let make = |class: PCWSTR, title: PCWSTR, style: WINDOW_STYLE, at: [i32; 4], parent| {
                let [x, y, width, height] = at;
                // SAFETY: a class of this test's or the system's, the parent of this thread.
                unsafe {
                    let made = CreateWindowExW(
                        Default::default(),
                        class,
                        title,
                        style | WS_VISIBLE,
                        x,
                        y,
                        width,
                        height,
                        parent,
                        None,
                        None,
                        None,
                    );
                    made.unwrap()
                }
            };
            // SAFETY: the class names a function that lives as long as the process; a second
            // registration is refused and changes nothing.
            unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(act),
                    lpszClassName: class,
                    ..Default::default()
                })
            };
            let top = make(
                class,
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                [60, 60, 400, 300],
                None,
            );
            make(
                w!("BUTTON"),
                w!("Go on"),
                WS_CHILD,
                [20, 20, 120, 40],
                Some(top),
            );
            told.send(number(top)).unwrap();
            let mut message = MSG::default();
            // SAFETY: the thread's own queue, until its window is gone.
            unsafe {
                while GetMessageW(&mut message, None, 0, 0).as_bool() {
                    DispatchMessageW(&message);
                }
            }
        });
        (tell.recv().unwrap(), thread)
    }

    /// The window `id` as the desktop shows it.
    fn seen(id: WindowId) -> Option<WindowView> {
        let view = desktop_without(0).expect("a monitor");
        view.windows.into_iter().find(|w| w.info.id == id)
    }

    /// Wait until `what` holds.
    fn until(what: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !what() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn a_window_is_listed_read_minimized_restored_and_closed() {
        let (id, thread) = open("Pelorus reads this");
        let window = seen(id).unwrap();
        assert_eq!(window.info.title, "Pelorus reads this");
        assert_eq!(window.info.pid, Some(std::process::id()));
        assert!(!window.info.app_id.is_empty() && !window.info.app_id.ends_with(".exe"));
        assert!(window.rect.w > 100 && window.rect.h > 100);
        assert!(!window.states.minimized);
        let own = desktop_view().unwrap().windows;
        assert!(
            own.iter().all(|w| w.info.id != id),
            "the server's own is not listed"
        );

        assert!(window_request(id, Request::Minimize));
        assert!(until(|| seen(id).is_some_and(|w| w.states.minimized)));
        assert!(window_request(id, Request::Unminimize));
        assert!(until(|| seen(id).is_some_and(|w| !w.states.minimized)));
        assert!(window_request(id, Request::Maximize));
        assert!(until(|| seen(id).is_some_and(|w| w.states.maximized)));
        assert!(window_request(id, Request::Unminimize));
        assert!(window_request(id, Request::Activate));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            seen(id).unwrap().states.maximized,
            "a look leaves its size alone"
        );
        assert!(window_request(id, Request::Unmaximize));
        assert!(until(|| seen(id).is_some_and(|w| !w.states.maximized)));

        assert!(window_request(id, Request::Close));
        thread.join().unwrap();
        assert!(!window_request(id, Request::Activate) && seen(id).is_none());
    }

    #[test]
    fn a_windows_controls_are_read_where_they_are() {
        let (id, thread) = open("Pelorus reads its button");
        let window = seen(id).unwrap();
        let read = window_tree(&window, &super::super::placement(&window, 1.0));
        window_request(id, Request::Close);
        thread.join().unwrap();
        let tree = read.expect("the window answers");
        fn button(of: &Element) -> Option<&Element> {
            let own = of.role == "button" && of.name == "Go on";
            own.then_some(of)
                .or_else(|| of.children.iter().find_map(button))
        }
        let place = button(&tree)
            .and_then(|found| found.bounds)
            .unwrap_or_else(|| panic!("no button in its place: {tree:#?}"));
        let (x, y) = (place.x + place.w / 2, place.y + place.h / 2);
        assert!(window.rect.contains(x, y), "{place:?} in {:?}", window.rect);
    }

    #[tokio::test]
    async fn a_command_runs_in_cmd_and_its_output_comes_back() {
        let done = shell("echo one& echo two").output().await.unwrap();
        assert!(done.status.success());
        assert_eq!(
            crate::input::command::printed(&done.stdout),
            "one\r\ntwo\r\n"
        );
    }
}
