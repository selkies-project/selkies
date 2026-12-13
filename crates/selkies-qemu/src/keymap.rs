// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Linux evdev to QEMU key-number and button-index translation.
//!
//! Wayland supplies evdev codes without X11's eight-key offset. QEMU's D-Bus keyboard expects
//! AT set-1 key numbers: extended `E0` keys carry bit 8, while the two Meta keys use QEMU's
//! special `0xdb` and `0xdc` values. QEMU performs the later QKeyCode conversion itself.

use tracing::debug;

/// QEMU's left Meta key number.
pub const QEMU_KEY_META_LEFT: u32 = 0xdb;
/// QEMU's right Meta key number.
pub const QEMU_KEY_META_RIGHT: u32 = 0xdc;
/// QEMU's vertical wheel-up button index.
pub const QEMU_BUTTON_WHEEL_UP: u32 = 3;
/// QEMU's vertical wheel-down button index.
pub const QEMU_BUTTON_WHEEL_DOWN: u32 = 4;
/// QEMU's horizontal wheel-left button index.
pub const QEMU_BUTTON_WHEEL_LEFT: u32 = 7;
/// QEMU's horizontal wheel-right button index.
pub const QEMU_BUTTON_WHEEL_RIGHT: u32 = 8;

/// Converts an evdev key code to QEMU's D-Bus key number.
pub fn evdev_to_qemu(code: u32) -> Option<u32> {
    match code {
        1..=83 | 86..=88 => Some(code),
        96 => Some(0x100 | 0x1c),
        97 => Some(0x100 | 0x1d),
        98 => Some(0x100 | 0x35),
        100 => Some(0x100 | 0x38),
        102 => Some(0x100 | 0x47),
        103 => Some(0x100 | 0x48),
        104 => Some(0x100 | 0x49),
        105 => Some(0x100 | 0x4b),
        106 => Some(0x100 | 0x4d),
        107 => Some(0x100 | 0x4f),
        108 => Some(0x100 | 0x50),
        109 => Some(0x100 | 0x51),
        110 => Some(0x100 | 0x52),
        111 => Some(0x100 | 0x53),
        113 => Some(0x100 | 0x20),
        114 => Some(0x100 | 0x2e),
        115 => Some(0x100 | 0x30),
        117 => Some(0x59),
        125 => Some(QEMU_KEY_META_LEFT),
        126 => Some(QEMU_KEY_META_RIGHT),
        127 => Some(0x100 | 0x5d),
        _ => {
            debug!(target: "input", evdev_code = code, "unknown evdev key code ignored");
            None
        }
    }
}

/// Converts a Linux `BTN_*` code to QEMU's mouse button index.
pub fn linux_button_to_qemu(button: u32) -> Option<u32> {
    match button {
        0x110 => Some(0),
        0x112 => Some(1),
        0x111 => Some(2),
        0x113 => Some(5),
        0x114 => Some(6),
        _ => {
            debug!(target: "input", linux_button = button, "unknown evdev mouse button ignored");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_extended_and_meta_keys_match_qemu_numbers() {
        assert_eq!(evdev_to_qemu(30), Some(0x1e));
        assert_eq!(evdev_to_qemu(88), Some(0x58));
        assert_eq!(evdev_to_qemu(97), Some(0x11d));
        assert_eq!(evdev_to_qemu(111), Some(0x153));
        assert_eq!(evdev_to_qemu(125), Some(QEMU_KEY_META_LEFT));
        assert_eq!(evdev_to_qemu(0), None);
        assert_eq!(evdev_to_qemu(84), None);
        assert_eq!(evdev_to_qemu(99), None);
    }

    #[test]
    fn unknown_evdev_keys_and_buttons_return_none_without_panicking() {
        for code in [0, 84, 99, u32::MAX] {
            assert_eq!(evdev_to_qemu(code), None);
        }
        for button in [0, 0x115, u32::MAX] {
            assert_eq!(linux_button_to_qemu(button), None);
        }
    }

    #[test]
    fn pointer_buttons_use_qemu_indices() {
        assert_eq!(linux_button_to_qemu(0x110), Some(0));
        assert_eq!(linux_button_to_qemu(0x112), Some(1));
        assert_eq!(linux_button_to_qemu(0x111), Some(2));
        assert_eq!(linux_button_to_qemu(0x113), Some(5));
        assert_eq!(linux_button_to_qemu(0x114), Some(6));
        assert_eq!(linux_button_to_qemu(0x115), None);
    }
}
