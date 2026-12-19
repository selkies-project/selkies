/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The published keyboard and pointer on Windows. The Linux backend publishes evdev devices
//! an application can open and read; Windows has no such node, so the same contract is served
//! by `SendInput`: a device `open` succeeds once the desktop is reachable, and each `emit`
//! becomes a keyboard or pointer event on the interactive desktop.
//!
//! Events arrive in evdev form (type, code, value) from the session's input layer, which lets
//! one event stream drive either backend. The translation here is deliberately small: the
//! keys the session publishes are the standard PC set, and the pointer publishes relative
//! motion, five buttons, and two wheels.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;

use crate::gamepad::abi::{
    AbsInfo, BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, EV_KEY, EV_REL, REL_HWHEEL,
    REL_WHEEL, REL_X, REL_Y,
};

/// The evdev capability sets a device advertises.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub evbits: Vec<u16>,
    pub keybits: Vec<u16>,
    pub relbits: Vec<u16>,
    pub absbits: Vec<u16>,
    pub mscbits: Vec<u16>,
    pub props: Vec<u16>,
    /// The range and resolution each absolute axis declares.
    pub absinfo: Vec<(u16, AbsInfo)>,
}

/// A device the session publishes: its key in the table, name, product id, and capabilities.
pub struct DeviceSpec {
    pub key: &'static str,
    pub name: &'static str,
    pub product: u16,
    pub caps: Capabilities,
}

/// The keyboard and pointer a session publishes.
pub fn published_device_specs() -> Vec<DeviceSpec> {
    vec![
        DeviceSpec {
            key: "keyboard",
            name: "Selkies Virtual Keyboard",
            product: 0x0001,
            caps: Capabilities {
                evbits: vec![EV_KEY],
                keybits: (1..0x110).collect(),
                ..Capabilities::default()
            },
        },
        DeviceSpec {
            key: "pointer",
            name: "Selkies Virtual Pointer",
            product: 0x0002,
            caps: Capabilities {
                evbits: vec![EV_KEY, EV_REL],
                keybits: vec![BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA],
                relbits: vec![REL_X, REL_Y, REL_WHEEL, REL_HWHEEL],
                absbits: vec![],
                ..Capabilities::default()
            },
        },
    ]
}

/// Whether the session publishes its keyboard and pointer: only when asked, and never under
/// host capture, where the session belongs to a compositor reading the kernel's own devices.
pub fn publish_wanted(enabled: bool, wayland_host_display: &str) -> bool {
    enabled && wayland_host_display.trim().is_empty()
}

/// One published keyboard or pointer on the Windows desktop.
pub struct VirtualInputDevice {
    spec: DeviceSpec,
    open: AtomicBool,
}

impl VirtualInputDevice {
    /// A device by identity, as the Linux dynamic pool builds one; on Windows no backend
    /// publishes it (a motion sensor node has no Windows reader), so the identity beyond
    /// the product is held only in the spec the caller already keeps.
    pub fn new(
        _name: &str,
        _vendor: u16,
        product: u16,
        caps: Capabilities,
        _sock_dir: &Path,
        _phys: &str,
        _uniq: &str,
    ) -> Arc<VirtualInputDevice> {
        Arc::new(VirtualInputDevice {
            spec: DeviceSpec {
                key: "",
                name: "",
                product,
                caps,
            },
            open: AtomicBool::new(false),
        })
    }

    /// A published device from its spec; the socket directory is unused on Windows.
    pub fn from_spec(spec: &DeviceSpec, _sock_dir: &Path) -> Arc<VirtualInputDevice> {
        Arc::new(VirtualInputDevice {
            spec: DeviceSpec {
                key: spec.key,
                name: spec.name,
                product: spec.product,
                caps: spec.caps.clone(),
            },
            open: AtomicBool::new(false),
        })
    }

    /// Bring the device up. `SendInput` needs an interactive desktop, which a service session
    /// may not have; the answer says whether events can be delivered.
    pub async fn open(self: &Arc<Self>, _kernel: bool) -> bool {
        let probe = INPUT {
            r#type: INPUT_MOUSE,
            ..Default::default()
        };
        let sent = unsafe { SendInput(&[probe], std::mem::size_of::<INPUT>() as i32) };
        let ready = sent == 1;
        self.open.store(ready, Ordering::Release);
        ready
    }

    /// The device's published name, for the session's log line.
    pub fn name(&self) -> &str {
        self.spec.name
    }

    /// Whether the device is up.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Send one evdev event as a Win32 input.
    pub fn emit(&self, ev_type: u16, code: u16, value: i32) {
        if !self.is_open() {
            return;
        }
        let input = if ev_type == EV_KEY {
            let Some(vk) = key_to_vk(code) else {
                return;
            };
            let flags = if value == 0 {
                KEYEVENTF_KEYUP
            } else {
                Default::default()
            };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        } else if ev_type == EV_REL {
            let (flags, amount) = match code {
                REL_X => (MOUSEEVENTF_MOVE, value),
                REL_Y => (MOUSEEVENTF_MOVE, value),
                REL_WHEEL => (MOUSEEVENTF_WHEEL, value.wrapping_mul(WHEEL_DELTA as i32)),
                REL_HWHEEL => (MOUSEEVENTF_HWHEEL, value.wrapping_mul(WHEEL_DELTA as i32)),
                BTN_LEFT if value != 0 => (MOUSEEVENTF_LEFTDOWN, 0),
                BTN_LEFT => (MOUSEEVENTF_LEFTUP, 0),
                BTN_RIGHT if value != 0 => (MOUSEEVENTF_RIGHTDOWN, 0),
                BTN_RIGHT => (MOUSEEVENTF_RIGHTUP, 0),
                BTN_MIDDLE if value != 0 => (MOUSEEVENTF_MIDDLEDOWN, 0),
                BTN_MIDDLE => (MOUSEEVENTF_MIDDLEUP, 0),
                BTN_SIDE if value != 0 => (MOUSEEVENTF_XDOWN, 1),
                BTN_SIDE => (MOUSEEVENTF_XUP, 1),
                BTN_EXTRA if value != 0 => (MOUSEEVENTF_XDOWN, 2),
                BTN_EXTRA => (MOUSEEVENTF_XUP, 2),
                _ => return,
            };
            let (dx, dy) = if code == REL_X {
                (amount, 0)
            } else if code == REL_Y {
                (0, amount)
            } else {
                (0, 0)
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: amount as u32,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        } else {
            return;
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// The standard PC evdev keycodes the session publishes, mapped to Win32 virtual keys.
fn key_to_vk(code: u16) -> Option<u16> {
    Some(match code {
        1 => 0x1B, // ESC
        2 => 0x31, // 1
        3 => 0x32,
        4 => 0x33,
        5 => 0x34,
        6 => 0x35,
        7 => 0x36,
        8 => 0x37,
        9 => 0x38,
        10 => 0x39,
        11 => 0x30,
        12 => 0xBD, // -
        13 => 0xBB, // =
        14 => 0x08, // backspace
        15 => 0x09, // tab
        16 => 0x51,
        17 => 0x57,
        18 => 0x45,
        19 => 0x52,
        20 => 0x54,
        21 => 0x59,
        22 => 0x55,
        23 => 0x49,
        24 => 0x4F,
        25 => 0x50,
        26 => 0x5B,
        27 => 0x5D,
        28 => 0x0D,
        29 => 0x11, // left ctrl
        30 => 0x41,
        31 => 0x53,
        32 => 0x44,
        33 => 0x46,
        34 => 0x47,
        35 => 0x48,
        36 => 0x4A,
        37 => 0x4B,
        38 => 0x4C,
        39 => 0x3B,
        40 => 0x27,
        41 => 0x3C,
        42 => 0x10, // left shift
        43 => 0x5C,
        44 => 0x2D,
        45 => 0x14, // right shift, comma, caps
        46 => 0x4D,
        47 => 0x4E,
        48 => 0xBC,
        49 => 0xBE,
        50 => 0xBF,
        51 => 0x30,
        52 => 0xA0,
        53 => 0xA2, // 0, left shift, left ctrl
        57 => 0x20, // space
        58 => 0x14, // caps lock
        59 => 0x70,
        60 => 0x71,
        61 => 0x72,
        62 => 0x73,
        63 => 0x74,
        64 => 0x75,
        65 => 0x76,
        66 => 0x77,
        67 => 0x78,
        68 => 0x79,
        79 => 0x25,
        80 => 0x26,
        81 => 0x27,
        82 => 0x28,  // arrows
        111 => 0x6F, // delete
        _ => return None,
    })
}
