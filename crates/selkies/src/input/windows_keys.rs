/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows keys that keysyms name, apart from the characters a layout carries.
//!
//! The keyboard shim numbers keys with one byte. Here that byte is the key's virtual-key code,
//! which names one key but for the keypad's: its Enter and, with Num Lock off, its arrows and
//! editing keys share the virtual keys of the ones beside it, and only the extended-key flag tells
//! them apart. Those get a number of their own from the codes Windows leaves unassigned, and
//! [`physical`] says which key a number presses. Nothing here calls Windows, so the table is
//! tested on every platform.

/// The first of the numbers standing for the keypad's twins.
const TWINS_FROM: u8 = 0x97;

/// The keypad's keys that share a virtual key with another: keysym, virtual key, and whether it is
/// the one with the extended flag, numbered in this order from [`TWINS_FROM`] and then
/// [`TWINS_MORE_FROM`].
const TWINS: [(u32, u8, bool); 11] = [
    (0xff8d, 0x0d, true),  // KP_Enter, VK_RETURN
    (0xff95, 0x24, false), // KP_Home
    (0xff96, 0x25, false), // KP_Left
    (0xff97, 0x26, false), // KP_Up
    (0xff98, 0x27, false), // KP_Right
    (0xff99, 0x28, false), // KP_Down
    (0xff9a, 0x21, false), // KP_Prior
    (0xff9b, 0x22, false), // KP_Next
    (0xff9c, 0x23, false), // KP_End
    (0xff9e, 0x2d, false), // KP_Insert
    (0xff9f, 0x2e, false), // KP_Delete
];

/// Where the numbers go on once the nine unassigned codes from [`TWINS_FROM`] are used.
const TWINS_MORE_FROM: u8 = 0x88;

/// Keysyms and the virtual key each names, the runs of digits and function keys apart.
const NAMED: &[(u32, u8)] = &[
    (0xff08, 0x08), // BackSpace
    (0xff09, 0x09), // Tab
    (0xfe20, 0x09), // ISO_Left_Tab
    (0xff89, 0x09), // KP_Tab
    (0xff0b, 0x0c), // Clear
    (0xff9d, 0x0c), // KP_Begin, the keypad's 5
    (0xff0d, 0x0d), // Return
    (0xff13, 0x13), // Pause
    (0xff14, 0x91), // Scroll_Lock
    (0xff1b, 0x1b), // Escape
    (0xff50, 0x24), // Home
    (0xff51, 0x25), // Left
    (0xff52, 0x26), // Up
    (0xff53, 0x27), // Right
    (0xff54, 0x28), // Down
    (0xff55, 0x21), // Prior
    (0xff56, 0x22), // Next
    (0xff57, 0x23), // End
    (0xff61, 0x2c), // Print
    (0xff63, 0x2d), // Insert
    (0xff67, 0x5d), // Menu
    (0xff6a, 0x2f), // Help
    (0xff6b, 0x03), // Break
    (0xff7f, 0x90), // Num_Lock
    (0xffff, 0x2e), // Delete
    (0x0020, 0x20), // space
    (0xff80, 0x20), // KP_Space
    (0xffaa, 0x6a), // KP_Multiply
    (0xffab, 0x6b), // KP_Add
    (0xffac, 0x6c), // KP_Separator
    (0xffad, 0x6d), // KP_Subtract
    (0xffae, 0x6e), // KP_Decimal
    (0xffaf, 0x6f), // KP_Divide
    // The keys of the Korean and Japanese keyboards, which an input method acts on.
    (0xff21, 0x19),      // Kanji
    (0xff22, 0x1d),      // Muhenkan
    (0xff23, 0x1c),      // Henkan
    (0xff24, 0xf5),      // Romaji
    (0xff25, 0xf2),      // Hiragana
    (0xff26, 0xf1),      // Katakana
    (0xff27, 0xf2),      // Hiragana_Katakana
    (0xff28, 0xf4),      // Zenkaku
    (0xff29, 0xf3),      // Hankaku
    (0xff2a, 0xf3),      // Zenkaku_Hankaku
    (0xff2d, 0x15),      // Kana_Lock
    (0xff2e, 0x15),      // Kana_Shift
    (0xff2f, 0xf0),      // Eisu_Shift
    (0xff30, 0xf0),      // Eisu_toggle
    (0xff31, 0x15),      // Hangul
    (0xff34, 0x19),      // Hangul_Hanja
    (0xff38, 0x17),      // Hangul_Jeonja
    (0x1008_ff11, 0xae), // XF86AudioLowerVolume
    (0x1008_ff12, 0xad), // XF86AudioMute
    (0x1008_ff13, 0xaf), // XF86AudioRaiseVolume
    (0x1008_ff14, 0xb3), // XF86AudioPlay
    (0x1008_ff15, 0xb2), // XF86AudioStop
    (0x1008_ff16, 0xb1), // XF86AudioPrev
    (0x1008_ff17, 0xb0), // XF86AudioNext
];

/// The modifiers and locks: keysym and virtual key.
const MODIFIERS: &[(u32, u8)] = &[
    (0xffe1, 0xa0), // Shift_L
    (0xffe2, 0xa1), // Shift_R
    (0xffe3, 0xa2), // Control_L
    (0xffe4, 0xa3), // Control_R
    (0xffe5, 0x14), // Caps_Lock
    (0xffe7, 0x5b), // Meta_L
    (0xffe8, 0x5c), // Meta_R
    (0xffe9, 0xa4), // Alt_L
    (0xffea, 0xa5), // Alt_R
    (0xffeb, 0x5b), // Super_L
    (0xffec, 0x5c), // Super_R
    (0xfe03, 0xa5), // ISO_Level3_Shift
    (0xff7e, 0xa5), // Mode_switch
];

/// Virtual keys whose own key carries the extended flag. `MapVirtualKeyEx` gives the scan code of
/// their keypad twins, so it cannot be asked.
const EXTENDED: &[u8] = &[
    0x03, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2c, 0x2d, 0x2e, 0x5b, 0x5c, 0x5d, 0x6f,
    0x90, 0xa3, 0xa5,
];

/// The scan codes of the input method keys, which `MapVirtualKeyEx` knows only under a Korean or a
/// Japanese layout. Virtual keys 0x15 and 0x19 are read as the Korean keys, the ones whose layout
/// may put them elsewhere.
const IME_SCANS: &[(u8, u8)] = &[
    (0x15, 0x72),
    (0x19, 0x71),
    (0x1c, 0x79),
    (0x1d, 0x7b),
    (0xf0, 0x3a),
    (0xf1, 0x70),
    (0xf2, 0x70),
    (0xf3, 0x29),
    (0xf4, 0x29),
];

/// The key a number presses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Physical {
    pub vk: u8,
    /// The extended flag; false leaves it to the prefix of the scan code the layout gives.
    pub extended: bool,
    /// The key is the keypad's twin, whose flag is as `extended` says whatever the scan code.
    pub twin: bool,
    /// The scan code where the layout has none.
    pub scan: u8,
}

/// The number of the `at`th twin.
fn twin_number(at: usize) -> u8 {
    let first = usize::from(0xa0 - TWINS_FROM);
    if at < first {
        TWINS_FROM + at as u8
    } else {
        TWINS_MORE_FROM + (at - first) as u8
    }
}

/// Every keysym with a key of its own, with the key's number.
pub fn named() -> impl Iterator<Item = (u32, u8)> {
    let twins = (0..TWINS.len()).map(|at| (TWINS[at].0, twin_number(at)));
    let digits = (0..10).map(|n| (0xffb0 + u32::from(n), 0x60 + n));
    let functions = (0..24).map(|n| (0xffbe + u32::from(n), 0x70 + n));
    let keypad_functions = (0..4).map(|n| (0xff91 + u32::from(n), 0x70 + n));
    NAMED
        .iter()
        .chain(MODIFIERS)
        .copied()
        .chain(twins)
        .chain(digits)
        .chain(functions)
        .chain(keypad_functions)
}

/// The numbers of the modifiers and locks.
pub fn modifiers() -> impl Iterator<Item = u8> {
    MODIFIERS
        .iter()
        .map(|(_, vk)| *vk)
        .chain([0x90, 0x91 /* Num Lock and Scroll Lock */])
}

/// The key the number `code` presses.
pub fn physical(code: u8) -> Physical {
    if let Some(at) = (0..TWINS.len()).find(|at| twin_number(*at) == code) {
        let (_, vk, extended) = TWINS[at];
        return Physical {
            vk,
            extended,
            twin: true,
            scan: 0,
        };
    }
    Physical {
        vk: code,
        extended: EXTENDED.contains(&code),
        twin: false,
        scan: IME_SCANS
            .iter()
            .find(|(vk, _)| *vk == code)
            .map_or(0, |(_, scan)| *scan),
    }
}

/// Whether the characters of virtual key `vk` are the keypad's, which a keysym names by the
/// keypad's own names: a plain `/` or `.` is the key a program's shortcut means, not the keypad's.
pub fn on_keypad(vk: u8) -> bool {
    (0x60..=0x6f).contains(&vk)
}

/// The key a shortcut with the character of `keysym` means on a layout that has no such character:
/// a Latin letter or a digit is the key named for it on every layout, as Windows itself reads
/// Ctrl+C under a Greek or a Russian one.
pub fn chord_key(keysym: u32) -> Option<u8> {
    let ch = u8::try_from(keysym).ok()?;
    ch.is_ascii_alphanumeric().then(|| ch.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn press(keysym: u32) -> Physical {
        let code = named().find(|(k, _)| *k == keysym).expect("a named key").1;
        physical(code)
    }

    #[test]
    fn a_keysym_is_named_once() {
        let mut seen = HashSet::new();
        for (keysym, code) in named() {
            assert!(seen.insert(keysym), "{keysym:#x} twice");
            assert!(code != 0, "{keysym:#x} has no key");
        }
    }

    #[test]
    fn the_numbers_of_the_twins_are_no_other_key() {
        let twins: HashMap<u8, u32> = (0..TWINS.len())
            .map(|at| (twin_number(at), TWINS[at].0))
            .collect();
        assert_eq!(twins.len(), TWINS.len());
        for (keysym, code) in named() {
            if let Some(twin) = twins.get(&code) {
                assert_eq!(*twin, keysym);
            }
        }
        for code in twins.keys() {
            assert!(
                (0x97..=0x9f).contains(code) || (0x88..=0x8f).contains(code),
                "{code:#x} is a key of Windows"
            );
        }
    }

    #[test]
    fn keypad_navigation_is_navigation_and_not_the_key_beside_it() {
        // Each keypad keysym and the one of the key beside it, with their virtual key.
        for (keypad, beside, vk) in [
            (0xff95, 0xff50, 0x24),
            (0xff96, 0xff51, 0x25),
            (0xff97, 0xff52, 0x26),
            (0xff98, 0xff53, 0x27),
            (0xff99, 0xff54, 0x28),
            (0xff9a, 0xff55, 0x21),
            (0xff9b, 0xff56, 0x22),
            (0xff9c, 0xff57, 0x23),
            (0xff9e, 0xff63, 0x2d),
            (0xff9f, 0xffff, 0x2e),
        ] {
            let (on_pad, own) = (press(keypad), press(beside));
            assert_eq!((on_pad.vk, on_pad.extended), (vk, false), "{keypad:#x}");
            assert_eq!((own.vk, own.extended), (vk, true), "{beside:#x}");
        }
        assert_eq!(press(0xff9d).vk, 0x0c, "the 5 without Num Lock is Clear");
    }

    #[test]
    fn the_two_enter_keys_differ_by_the_extended_flag() {
        let (enter, keypad) = (press(0xff0d), press(0xff8d));
        assert_eq!((enter.vk, enter.extended), (0x0d, false));
        assert_eq!(
            (keypad.vk, keypad.extended, keypad.twin),
            (0x0d, true, true)
        );
    }

    #[test]
    fn the_input_method_keys_have_a_key_and_a_scan_code() {
        for (keysym, vk) in [
            (0xff31, 0x15),
            (0xff34, 0x19),
            (0xff2d, 0x15),
            (0xff27, 0xf2),
            (0xff23, 0x1c),
            (0xff22, 0x1d),
            (0xff30, 0xf0),
            (0xff2a, 0xf3),
            (0xff28, 0xf4),
            (0xff21, 0x19),
        ] {
            let key = press(keysym);
            assert_eq!(key.vk, vk, "{keysym:#x}");
            assert_ne!(key.scan, 0, "{keysym:#x}");
        }
    }

    #[test]
    fn runs_reach_their_last_key() {
        assert_eq!(press(0xffb9).vk, 0x69);
        assert_eq!(press(0xffd5).vk, 0x87);
        assert!(on_keypad(press(0xffaf).vk) && press(0xffaf).extended);
    }

    #[test]
    fn a_shortcut_names_latin_letters_and_digits_alone() {
        assert_eq!(chord_key(u32::from(b'c')), Some(b'C'));
        assert_eq!(chord_key(u32::from(b'C')), Some(b'C'));
        assert_eq!(chord_key(u32::from(b'7')), Some(b'7'));
        assert_eq!(chord_key(u32::from(b'/')), None);
        assert_eq!(chord_key(0x06c3), None);
    }
}
