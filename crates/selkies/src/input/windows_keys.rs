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
//! them apart. Those get a number of their own from the codes Windows leaves unassigned, and so does
//! AltGr ([`ALTGR`]); [`physical`] says which key a number presses. Nothing here calls Windows, so
//! the table is tested on every platform.

use super::keysyms::character_to_layout_keysym;
use std::collections::HashMap;

/// X's name for a level that gives nothing.
const VOID_SYMBOL: u32 = 0x00ff_ffff;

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

/// The number of AltGr, which is the right Alt key under a layout that has it. Under any other that
/// key is an Alt, as `Alt_R` always is, and a page holds AltGr for the character it sends beside it:
/// no Alt is meant then.
pub const ALTGR: u8 = 0x8f;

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
    // The right Alt key where the layout makes it AltGr.
    (0xfe03, ALTGR), // ISO_Level3_Shift
    (0xff7e, ALTGR), // Mode_switch
];

/// Virtual keys whose own key carries the extended flag. `MapVirtualKeyEx` gives the scan code of
/// their keypad twins, so it cannot be asked.
const EXTENDED: &[u8] = &[
    0x03, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2c, 0x2d, 0x2e, 0x5b, 0x5c, 0x5d, 0x6f,
    0x90, 0xa3, 0xa5,
];

/// The scan codes `MapVirtualKeyEx` does not give. It knows the input method keys' only under a
/// Korean or a Japanese layout; virtual keys 0x15 and 0x19 are read as the Korean keys, the ones
/// whose layout may put them elsewhere. Pause's begins with a prefix no event can say, `0xe1`, and
/// is the left Control key's without it: it has the one a window is told at a keyboard.
const SCANS: &[(u8, u8)] = &[
    (0x13, 0x45),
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
    /// The scan code where the layout has none an event can say.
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
    let vk = if code == ALTGR { 0xa5 } else { code };
    Physical {
        vk,
        extended: EXTENDED.contains(&vk),
        twin: false,
        scan: SCANS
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

/// The characters of a layout's keys, by virtual key: without and with Shift, then the two again
/// with AltGr where the layout has it (`altgr`), and 0 where a key gives none by itself there.
/// `typed` answers for a key, with Shift and with AltGr where true, what `ToUnicodeEx` does: how
/// many characters, less than none for a dead key, and the first.
///
/// They are the keysyms the page names the characters by, whose numbers are other ones outside
/// Latin-1: X's Arabic heh has the number of the Hebrew qof in Unicode. [`VOID_SYMBOL`] stands
/// behind them, or a key with one character would look like a bind of the keyboard shim's, which
/// has its character on every level, and be bound over.
///
/// A dead key keeps its place, or the character beside it would be pressed without its Shift: the
/// Swiss German `!` is Shift and a key that is dead by itself. The keypad's characters are left
/// out ([`on_keypad`]).
pub fn read_characters(
    altgr: bool,
    mut typed: impl FnMut(u8, bool, bool) -> (i32, u16),
) -> impl Iterator<Item = (u8, Vec<u32>)> {
    const LEVELS: [(bool, bool); 4] = [(false, false), (true, false), (false, true), (true, true)];
    let levels = &LEVELS[..if altgr { 4 } else { 2 }];
    (8u8..=255)
        .filter(|vk| !on_keypad(*vk))
        .filter_map(move |vk| {
            let mut row: Vec<u32> = levels
                .iter()
                .map(|(shift, altgr)| match typed(vk, *shift, *altgr) {
                    // With AltGr down a key may give the control character of its Ctrl chord.
                    (1, character) if !altgr || !is_control(character) => {
                        char::from_u32(u32::from(character)).map_or(0, character_to_layout_keysym)
                    }
                    _ => 0,
                })
                .collect();
            row.iter().any(|keysym| *keysym != 0).then(|| {
                row.push(VOID_SYMBOL);
                (vk, row)
            })
        })
}

/// Whether a character is none a person reads.
fn is_control(character: u16) -> bool {
    char::from_u32(u32::from(character)).is_some_and(char::is_control)
}

/// Whether a layout has AltGr: a key gives a character with Control and Alt, or is dead. `typed`
/// answers for a key with these two as [`read_characters`]'s does. The key that stands for text no
/// key types, `VK_PACKET`, answers a character of 0 under every layout.
pub fn has_altgr(mut typed: impl FnMut(u8) -> (i32, u16)) -> bool {
    (8u8..=255).any(|vk| {
        let (count, character) = typed(vk);
        count < 0 || (count > 0 && character != 0)
    })
}

/// The key that has `keysym`: one that has it by itself before one that needs Shift, and that before
/// one that needs AltGr.
pub fn key_with(symbols: &HashMap<u8, Vec<u32>>, keysym: u32) -> Option<u8> {
    symbols
        .iter()
        .filter_map(|(code, row)| Some((row.iter().position(|s| *s == keysym)?, *code)))
        .min()
        .map(|(_, code)| code)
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
    use crate::input::x11_keyboard::XTestKeyboard;
    use crate::input::x11_keyboard::testing::FakeLink;
    use std::collections::HashSet;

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
    fn altgr_is_the_right_alt_key_and_told_from_it() {
        let number = |keysym| named().find(|(k, _)| *k == keysym).expect("a named key").1;
        let alt = number(0xffea);
        for keysym in [0xfe03, 0xff7e] {
            assert_ne!(number(keysym), alt, "{keysym:#x}");
            assert_eq!(press(keysym), physical(alt), "{keysym:#x}");
            assert!(modifiers().any(|code| code == number(keysym)));
        }
    }

    #[test]
    fn a_layout_has_altgr_where_a_key_answers_to_it() {
        let has = |answer: (i32, u16)| {
            has_altgr(|vk| match vk {
                b'Q' => answer,
                0xe7 => (1, 0),
                _ => (0, 0),
            })
        };
        assert!(has((1, u16::from(b'@'))));
        assert!(has((-1, 0)), "a dead key");
        assert!(!has((0, 0)));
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
    fn pause_has_the_scan_code_a_window_is_told() {
        let pause = press(0xff13);
        assert_eq!((pause.vk, pause.extended, pause.scan), (0x13, false, 0x45));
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

    /// A dead key in a [`Table`].
    const DEAD: char = '\0';

    /// The keys of a layout that differ from country to country: virtual key, and the character
    /// without and with Shift. A space is none.
    type Table = &'static [(u8, char, char)];

    const US: Table = &[
        (0x30, '0', ')'),
        (0x31, '1', '!'),
        (0x32, '2', '@'),
        (0x33, '3', '#'),
        (0x34, '4', '$'),
        (0x35, '5', '%'),
        (0x36, '6', '^'),
        (0x37, '7', '&'),
        (0x38, '8', '*'),
        (0x39, '9', '('),
        (0x6e, '.', '.'),
        (0xba, ';', ':'),
        (0xbb, '=', '+'),
        (0xbc, ',', '<'),
        (0xbd, '-', '_'),
        (0xbe, '.', '>'),
        (0xbf, '/', '?'),
        (0xc0, '`', '~'),
        (0xdb, '[', '{'),
        (0xdc, '\\', '|'),
        (0xdd, ']', '}'),
        (0xde, '\'', '"'),
        (0xe2, '\\', '|'),
    ];

    const GERMAN: Table = &[
        (0x30, '0', '='),
        (0x31, '1', '!'),
        (0x32, '2', '"'),
        (0x33, '3', '§'),
        (0x34, '4', '$'),
        (0x35, '5', '%'),
        (0x36, '6', '&'),
        (0x37, '7', '/'),
        (0x38, '8', '('),
        (0x39, '9', ')'),
        (0x6e, ',', ','),
        (0xba, 'ü', 'Ü'),
        (0xbb, '+', '*'),
        (0xbc, ',', ';'),
        (0xbd, '-', '_'),
        (0xbe, '.', ':'),
        (0xbf, '#', '\''),
        (0xc0, 'ö', 'Ö'),
        (0xdb, 'ß', '?'),
        (0xdc, DEAD, '°'),
        (0xdd, DEAD, DEAD),
        (0xde, 'ä', 'Ä'),
        (0xe2, '<', '>'),
    ];

    const SWISS_GERMAN: Table = &[
        (0x30, '0', '='),
        (0x31, '1', '+'),
        (0x32, '2', '"'),
        (0x33, '3', '*'),
        (0x34, '4', 'ç'),
        (0x35, '5', '%'),
        (0x36, '6', '&'),
        (0x37, '7', '/'),
        (0x38, '8', '('),
        (0x39, '9', ')'),
        (0x6e, '.', '.'),
        (0xba, 'ü', 'è'),
        (0xbc, ',', ';'),
        (0xbd, '-', '_'),
        (0xbe, '.', ':'),
        (0xbf, '§', '°'),
        (0xc0, DEAD, '!'),
        (0xdb, '\'', '?'),
        (0xdc, 'ä', 'à'),
        (0xdd, DEAD, DEAD),
        (0xde, 'ö', 'é'),
        (0xdf, '$', '£'),
        (0xe2, '<', '>'),
    ];

    const FRENCH: Table = &[
        (0x30, 'à', '0'),
        (0x31, '&', '1'),
        (0x32, 'é', '2'),
        (0x33, '"', '3'),
        (0x34, '\'', '4'),
        (0x35, '(', '5'),
        (0x36, '-', '6'),
        (0x37, 'è', '7'),
        (0x38, '_', '8'),
        (0x39, 'ç', '9'),
        (0x6e, '.', '.'),
        (0xba, '$', '£'),
        (0xbb, '=', '+'),
        (0xbc, ',', '?'),
        (0xbe, ';', '.'),
        (0xbf, ':', '/'),
        (0xc0, 'ù', '%'),
        (0xdb, ')', '°'),
        (0xdc, '*', 'µ'),
        (0xdd, DEAD, DEAD),
        (0xdf, '!', '§'),
        (0xe2, '<', '>'),
    ];

    /// What the keys of a layout give with AltGr: virtual key, and the character without and with
    /// Shift. A space is none.
    const GERMAN_ALTGR: Table = &[
        (0x32, '²', ' '),
        (0x33, '³', ' '),
        (0x37, '{', ' '),
        (0x38, '[', ' '),
        (0x39, ']', ' '),
        (0x30, '}', ' '),
        (b'E', '€', ' '),
        (b'M', 'µ', ' '),
        (b'Q', '@', ' '),
        (0xbb, '~', ' '),
        (0xdb, '\\', 'ẞ'),
        (0xe2, '|', ' '),
    ];

    /// What `ToUnicodeEx` answers for a key with AltGr, one whose Ctrl chord has a control
    /// character among them.
    fn typed_with_altgr(table: Table, vk: u8, shift: bool) -> (i32, u16) {
        if vk == 0x08 {
            return (1, 0x7f);
        }
        let character =
            table
                .iter()
                .find(|(key, ..)| *key == vk)
                .map_or(
                    ' ',
                    |(_, plain, shifted)| if shift { *shifted } else { *plain },
                );
        match character {
            ' ' => (0, 0),
            character => (1, character as u16),
        }
    }

    /// What `ToUnicodeEx` answers for a key of `table`, whose letters and keypad are every
    /// layout's.
    fn typed(table: Table, vk: u8, shift: bool) -> (i32, u16) {
        let of = |plain: char, shifted: char| match if shift { shifted } else { plain } {
            DEAD => (-1, 0),
            character => (1, character as u16),
        };
        if let Some((_, plain, shifted)) = table.iter().find(|(key, ..)| *key == vk) {
            return of(*plain, *shifted);
        }
        match vk {
            0x20 => of(' ', ' '),
            b'A'..=b'Z' => of(char::from(vk.to_ascii_lowercase()), char::from(vk)),
            0x60..=0x69 if !shift => (1, u16::from(vk - 0x60 + b'0')),
            0x6a | 0x6b | 0x6d | 0x6f => (1, u16::from(vk - 0x6a + b'*')),
            _ => (0, 0),
        }
    }

    /// The keyboard shim over `table`, as the link gives it the layout.
    fn keyboard(table: Table) -> XTestKeyboard<FakeLink> {
        shim(read_characters(false, |vk, shift, _| typed(table, vk, shift)).collect())
    }

    /// The same over a German layout with its AltGr.
    fn german_keyboard() -> XTestKeyboard<FakeLink> {
        let rows = read_characters(true, |vk, shift, altgr| {
            if altgr {
                typed_with_altgr(GERMAN_ALTGR, vk, shift)
            } else {
                typed(GERMAN, vk, shift)
            }
        });
        shim(rows.collect())
    }

    fn shim(mut rows: HashMap<u8, Vec<u32>>) -> XTestKeyboard<FakeLink> {
        for (keysym, code) in named() {
            rows.entry(code).or_insert_with(|| vec![keysym, keysym]);
        }
        XTestKeyboard::new(FakeLink::new(rows, modifiers().collect()))
    }

    const LAYOUTS: [(&str, Table); 4] = [
        ("US", US),
        ("German", GERMAN),
        ("Swiss German", SWISS_GERMAN),
        ("French", FRENCH),
    ];

    /// Every character of the four layouts is typed by a key that has it, with Shift where the
    /// layout wants Shift, and by none of the keypad's.
    #[test]
    fn a_character_is_pressed_as_its_layout_has_it() {
        for (name, table) in LAYOUTS {
            let mut keyboard = keyboard(table);
            let letters = (b'a'..=b'z').map(|c| {
                let upper = c.to_ascii_uppercase();
                (upper, char::from(c), char::from(upper))
            });
            let signs = table.iter().copied().filter(|(vk, ..)| !on_keypad(*vk));
            for (vk, plain, shifted) in letters.chain(signs) {
                for (character, shift) in [(plain, false), (shifted, true)] {
                    if character == DEAD {
                        continue;
                    }
                    let (code, mods, _) = keyboard.resolve(u32::from(character)).unwrap();
                    assert!(!on_keypad(code), "{name}: {character} on the keypad");
                    let (count, unit) = typed(table, code, !mods.is_empty());
                    assert_eq!(
                        (count, u32::from(unit)),
                        (1, u32::from(character)),
                        "{name}: {character} of key {vk:#x}, Shift {shift}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_sign_has_the_key_and_the_shift_a_person_presses() {
        for (name, table, character, vk, shift) in [
            ("US", US, '/', 0xbf, false),
            ("US", US, '.', 0xbe, false),
            ("US", US, '*', 0x38, true),
            ("US", US, '\\', 0xdc, false),
            ("German", GERMAN, '/', 0x37, true),
            ("German", GERMAN, '+', 0xbb, false),
            ("German", GERMAN, '°', 0xdc, true),
            ("Swiss German", SWISS_GERMAN, '!', 0xc0, true),
            ("Swiss German", SWISS_GERMAN, '+', 0x31, true),
            ("French", FRENCH, '1', 0x31, true),
            ("French", FRENCH, '/', 0xbf, true),
            ("French", FRENCH, '-', 0x36, false),
            ("French", FRENCH, '.', 0xbe, true),
        ] {
            let mut keyboard = keyboard(table);
            let (code, mods, _) = keyboard.resolve(u32::from(character)).unwrap();
            assert_eq!((code, !mods.is_empty()), (vk, shift), "{name}: {character}");
        }
    }

    /// A letter or a sign outside Latin-1 is the key that has it, one the layout has in one case
    /// too, and another alphabet's letter with the number of one is none.
    #[test]
    fn a_character_outside_latin_1_is_the_key_that_has_it() {
        let mut keyboard = keyboard(&[
            (0x31, '۱', '!'),
            (0x33, '3', '№'),
            (0x41, 'ф', 'Ф'),
            (0x42, 'ა', 'ა'),
            (0x43, 'ק', 'ק'),
        ]);
        for (character, keysym, vk, shift) in [
            ('۱', 0x0100_06f1, 0x31, false),
            ('№', 0x06b0, 0x33, true),
            ('ф', 0x06c6, 0x41, false),
            ('Ф', 0x06e6, 0x41, true),
            ('ა', 0x0100_10d0, 0x42, false),
            ('ק', 0x0cf7, 0x43, false),
        ] {
            let (code, mods, _) = keyboard.resolve(keysym).unwrap();
            assert_eq!((code, !mods.is_empty()), (vk, shift), "{character}");
        }
        assert!(!keyboard.layout_carries(0x05e7), "the Arabic heh");
    }

    /// A character a layout has with AltGr is its key with AltGr, and one it has without is that.
    #[test]
    fn a_character_behind_altgr_is_pressed_with_altgr() {
        let mut keyboard = german_keyboard();
        let shift = 0xa0;
        for (character, vk, mods) in [
            ('@', b'Q', &[ALTGR][..]),
            ('€', b'E', &[ALTGR]),
            ('\\', 0xdb, &[ALTGR]),
            ('ẞ', 0xdb, &[shift, ALTGR]),
            ('q', b'Q', &[]),
            ('?', 0xdb, &[shift]),
        ] {
            let keysym = character_to_layout_keysym(character);
            let (code, pressed, _) = keyboard.resolve(keysym).unwrap();
            assert_eq!((code, &pressed[..]), (vk, mods), "{character}");
        }
        let rows = keyboard.link().map.lock().unwrap();
        assert_eq!(rows.get(&0x08), Some(&vec![0xff08, 0xff08]), "Backspace");
    }

    /// A dead key by itself is no character, so what it would add is typed as text.
    #[test]
    fn a_character_of_a_dead_key_is_no_key_of_the_layout() {
        for (character, table) in [('^', GERMAN), ('´', GERMAN), ('¨', FRENCH), ('^', FRENCH)] {
            let rows = read_characters(false, |vk, shift, _| typed(table, vk, shift)).collect();
            assert_eq!(key_with(&rows, u32::from(character)), None, "{character}");
        }
    }
}
