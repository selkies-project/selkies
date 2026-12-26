/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Computer Use actions on Windows: keys, buttons, and the wheel through `SendInput`, a
//! screenshot read by GDI.
//!
//! The action layer names a key by its X keycode, the kernel's plus eight. The kernel numbers
//! the keys of a PC keyboard by the scan codes that keyboard sends, so a named key goes in as
//! the scan code of the key it is, whatever the layout puts on it, and a character as the key the
//! foreground window's layout types it with. One no key types goes in as itself.

use std::collections::HashMap;
use std::sync::Once;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC_EX, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_NUMLOCK, VK_PAUSE,
    VK_SNAPSHOT, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use xkeysym::Keysym;

use super::{
    CuBackend, CuButton, SCREENSHOT_ADMISSION, ScreenshotAdmission, ScreenshotBuffer,
    ScreenshotFrame, ScreenshotPixelFormat, ScreenshotPixels,
};
use crate::windows::monitors::{self, Monitor};
use crate::windows::{Physical, gdi};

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
    Ok(Box::new(Desktop))
}

/// The keysym a character types as, a line's end as Return.
pub(super) fn keysym_for_char(c: char) -> u32 {
    Keysym::from_char(if c == '\n' { '\r' } else { c }).raw()
}

/// The keysym X calls `name`, in its own case or any (`Minus` for `minus`); 0 for none.
pub(super) fn keysym_named(name: &str) -> u32 {
    // The second names of two keys, which the table leaves out.
    match name.to_ascii_lowercase().as_str() {
        "page_up" => return 0xff55,
        "page_down" => return 0xff56,
        _ => {}
    }
    // The planes a name lies in: the characters of every alphabet, the function keys, and the
    // media keys.
    let planes = (0x20..0x20ff_u32)
        .chain(0xfe00..0xffff)
        .chain(0x1008_fe00..0x1008_ffff);
    let named = |same: fn(&str, &str) -> bool| {
        planes.clone().find(|&raw| {
            Keysym::new(raw)
                .name()
                .and_then(|known| known.split_once("XK_"))
                .is_some_and(|(vendor, known)| {
                    name.split_at_checked(vendor.len())
                        .is_some_and(|(of, rest)| same(vendor, of) && same(known, rest))
                })
        })
    };
    named(|a, b| a == b)
        .or_else(|| named(str::eq_ignore_ascii_case))
        .unwrap_or(0)
}

/// No compositor is nested here.
pub(super) fn type_in_app(_backend: &dyn CuBackend, _text: &str) -> bool {
    false
}

/// A capture counts the changes as it codes them, and nothing does without one.
pub(super) fn watch_changes() {}

/// What an X keycode is above the kernel's.
const X_OFFSET: u32 = 8;
/// Above every keycode: the character this far below it, typed as itself.
const CHARACTER: u32 = 0x0100_0000;

/// A key as `SendInput` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    /// The scan code of a PC keyboard, and whether it is one of the extended keys.
    Scan(u16, bool),
    /// A key whose scan code is a sequence, by its virtual key.
    Virtual(VIRTUAL_KEY),
}

/// The keys past the first 88, which the kernel numbers on its own: its number, and the scan code
/// each sends behind the extended keys' prefix.
const EXTENDED: [(u32, u16); 27] = [
    (96, 0x1c),
    (97, 0x1d),
    (98, 0x35),
    (100, 0x38),
    (102, 0x47),
    (103, 0x48),
    (104, 0x49),
    (105, 0x4b),
    (106, 0x4d),
    (107, 0x4f),
    (108, 0x50),
    (109, 0x51),
    (110, 0x52),
    (111, 0x53),
    (113, 0x20),
    (114, 0x2e),
    (115, 0x30),
    (125, 0x5b),
    (126, 0x5c),
    (127, 0x5d),
    (140, 0x21),
    (155, 0x6c),
    (163, 0x19),
    (164, 0x22),
    (165, 0x10),
    (166, 0x24),
    (172, 0x32),
];

/// The keys F13 to F24: the kernel's number, and the scan code.
const FUNCTION: [(u32, u16); 12] = [
    (183, 0x64),
    (184, 0x65),
    (185, 0x66),
    (186, 0x67),
    (187, 0x68),
    (188, 0x69),
    (189, 0x6a),
    (190, 0x6b),
    (191, 0x6c),
    (192, 0x6d),
    (193, 0x6e),
    (194, 0x76),
];

/// The key an X keycode names.
fn key_of(keycode: u32) -> Option<Key> {
    let kernel = keycode.checked_sub(X_OFFSET)?;
    let listed = |keys: &[(u32, u16)]| keys.iter().find(|k| k.0 == kernel).map(|k| k.1);
    match kernel {
        69 => Some(Key::Virtual(VK_NUMLOCK)),
        99 => Some(Key::Virtual(VK_SNAPSHOT)),
        119 => Some(Key::Virtual(VK_PAUSE)),
        1..=88 => Some(Key::Scan(kernel as u16, false)),
        _ => listed(&EXTENDED)
            .map(|scan| Key::Scan(scan, true))
            .or_else(|| listed(&FUNCTION).map(|scan| Key::Scan(scan, false))),
    }
}

/// The X keycode of the key with scan code `scan`, `extended` or not.
fn keycode_of(scan: u16, extended: bool) -> Option<u32> {
    let listed = |keys: &[(u32, u16)]| keys.iter().find(|k| k.1 == scan).map(|k| k.0);
    let kernel = match (extended, scan) {
        (true, _) => listed(&EXTENDED),
        (false, 1..=88) => Some(u32::from(scan)),
        (false, _) => listed(&FUNCTION),
    };
    kernel.map(|kernel| kernel + X_OFFSET)
}

/// Where along an axis of `size` pixels from `origin` the pixel at `at` lies, in the 65,536 steps
/// `SendInput` counts it by: the least that it takes for that pixel.
fn steps(at: i32, origin: i32, size: i32) -> i32 {
    let (at, size) = (i64::from(at) - i64::from(origin), i64::from(size.max(1)));
    let at = at.clamp(0, size - 1);
    ((at * 65_536 + size - 1) / size) as i32
}

/// The wheel's turn for `lines`, of which one is a notch.
fn notches(lines: f64) -> i32 {
    (lines * 120.0).round() as i32
}

/// Put `inputs` in as one, ahead of or behind any other.
fn send(inputs: &[INPUT]) {
    static REFUSED: Once = Once::new();
    // SAFETY: the call reads the inputs whose size it is told.
    let taken = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if (taken as usize) < inputs.len() {
        REFUSED.call_once(|| {
            eprintln!(
                "[ComputerUse] Windows took no input: {}. A window of a program run as administrator \
                 or the secure desktop takes it from nobody below them.",
                std::io::Error::last_os_error()
            );
        });
    }
}

/// One change of a key.
fn keyboard(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS, pressed: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: if pressed {
                    flags
                } else {
                    flags | KEYEVENTF_KEYUP
                },
                ..Default::default()
            },
        },
    }
}

/// One change of the pointer.
fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// The monitor an action names, 0 the primary one.
fn monitor(display: u32) -> Result<Monitor, String> {
    monitors::at(display).ok_or_else(|| format!("Unknown display: {display}"))
}

/// The desktop of the session this process runs in.
struct Desktop;

/// The rectangle around every monitor, as x, y, width, and height. The primary lies at its own
/// corner, so what is left of it or above has negative coordinates.
fn every_monitor() -> (i32, i32, i32, i32) {
    // SAFETY: the metrics are reads.
    let [left, top, width, height] = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|metric| unsafe { GetSystemMetrics(metric) });
    (left, top, width, height)
}

impl CuBackend for Desktop {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn fb_size(&self) -> Result<(i32, i32), String> {
        self.display_fb_size(0)
    }

    fn display_fb_size(&self, display: u32) -> Result<(i32, i32), String> {
        let monitor = monitor(display)?;
        Ok((monitor.width() as i32, monitor.height() as i32))
    }

    fn reach(&self) -> Result<(i32, i32, i32, i32), String> {
        let _pixels = Physical::enter();
        Ok(every_monitor())
    }

    fn key(&self, keycode: u32, pressed: bool) {
        if let Some(c) = keycode.checked_sub(CHARACTER).and_then(char::from_u32) {
            let mut units = [0; 2];
            let typed: Vec<INPUT> = c
                .encode_utf16(&mut units)
                .iter()
                .map(|&unit| keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE, pressed))
                .collect();
            send(&typed);
            return;
        }
        match key_of(keycode) {
            Some(Key::Scan(scan, extended)) => {
                let flags = if extended {
                    KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY
                } else {
                    KEYEVENTF_SCANCODE
                };
                send(&[keyboard(VIRTUAL_KEY(0), scan, flags, pressed)]);
            }
            Some(Key::Virtual(vk)) => {
                let extended = vk != VK_PAUSE;
                let flags = KEYBD_EVENT_FLAGS(u32::from(extended) * KEYEVENTF_EXTENDEDKEY.0);
                send(&[keyboard(vk, 0, flags, pressed)]);
            }
            None => {}
        }
    }

    fn mouse_move(&self, x: f64, y: f64) {
        let _pixels = Physical::enter();
        let (left, top, width, height) = every_monitor();
        send(&[mouse(
            steps(x.round() as i32, left, width),
            steps(y.round() as i32, top, height),
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )]);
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
        send(&[mouse(0, 0, 0, flag)]);
    }

    /// The actions count down the page and to the right; the wheel counts up the page.
    fn scroll(&self, dx: f64, dy: f64) {
        let turns: Vec<INPUT> = [
            (-notches(dy), MOUSEEVENTF_WHEEL),
            (notches(dx), MOUSEEVENTF_HWHEEL),
        ]
        .into_iter()
        .filter(|(turn, _)| *turn != 0)
        .map(|(turn, wheel)| mouse(0, 0, turn, wheel))
        .collect();
        if !turns.is_empty() {
            send(&turns);
        }
    }

    fn screenshot_png(&self, display: u32) -> Result<Vec<u8>, String> {
        let _permit = SCREENSHOT_ADMISSION
            .get_or_init(ScreenshotAdmission::default)
            .acquire(display)?;
        let _pixels = Physical::enter();
        let monitor = monitor(display)?;
        let pixels = gdi::read(&monitor)?;
        ScreenshotFrame {
            pixels: ScreenshotPixels::from(pixels),
            width: monitor.width(),
            height: monitor.height(),
            format: ScreenshotPixelFormat::Bgrx,
        }
        .encode_png()
    }

    fn cursor_pos(&self) -> Result<(f64, f64), String> {
        let _pixels = Physical::enter();
        let mut point = POINT::default();
        // SAFETY: the call writes the point it is handed.
        unsafe { GetCursorPos(&mut point) }
            .map_err(|e| format!("the pointer's place cannot be read: {e}"))?;
        Ok((f64::from(point.x), f64::from(point.y)))
    }

    /// Bind each keysym to its character, typed as itself: no layout has to change for it.
    fn with_transient_keysyms(&self, keysyms: &[u32], seq: &mut dyn FnMut(&HashMap<u32, u32>)) {
        let bound = keysyms
            .iter()
            .filter_map(|&raw| Some((raw, CHARACTER + u32::from(Keysym::new(raw).key_char()?))))
            .collect();
        seq(&bound);
    }

    /// The keys the foreground window's layout types the characters with. One it types with
    /// Control, or with a dead key behind it, counts as none.
    fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
        // SAFETY: the calls ask for the layout of a thread, the caller's own where no window
        // has the focus.
        let layout =
            unsafe { GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None)) };
        let place = |raw: u32| {
            if let Some(keycode) = function_key(raw) {
                return Some((keycode, 0));
            }
            let c = u16::try_from(u32::from(Keysym::new(raw).key_char()?)).ok()?;
            // SAFETY: the calls read the layout, which the system keeps loaded.
            let (typed, scan) = unsafe {
                let typed = VkKeyScanExW(c, layout);
                let vk = u32::from(typed as u16 & 0xff);
                (
                    typed,
                    MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC_EX, Some(layout)),
                )
            };
            let level = match (typed as u16) >> 8 {
                0 => 0,
                1 => 1,
                6 => 2,
                7 => 3,
                _ => return None,
            };
            let keycode = keycode_of((scan & 0xff) as u16, scan >> 8 == 0xe0)?;
            (typed != -1 && scan != 0).then_some((keycode, level))
        };
        keysyms
            .iter()
            .map(|&raw| place(raw).unwrap_or((0, 0)))
            .collect()
    }
}

/// The X keycode of the key a keysym names that types no character, or the one Return and its
/// like do.
fn function_key(raw: u32) -> Option<u32> {
    let kernel = match raw {
        0xff08 => 14,
        0xff09 => 15,
        0xff0d => 28,
        0xff1b => 1,
        0xffff => 111,
        0xff50 => 102,
        0xff51 => 105,
        0xff52 => 103,
        0xff53 => 106,
        0xff54 => 108,
        0xff55 => 104,
        0xff56 => 109,
        0xff57 => 107,
        0xff63 => 110,
        0xff67 => 127,
        0xff7f => 69,
        0xff14 => 70,
        0xff13 => 119,
        0xff61 => 99,
        0xff8d => 96,
        0xffe1 => 42,
        0xffe2 => 54,
        0xffe3 => 29,
        0xffe4 => 97,
        0xffe5 => 58,
        0xffe9 => 56,
        0xffea | 0xfe03 => 100,
        0xffeb => 125,
        0xffec => 126,
        0xffbe..=0xffc7 => 59 + raw - 0xffbe,
        0xffc8 | 0xffc9 => 87 + raw - 0xffc8,
        0xffca..=0xffd5 => 183 + raw - 0xffca,
        0x1008_ff11 => 114,
        0x1008_ff12 => 113,
        0x1008_ff13 => 115,
        0x1008_ff14 => 164,
        0x1008_ff15 => 166,
        0x1008_ff16 => 165,
        0x1008_ff17 => 163,
        _ => return None,
    };
    Some(kernel + X_OFFSET)
}

#[cfg(test)]
mod tests {
    use super::super::{action, level_modifiers, scancode_for_keyname};
    use super::*;

    /// Every key the actions name is a key of the PC keyboard, the one its name says.
    #[test]
    fn a_named_key_is_the_key_of_that_name() {
        let scan = |name: &str| key_of(scancode_for_keyname(name).unwrap());
        for (name, key) in [
            ("return", Key::Scan(0x1c, false)),
            ("escape", Key::Scan(0x01, false)),
            ("space", Key::Scan(0x39, false)),
            ("ctrl", Key::Scan(0x1d, false)),
            ("rctrl", Key::Scan(0x1d, true)),
            ("shift", Key::Scan(0x2a, false)),
            ("ralt", Key::Scan(0x38, true)),
            ("super", Key::Scan(0x5b, true)),
            ("menu", Key::Scan(0x5d, true)),
            ("delete", Key::Scan(0x53, true)),
            ("up", Key::Scan(0x48, true)),
            ("kp_8", Key::Scan(0x48, false)),
            ("kp_enter", Key::Scan(0x1c, true)),
            ("f1", Key::Scan(0x3b, false)),
            ("f12", Key::Scan(0x58, false)),
            ("f13", Key::Scan(0x64, false)),
            ("f24", Key::Scan(0x76, false)),
            ("numlock", Key::Virtual(VK_NUMLOCK)),
            ("pause", Key::Virtual(VK_PAUSE)),
            ("printscreen", Key::Virtual(VK_SNAPSHOT)),
        ] {
            assert_eq!(scan(name), Some(key), "{name}");
        }
        for keycode in 1..=255 {
            if let Some(Key::Scan(scan, extended)) = key_of(keycode) {
                assert_eq!(keycode_of(scan, extended), Some(keycode));
            }
        }
    }

    /// A character resolves to one answer each, in order: its key and the modifiers it takes, or
    /// none, and then it is typed as itself.
    #[test]
    fn a_character_resolves_to_its_key_and_level() {
        let asked = ['a', 'A', '1', '!', '한', '\n'].map(keysym_for_char);
        let found = Desktop.resolve_keysyms(&asked);
        assert_eq!(found.len(), asked.len());
        let us = keycode_of(0x1e, false).unwrap();
        assert_eq!(found[..2], [(us, 0), (us, 1)]);
        assert_eq!(found[2].0, found[3].0);
        assert_eq!((found[2].1, found[3].1), (0, 1));
        assert_eq!(found[4], (0, 0));
        assert_eq!(found[5], (36, 0));
        assert_eq!(
            level_modifiers(found[1].1, 0, Desktop.altgr_keycode()),
            [50]
        );
        Desktop.with_transient_keysyms(&asked[4..5], &mut |bound| {
            assert_eq!(bound[&asked[4]], CHARACTER + u32::from('한'));
        });
    }

    /// The names of X stand for their keysyms, in any case.
    #[test]
    fn a_keysym_is_known_by_name() {
        for (name, raw) in [
            ("minus", 0x2d),
            ("Minus", 0x2d),
            ("bracketleft", 0x5b),
            ("udiaeresis", 0xfc),
            ("Udiaeresis", 0xdc),
            ("Page_Up", 0xff55),
            ("XF86AudioMute", 0x1008_ff12),
            ("no such key", 0),
        ] {
            assert_eq!(keysym_named(name), raw, "{name}");
        }
    }

    /// Every pixel of every desktop's width is hit by the steps counted for it.
    #[test]
    fn a_step_names_its_pixel() {
        for size in [800, 1366, 1920, 3840, 7680, 11_520] {
            for at in 0..size {
                let step = i64::from(steps(at - 640, -640, size));
                assert_eq!(step * i64::from(size) / 65_536, i64::from(at), "of {size}");
                assert!(step < 65_536);
            }
        }
        assert_eq!(steps(5000, 0, 1920), steps(1919, 0, 1920));
        assert_eq!((notches(3.0), notches(-1.0)), (360, -120));
    }

    /// A click goes where it is told, and a screenshot is the size it says.
    #[test]
    #[ignore = "requires an interactive Windows desktop; moves the mouse pointer"]
    fn the_desktop_is_moved_on_and_read() {
        let reply = action(r#"{"action":"mouse_move","coordinate":[123,45]}"#).unwrap();
        assert!(reply.contains("\"ok\""), "{reply}");
        assert_eq!(Desktop.cursor_pos().unwrap(), (123.0, 45.0));
        let (width, height) = Desktop.fb_size().unwrap();
        let png = Desktop.screenshot_png(0).unwrap();
        let picture = image::load_from_memory(&png).unwrap();
        assert_eq!(
            (picture.width() as i32, picture.height() as i32),
            (width, height)
        );
        assert!(Desktop.screenshot_png(99).is_err());
    }
}
