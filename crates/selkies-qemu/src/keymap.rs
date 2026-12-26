// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Linux evdev to QEMU `qnum` key-number and mouse-button translation.
//!
//! Wayland supplies raw Linux `evdev` keycodes without X11's eight-key offset. QEMU's
//! `org.qemu.Display1.Keyboard` expects QEMU `qnum` key numbers (XT set-1 scancodes with bit 7,
//! `0x80`, set for `E0`-prefixed extended keys), which `qemu_input_key_number_to_qcode` translates
//! into `QKeyCode`.

use log::debug;

/// QEMU `qnum` for left Meta (`0x80 | 0x5b`).
pub const QEMU_KEY_META_LEFT: u32 = 0xdb;
/// QEMU `qnum` for right Meta (`0x80 | 0x5c`).
pub const QEMU_KEY_META_RIGHT: u32 = 0xdc;
/// QEMU's vertical wheel-up button index.
pub const QEMU_BUTTON_WHEEL_UP: u32 = 3;
/// QEMU's vertical wheel-down button index.
pub const QEMU_BUTTON_WHEEL_DOWN: u32 = 4;
/// QEMU's horizontal wheel-left button index.
pub const QEMU_BUTTON_WHEEL_LEFT: u32 = 7;
/// QEMU's horizontal wheel-right button index.
pub const QEMU_BUTTON_WHEEL_RIGHT: u32 = 8;

/// Converts a Linux `evdev` keycode to a QEMU `qnum` key number.
pub fn evdev_to_qemu(code: u32) -> Option<u32> {
    match code {
        1..=83 | 86..=88 => Some(code),
        85 => Some(0x76),                // KEY_ZENKAKUHANKAKU
        89 => Some(0x73),                // KEY_RO
        90 => Some(0x78),                // KEY_KATAKANA
        91 => Some(0x77),                // KEY_HIRAGANA
        92 => Some(0x79),                // KEY_HENKAN
        93 => Some(0x70),                // KEY_KATAKANAHIRAGANA
        94 => Some(0x7b),                // KEY_MUHENKAN
        96 => Some(0x80 | 0x1c),         // KEY_KPENTER
        97 => Some(0x80 | 0x1d),         // KEY_RIGHTCTRL
        98 => Some(0x80 | 0x35),         // KEY_KPSLASH
        99 => Some(0x80 | 0x37),         // KEY_SYSRQ (PrintScreen)
        100 => Some(0x80 | 0x38),        // KEY_RIGHTALT
        102 => Some(0x80 | 0x47),        // KEY_HOME
        103 => Some(0x80 | 0x48),        // KEY_UP
        104 => Some(0x80 | 0x49),        // KEY_PAGEUP
        105 => Some(0x80 | 0x4b),        // KEY_LEFT
        106 => Some(0x80 | 0x4d),        // KEY_RIGHT
        107 => Some(0x80 | 0x4f),        // KEY_END
        108 => Some(0x80 | 0x50),        // KEY_DOWN
        109 => Some(0x80 | 0x51),        // KEY_PAGEDOWN
        110 => Some(0x80 | 0x52),        // KEY_INSERT
        111 => Some(0x80 | 0x53),        // KEY_DELETE
        113 => Some(0x80 | 0x20),        // KEY_MUTE
        114 => Some(0x80 | 0x2e),        // KEY_VOLUMEDOWN
        115 => Some(0x80 | 0x30),        // KEY_VOLUMEUP
        116 => Some(0x80 | 0x5e),        // KEY_POWER
        117 => Some(0x59),               // KEY_KPEQUAL
        119 => Some(0x80 | 0x46),        // KEY_PAUSE
        121 => Some(0x7e),               // KEY_KPCOMMA
        122 => Some(0x72),               // KEY_HANGEUL
        123 => Some(0x71),               // KEY_HANJA
        124 => Some(0x7d),               // KEY_YEN
        125 => Some(QEMU_KEY_META_LEFT), // KEY_LEFTMETA
        126 => Some(QEMU_KEY_META_RIGHT),
        127 => Some(0x80 | 0x5d), // KEY_COMPOSE (Menu)
        128 => Some(0x80 | 0x68), // KEY_STOP
        138 => Some(0x80 | 0x75), // KEY_HELP
        139 => Some(0x80 | 0x1e), // KEY_MENU
        140 => Some(0x80 | 0x21), // KEY_CALC
        142 => Some(0x80 | 0x5f), // KEY_SLEEP
        143 => Some(0x80 | 0x63), // KEY_WAKEUP
        155 => Some(0x80 | 0x6c), // KEY_MAIL
        156 => Some(0x80 | 0x66), // KEY_BOOKMARKS
        157 => Some(0x80 | 0x6b), // KEY_COMPUTER
        158 => Some(0x80 | 0x6a), // KEY_BACK
        159 => Some(0x80 | 0x69), // KEY_FORWARD
        163 => Some(0x80 | 0x19), // KEY_NEXTSONG
        164 => Some(0x80 | 0x22), // KEY_PLAYPAUSE
        165 => Some(0x80 | 0x10), // KEY_PREVIOUSSONG
        166 => Some(0x80 | 0x24), // KEY_STOPCD
        172 => Some(0x80 | 0x32), // KEY_HOMEPAGE
        173 => Some(0x80 | 0x67), // KEY_REFRESH
        _ => {
            debug!(target: "input", "a key QEMU has no number for is ignored");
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
            debug!(target: "input", "unknown evdev mouse button {button:#x} ignored");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_extended_and_meta_keys_match_qemu_qnum_numbers() {
        assert_eq!(evdev_to_qemu(30), Some(0x1e));
        assert_eq!(evdev_to_qemu(88), Some(0x58));
        assert_eq!(evdev_to_qemu(96), Some(0x9c));
        assert_eq!(evdev_to_qemu(97), Some(0x9d));
        assert_eq!(evdev_to_qemu(99), Some(0xb7));
        assert_eq!(evdev_to_qemu(100), Some(0xb8));
        assert_eq!(evdev_to_qemu(103), Some(0xc8));
        assert_eq!(evdev_to_qemu(105), Some(0xcb));
        assert_eq!(evdev_to_qemu(106), Some(0xcd));
        assert_eq!(evdev_to_qemu(108), Some(0xd0));
        assert_eq!(evdev_to_qemu(111), Some(0xd3));
        assert_eq!(evdev_to_qemu(119), Some(0xc6));
        assert_eq!(evdev_to_qemu(125), Some(QEMU_KEY_META_LEFT));
        assert_eq!(evdev_to_qemu(126), Some(QEMU_KEY_META_RIGHT));
        assert_eq!(evdev_to_qemu(127), Some(0xdd));
        assert_eq!(evdev_to_qemu(0), None);
        assert_eq!(evdev_to_qemu(84), None);
    }

    #[test]
    fn input_method_and_media_keys_reach_the_guest() {
        for (code, key) in [
            (85, 0x76),
            (90, 0x78),
            (91, 0x77),
            (122, 0x72),
            (123, 0x71),
            (140, 0xa1),
            (158, 0xea),
            (159, 0xe9),
            (163, 0x99),
            (164, 0xa2),
            (165, 0x90),
            (166, 0xa4),
            (172, 0xb2),
            (173, 0xe7),
        ] {
            assert_eq!(evdev_to_qemu(code), Some(key), "evdev {code}");
        }
    }

    #[test]
    fn unknown_evdev_keys_and_buttons_return_none_without_panicking() {
        for code in [0, 84, 250, u32::MAX] {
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
