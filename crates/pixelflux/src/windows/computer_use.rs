/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Computer Use backend on Windows: a GDI screenshot of the interactive desktop and
//! `SendInput` for keys and pointer. The action layer resolves keysyms through this backend,
//! so the keycodes it later passes back are our own: a virtual key plus [`KEYCODE_BASE`],
//! which keeps the mapping in one place instead of pretending an X keymap exists here.
//!
//! Only the primary display is addressable, matching the desktop the server streams.

use std::io::Cursor;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_ADD, VK_APPS, VK_BACK, VK_CAPITAL, VK_DECIMAL,
    VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LCONTROL,
    VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
    VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_MULTIPLY, VK_NEXT, VK_NUMLOCK, VK_NUMPAD0, VK_OEM_1,
    VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS,
    VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU,
    VK_RSHIFT, VK_RWIN, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP, VK_VOLUME_DOWN,
    VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
};

use super::{CuBackend, CuButton, ScreenshotBuffer};

/// How long a readback may take, of which there is none.
pub(crate) const READBACK_TIMEOUT: Duration = Duration::ZERO;

/// Pixels the GPU still reads back, which no screenshot here waits for: nothing makes one.
pub struct GpuReadback(());

impl GpuReadback {
    pub(super) fn resolve(self, deadline: Instant) -> Result<ScreenshotBuffer, String> {
        self.read(deadline, ScreenshotBuffer::copy_of)
    }

    pub(crate) fn read<R>(
        self,
        _deadline: Instant,
        _f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, String> {
        Err("no GPU reads anything back here".into())
    }
}

/// The desktop, whose input and pixels need no connection.
pub(crate) fn resolve_backend() -> Result<Box<dyn CuBackend>, String> {
    Ok(Box::new(CuWindowsBackend))
}

/// The keysym of a character: Latin-1 as itself, any other in the Unicode plane.
pub(super) fn keysym_for_char(c: char) -> u32 {
    match u32::from(c) {
        code @ 0x20..=0xff => code,
        code => 0x0100_0000 | code,
    }
}

/// No keysym is known by name.
pub(super) fn keysym_named(_name: &str) -> u32 {
    0
}

/// No compositor is nested here.
pub(super) fn type_in_app(_backend: &dyn CuBackend, _text: &str) -> bool {
    false
}

/// A capture counts the changes as it codes them.
pub(super) fn watch_changes() {}

/// Keycodes this backend hands the action layer are a virtual key plus this base.
const KEYCODE_BASE: u32 = 8;
/// The wheel's per-notch delta, matching the WHEEL_DELTA convention.
const WHEEL_DELTA: i32 = 120;

/// The Windows Computer Use device.
pub struct CuWindowsBackend;

/// Map a keysym to the virtual key the action layer should hold. The named keys cover the
/// actions an agent sends; printable ASCII maps its lowercase letter or digit.
fn named_vk(keysym: u32) -> Option<VIRTUAL_KEY> {
    let vk = match keysym {
        0xff08 => VK_BACK,
        0xff09 | 0xfe20 => VIRTUAL_KEY(VK_TAB.0),
        0xff0d | 0xff8d => VK_RETURN,
        0xff1b => VK_ESCAPE,
        0xffff => VK_DELETE,
        0xff50 => VK_HOME,
        0xff51 => VK_LEFT,
        0xff52 => VK_UP,
        0xff53 => VK_RIGHT,
        0xff54 => VK_DOWN,
        0xff55 => VK_PRIOR,
        0xff56 => VK_NEXT,
        0xff57 => VK_END,
        0xff63 => VK_INSERT,
        0xff67 => VK_APPS,
        0xff7f => VK_NUMLOCK,
        0xffe1 => VK_LSHIFT,
        0xffe2 => VK_RSHIFT,
        0xffe3 => VK_LCONTROL,
        0xffe4 => VK_RCONTROL,
        0xffe5 => VK_CAPITAL,
        0xffe9 => VK_LMENU,
        0xffea | 0xfe03 | 0xff7e => VK_RMENU,
        0xffeb | 0xffe7 => VK_LWIN,
        0xffec | 0xffe8 => VK_RWIN,
        0xff61 => VK_SNAPSHOT,
        0xff14 => VIRTUAL_KEY(VK_SCROLL_VK),
        0xff13 => VK_PAUSE,
        0x20 => VK_SPACE,
        0xffb0..=0xffb9 => VIRTUAL_KEY(VK_NUMPAD0.0 + (keysym - 0xffb0) as u16),
        0xffbe..=0xffd5 => VIRTUAL_KEY(VK_F1.0 + (keysym - 0xffbe) as u16),
        0xffaa => VK_MULTIPLY,
        0xffab => VK_ADD,
        0xffad => VK_SUBTRACT,
        0xffae | 0xff9f => VK_DECIMAL,
        0xffaf => VK_DIVIDE,
        0x1008ff11 => VK_VOLUME_DOWN,
        0x1008ff12 => VK_VOLUME_MUTE,
        0x1008ff13 => VK_VOLUME_UP,
        0x1008ff14 => VK_MEDIA_PLAY_PAUSE,
        0x1008ff15 => VK_MEDIA_STOP,
        0x1008ff16 => VK_MEDIA_PREV_TRACK,
        0x1008ff17 => VK_MEDIA_NEXT_TRACK,
        0x61..=0x7a => VIRTUAL_KEY((keysym - 0x20) as u16),
        0x41..=0x5a | 0x30..=0x39 => VIRTUAL_KEY(keysym as u16),
        0x3b => VIRTUAL_KEY(VK_OEM_1.0),
        0x2f => VIRTUAL_KEY(VK_OEM_2.0),
        0x60 => VIRTUAL_KEY(VK_OEM_3.0),
        0x5b => VIRTUAL_KEY(VK_OEM_4.0),
        0x5c => VIRTUAL_KEY(VK_OEM_5.0),
        0x5d => VIRTUAL_KEY(VK_OEM_6.0),
        0x27 => VIRTUAL_KEY(VK_OEM_7.0),
        0x2d => VIRTUAL_KEY(VK_OEM_MINUS.0),
        0x3d => VIRTUAL_KEY(VK_OEM_PLUS.0),
        0x2c => VIRTUAL_KEY(VK_OEM_COMMA.0),
        0x2e => VIRTUAL_KEY(VK_OEM_PERIOD.0),
        _ => return None,
    };
    Some(vk)
}

/// `VK_SCROLL` is the one named key not pulled into the import list above by a pattern match.
const VK_SCROLL_VK: u16 = 0x91;

/// Whether a virtual key needs the extended-key flag.
fn extended(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
            | VK_RMENU
            | VK_RCONTROL
            | VK_RWIN
            | VK_APPS
            | VK_DIVIDE
            | VK_SNAPSHOT
    )
}

fn send(entries: &[INPUT]) {
    unsafe {
        let _ = SendInput(entries, std::mem::size_of::<INPUT>() as i32);
    }
}

impl CuBackend for CuWindowsBackend {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn fb_size(&self) -> Result<(i32, i32), String> {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        Ok((w, h))
    }

    fn key(&self, scancode: u32, pressed: bool) {
        let vk = scancode.saturating_sub(KEYCODE_BASE);
        if vk == 0 {
            return;
        }
        let Ok(vk) = u16::try_from(vk) else {
            return;
        };
        let vk = VIRTUAL_KEY(vk);
        let mut flags = if pressed {
            windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        if extended(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        send(&[INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }

    fn mouse_move(&self, x: f64, y: f64) {
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetCursorPos(
                x.round() as i32,
                y.round() as i32,
            )
        };
    }

    fn button(&self, btn: CuButton, pressed: bool) {
        let flag = match (btn, pressed) {
            (CuButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (CuButton::Left, false) => MOUSEEVENTF_LEFTUP,
            (CuButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (CuButton::Right, false) => MOUSEEVENTF_RIGHTUP,
            (CuButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (CuButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        send(&[INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flag,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }

    fn scroll(&self, dx: f64, dy: f64) {
        let mut entries = Vec::new();
        if dy != 0.0 {
            entries.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dy.round() as i32).saturating_mul(WHEEL_DELTA) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if dx != 0.0 {
            entries.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dx.round() as i32).saturating_mul(WHEEL_DELTA) as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !entries.is_empty() {
            send(&entries);
        }
    }

    fn screenshot_png(&self, display: u32) -> Result<Vec<u8>, String> {
        if display != 0 {
            return Err(format!("Unknown display: {display}"));
        }
        let (w, h) = self.fb_size()?;
        if w <= 0 || h <= 0 {
            return Err("the desktop has no size".to_string());
        }
        let (w, h) = (w as usize, h as usize);
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return Err("the desktop DC could not be opened".to_string());
        }
        let mem = unsafe { CreateCompatibleDC(Some(screen)) };
        let bitmap = unsafe { CreateCompatibleBitmap(screen, w as i32, h as i32) };
        let mut result = Err("the desktop could not be read".to_string());
        if !mem.is_invalid() && !bitmap.is_invalid() {
            let old = unsafe { SelectObject(mem, bitmap.into()) };
            let copied =
                unsafe { BitBlt(mem, 0, 0, w as i32, h as i32, Some(screen), 0, 0, SRCCOPY) };
            if copied.is_ok() {
                let mut info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w as i32,
                        biHeight: -(h as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    bmiColors: [Default::default(); 1],
                };
                let mut pixels = vec![0u8; w * h * 4];
                let read = unsafe {
                    GetDIBits(
                        mem,
                        bitmap,
                        0,
                        h as u32,
                        Some(pixels.as_mut_ptr().cast()),
                        &mut info,
                        DIB_RGB_COLORS,
                    )
                };
                if read != 0 {
                    for stripe in pixels.chunks_exact_mut(w * 4) {
                        for px in stripe.as_chunks_mut::<4>().0 {
                            px.swap(0, 2);
                        }
                    }
                    let image = image::RgbaImage::from_raw(w as u32, h as u32, pixels)
                        .ok_or_else(|| "the desktop pixels were the wrong size".to_string())?;
                    let mut png = Vec::new();
                    if image
                        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
                        .is_ok()
                    {
                        result = Ok(png);
                    }
                }
                unsafe {
                    SelectObject(mem, old);
                }
            }
        }
        if !bitmap.is_invalid() {
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
        }
        if !mem.is_invalid() {
            unsafe {
                let _ = DeleteDC(mem);
            }
        }
        unsafe {
            let _ = ReleaseDC(None, screen);
        }
        result
    }

    fn cursor_pos(&self) -> Result<(f64, f64), String> {
        let mut point = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            return Err("the cursor position could not be read".to_string());
        }
        Ok((f64::from(point.x), f64::from(point.y)))
    }

    fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
        keysyms
            .iter()
            .filter_map(|sym| named_vk(*sym).map(|vk| (u32::from(vk.0) + KEYCODE_BASE, 0)))
            .collect()
    }

    fn altgr_keycode(&self) -> u32 {
        u32::from(VK_RMENU.0) + KEYCODE_BASE
    }
}
