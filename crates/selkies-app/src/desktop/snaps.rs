/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The snap choices of Windows 11, which it shows at the Maximize button of a window.
//!
//! It asks each window what is at the pointer, and has them at a place that is said to be that button.
//! The window's bar is drawn by the program, so it is said here of the button's place on it
//! ([`ChromeState::maximize_place`]). What the pointer does there comes as messages of the window's
//! frame from then on, and is handed on as what they would have been, for the button to be drawn and
//! to work as before.

use std::cell::RefCell;
use std::collections::HashMap;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetCursorPos, HTCLIENT, HTMAXBUTTON,
    SetWindowLongPtrW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST,
    WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WNDPROC,
};
use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::window::Window;

use super::DesktopApp;
use crate::chrome::ChromeState;
use crate::surface;

/// The button of a window, in pixels of its inside, while it is shown.
#[derive(Clone, Copy)]
struct Button {
    place: Option<RECT>,
    /// Whether the pointer is over it, by the frame's messages.
    over: bool,
    /// The procedure the window had before.
    before: WNDPROC,
}

thread_local! {
    /// The windows this was said of. They and their messages are the event loop's thread.
    static BUTTONS: RefCell<HashMap<usize, Button>> = RefCell::new(HashMap::new());
}

impl DesktopApp {
    /// Says of each window where its Maximize button is now.
    pub(super) fn tell_snaps(&self) {
        let primary = self.primary.iter().map(|one| (&one.window, &one.chrome));
        let others = self.secondaries.values();
        for (window, chrome) in primary.chain(others.map(|one| (&one.window, &one.chrome))) {
            tell(window, place(window, chrome));
        }
    }
}

/// The button of `window` in pixels, while it is shown.
fn place(window: &Window, chrome: &ChromeState) -> Option<[i32; 4]> {
    let scale = (window.scale_factor() as f32).max(0.1);
    let size = surface::size(window);
    let (width, height) = (size.width as f32 / scale, size.height as f32 / scale);
    let place = chrome.maximize_place(width, height)?;
    Some(place.map(|side| (side * scale).round() as i32))
}

/// Says where the Maximize button of `window` is, as left, top, right, and bottom in pixels, or that it
/// is not shown.
fn tell(window: &Window, place: Option<[i32; 4]>) {
    let Some(RawWindowHandle::Win32(handle)) = window.window_handle().ok().map(|one| one.as_raw())
    else {
        return;
    };
    let id = handle.hwnd.get() as usize;
    let place = place.map(|[left, top, right, bottom]| RECT {
        left,
        top,
        right,
        bottom,
    });
    let known = BUTTONS.with_borrow_mut(|all| match all.get_mut(&id) {
        Some(button) => {
            button.place = place;
            true
        }
        None => false,
    });
    if known || place.is_none() {
        return;
    }
    let own = procedure as *const () as isize;
    // SAFETY: the window is there and this thread's, and the procedure is one of a window's.
    let before = unsafe { SetWindowLongPtrW(id as HWND, GWLP_WNDPROC, own) };
    // SAFETY: what a window's place for its procedure held is a procedure, or nothing.
    let before = unsafe { std::mem::transmute::<isize, WNDPROC>(before) };
    let button = Button {
        place,
        over: false,
        before,
    };
    BUTTONS.with_borrow_mut(|all| all.insert(id, button));
}

/// The place of the screen that a message names.
const fn named(lparam: LPARAM) -> POINT {
    POINT {
        x: (lparam & 0xffff) as i16 as i32,
        y: ((lparam >> 16) & 0xffff) as i16 as i32,
    }
}

/// `at` of the screen, in the inside of `window`.
fn inside(window: HWND, mut at: POINT) -> Option<POINT> {
    // SAFETY: the place is there to be changed.
    (unsafe { ScreenToClient(window, &raw mut at) } != 0).then_some(at)
}

/// Whether the button of `window` is at a place of its inside.
fn is_button(window: HWND, at: POINT) -> bool {
    let place = BUTTONS.with_borrow(|all| all.get(&(window as usize)).and_then(|one| one.place));
    place.is_some_and(|place| {
        (place.left..place.right).contains(&at.x) && (place.top..place.bottom).contains(&at.y)
    })
}

/// Notes whether the pointer is over the button; whether that is new.
fn set_over(window: HWND, over: bool) -> bool {
    BUTTONS.with_borrow_mut(|all| {
        let button = all.get_mut(&(window as usize));
        button.is_some_and(|button| std::mem::replace(&mut button.over, over) != over)
    })
}

/// Has the system tell once the pointer leaves the part of `window` that `flags` name.
fn ask_of_leaving(window: HWND, flags: u32) {
    let mut leaving = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: flags,
        hwndTrack: window,
        dwHoverTime: 0,
    };
    // SAFETY: the request is a whole one.
    unsafe { TrackMouseEvent(&raw mut leaving) };
}

/// Answers for the button, and hands on what the pointer does there.
///
/// # Safety
///
/// The system alone calls it, with a message of `window`.
unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let id = window as usize;
    let before = BUTTONS.with_borrow(|all| all.get(&id).and_then(|button| button.before));
    // SAFETY: a message of this window, for the procedure that was there.
    let pass = |message, wparam, lparam| unsafe {
        match before {
            Some(before) => CallWindowProcW(Some(before), window, message, wparam, lparam),
            None => DefWindowProcW(window, message, wparam, lparam),
        }
    };
    let at_button = wparam == HTMAXBUTTON as WPARAM;
    match message {
        WM_NCHITTEST => {
            let hit = pass(message, wparam, lparam);
            let button = || inside(window, named(lparam)).is_some_and(|at| is_button(window, at));
            if hit == HTCLIENT as LRESULT && button() {
                return HTMAXBUTTON as LRESULT;
            }
            hit
        }
        WM_NCMOUSEMOVE | WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK | WM_NCLBUTTONUP if at_button => {
            if set_over(window, true) {
                ask_of_leaving(window, TME_LEAVE | TME_NONCLIENT);
            }
            let Some(at) = inside(window, named(lparam)) else {
                return 0;
            };
            let at = ((at.y as u16 as LPARAM) << 16) | at.x as u16 as LPARAM;
            let (message, down) = match message {
                WM_NCMOUSEMOVE => (WM_MOUSEMOVE, 0),
                WM_NCLBUTTONUP => (WM_LBUTTONUP, 0),
                _ => (WM_LBUTTONDOWN, 1),
            };
            // The system would wait for the button to be let go, and draw one of its own.
            pass(message, down, at)
        }
        // The pointer has left the inside for the button, which is in it for the program.
        WM_MOUSELEAVE => {
            let mut at = POINT { x: 0, y: 0 };
            // SAFETY: the answer has a place.
            let known = unsafe { GetCursorPos(&raw mut at) } != 0;
            if known && inside(window, at).is_some_and(|at| is_button(window, at)) {
                return 0;
            }
            pass(message, wparam, lparam)
        }
        // For the rest of the inside, or for good: the system tells of that at once, where it is so.
        WM_NCMOUSELEAVE => {
            if set_over(window, false) {
                ask_of_leaving(window, TME_LEAVE);
            }
            pass(message, wparam, lparam)
        }
        WM_NCDESTROY => {
            BUTTONS.with_borrow_mut(|all| all.remove(&id));
            pass(message, wparam, lparam)
        }
        _ => pass(message, wparam, lparam),
    }
}
