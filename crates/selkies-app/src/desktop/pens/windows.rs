/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pens on Windows, from the pointer messages of our windows.
//!
//! The system sends a window that a pen left it, or is out of reach, straight away rather than
//! through the queue the program reads, so the messages are heard at the window's own procedure,
//! ahead of `winit`'s. `winit` gets them all the same, and makes a finger of the pen. Between two
//! messages a pen may have moved several times, which the system kept.

use std::cell::RefCell;
use std::collections::HashMap;

use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use selkies_client_core::input::Nib;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::Pointer::{
    GetPointerDeviceRects, GetPointerPenInfoHistory, GetPointerType, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_INFO, POINTER_PEN_INFO,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, PEN_FLAG_BARREL, PEN_FLAG_ERASER,
    PEN_FLAG_INVERTED, PEN_MASK_PRESSURE, PT_PEN, SetWindowLongPtrW, WM_NCDESTROY,
    WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE,
    WNDPROC,
};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use super::{Made, Report};

/// The most positions taken of one message.
const MOST: u32 = 256;

thread_local! {
    /// What was heard since it was last asked for. The windows, their messages, and the program
    /// that asks are all the event loop's thread.
    static HEARD: RefCell<Vec<Report>> = const { RefCell::new(Vec::new()) };

    /// The windows heard, with the procedure each had before.
    static BEFORE: RefCell<HashMap<usize, WNDPROC>> = RefCell::new(HashMap::new());
}

/// The pens of the system.
#[derive(Debug, Default)]
pub struct System(());

impl System {
    /// Hear of the pens over `windows` from now on, if the session `takes` them. A window that
    /// closes takes this with it.
    pub fn watch(&mut self, windows: &[&Window], takes: bool, _wake: &EventLoopProxy<()>) {
        if !takes {
            return;
        }
        let handle = |window: &&Window| match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
            _ => None,
        };
        for window in windows.iter().filter_map(handle) {
            if BEFORE.with_borrow(|before| before.contains_key(&(window as usize))) {
                continue;
            }
            // SAFETY: the window is there and this thread's, and the procedure is one of a window's.
            let before =
                unsafe { SetWindowLongPtrW(window, GWLP_WNDPROC, procedure as *const () as isize) };
            // SAFETY: what a window's place for its procedure held is a procedure, or nothing.
            let before = unsafe { std::mem::transmute::<isize, WNDPROC>(before) };
            BEFORE.with_borrow_mut(|all| all.insert(window as usize, before));
        }
    }

    /// What was heard of the pens.
    pub fn heard(&mut self, _sure: bool) -> Vec<Report> {
        HEARD.take()
    }
}

/// Hears a pen's messages, and has the window do with each what it does.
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
    let id = (wparam & 0xffff) as u32;
    match message {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP if is_pen(id) => {
            let mut reports = history(id);
            reports.retain_mut(|report| placed(window, report));
            HEARD.with_borrow_mut(|heard| heard.append(&mut reports));
        }
        WM_POINTERLEAVE | WM_POINTERCAPTURECHANGED if is_pen(id) => {
            HEARD.with_borrow_mut(|heard| {
                heard.push(Report {
                    window: window as u64,
                    tool: id,
                    at: (0.0, 0.0),
                    nib: None,
                    ms: 0,
                    made: Made::Finger(u64::from(id)),
                });
            });
        }
        _ => {}
    }
    let before = BEFORE.with_borrow_mut(|before| match message {
        WM_NCDESTROY => before.remove(&(window as usize)),
        _ => before.get(&(window as usize)).copied(),
    });
    // SAFETY: these are the arguments the system called with, for the procedure that was there.
    unsafe {
        match before.flatten() {
            Some(before) => CallWindowProcW(Some(before), window, message, wparam, lparam),
            None => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

fn is_pen(id: u32) -> bool {
    let mut kind = 0;
    // SAFETY: the answer has a place.
    unsafe { GetPointerType(id, &raw mut kind) != 0 && kind == PT_PEN }
}

/// What the pen did up to its last message, in order, at places of the screen.
fn history(id: u32) -> Vec<Report> {
    let mut count = 0;
    // SAFETY: no entry is asked for, only how many there are.
    if unsafe { GetPointerPenInfoHistory(id, &raw mut count, std::ptr::null_mut()) } == 0 {
        return Vec::new();
    }
    let mut entries = vec![POINTER_PEN_INFO::default(); count.min(MOST) as usize];
    count = entries.len() as u32;
    // SAFETY: there is a place for each of the `count` entries asked for.
    if unsafe { GetPointerPenInfoHistory(id, &raw mut count, entries.as_mut_ptr()) } == 0 {
        return Vec::new();
    }
    entries.truncate(count as usize);
    // The newest comes first.
    entries.iter().rev().map(report).collect()
}

fn report(pen: &POINTER_PEN_INFO) -> Report {
    let info = &pen.pointerInfo;
    let contact = info.pointerFlags & POINTER_FLAG_INCONTACT != 0;
    let near = contact || info.pointerFlags & POINTER_FLAG_INRANGE != 0;
    let pressure = match (contact, pen.penMask & PEN_MASK_PRESSURE != 0) {
        (false, _) => 0.0,
        (true, true) => pen.pressure as f32 / 1024.0,
        // As a pointer event has it of a pen that cannot tell.
        (true, false) => 0.5,
    };
    Report {
        window: 0,
        tool: info.pointerId,
        at: screen(info),
        nib: near.then_some(Nib {
            pressure,
            tilt: (pen.tiltX as f32, pen.tiltY as f32),
            twist: pen.rotation as f32,
            contact,
            eraser: pen.penFlags & (PEN_FLAG_ERASER | PEN_FLAG_INVERTED) != 0,
            barrel: u8::from(pen.penFlags & PEN_FLAG_BARREL != 0),
        }),
        ms: info.dwTime,
        made: Made::Finger(u64::from(info.pointerId)),
    }
}

/// Where on the screen a pen is, which its device tells finer than in pixels.
fn screen(info: &POINTER_INFO) -> (f64, f64) {
    let (mut device, mut display) = (RECT::default(), RECT::default());
    // SAFETY: both answers have a place.
    let known =
        unsafe { GetPointerDeviceRects(info.sourceDevice, &raw mut device, &raw mut display) != 0 };
    let (wide, high) = (device.right - device.left, device.bottom - device.top);
    if !known || wide <= 0 || high <= 0 {
        let at = info.ptPixelLocation;
        return (f64::from(at.x), f64::from(at.y));
    }
    let (at, across, down) = (
        info.ptHimetricLocation,
        f64::from(display.right - display.left) / f64::from(wide),
        f64::from(display.bottom - display.top) / f64::from(high),
    );
    (
        f64::from(display.left) + f64::from(at.x) * across,
        f64::from(display.top) + f64::from(at.y) * down,
    )
}

/// Gives `report` its place in `window`; whether it has one.
fn placed(window: HWND, report: &mut Report) -> bool {
    let (x, y) = report.at;
    let mut corner = POINT { x: 0, y: 0 };
    // SAFETY: the point has a place, and the window is the one whose message this is.
    if unsafe { ScreenToClient(window, &raw mut corner) } == 0 {
        return false;
    }
    report.window = window as u64;
    report.at = (x + f64::from(corner.x), y + f64::from(corner.y));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pen(flags: u32, pen_flags: u32, mask: u32) -> POINTER_PEN_INFO {
        POINTER_PEN_INFO {
            pointerInfo: POINTER_INFO {
                pointerId: 7,
                pointerFlags: flags,
                dwTime: 99,
                ptPixelLocation: POINT { x: 30, y: 40 },
                ..Default::default()
            },
            penFlags: pen_flags,
            penMask: mask,
            pressure: 512,
            rotation: 90,
            tiltX: -30,
            tiltY: 20,
        }
    }

    #[test]
    fn a_message_tells_what_the_pen_does() {
        let near = POINTER_FLAG_INRANGE;
        let down = near | POINTER_FLAG_INCONTACT;
        let drawn = report(&pen(down, PEN_FLAG_BARREL, PEN_MASK_PRESSURE));
        let nib = drawn.nib.expect("in range");
        assert_eq!((drawn.at, drawn.ms), ((30.0, 40.0), 99));
        assert_eq!(
            (nib.pressure, nib.tilt, nib.twist),
            (0.5, (-30.0, 20.0), 90.0)
        );
        assert_eq!((nib.contact, nib.eraser, nib.barrel), (true, false, 1));
        assert_eq!(drawn.made, Made::Finger(7));

        let turned = report(&pen(near, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE));
        let nib = turned.nib.expect("in range");
        assert_eq!((nib.contact, nib.eraser, nib.pressure), (false, true, 0.0));
        assert!(report(&pen(0, 0, 0)).nib.is_none(), "out of reach");
    }
}
