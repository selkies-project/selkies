/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keys that carry characters on the keyboard of the machine a session shows, by the XKB name
//! of its layout (`vnc_keyboard_layout`).

/// A key that carries characters.
pub struct Key {
    /// Its keysyms alone, with Shift, with AltGr, and with both.
    pub levels: [u32; 4],
    /// Its number on a PC keyboard, the XT one with 0x80 set for an extended key. None on the US
    /// keyboard, whose characters go out by their keysyms alone.
    pub number: Option<u32>,
}

/// The characters of the US layout by key: each without Shift, then with it.
const PLAIN: &[u8] = b" `1234567890-=qwertyuiop[]\\asdfghjkl;'zxcvbnm,./";
const SHIFTED: &[u8] = b" ~!@#$%^&*()_+QWERTYUIOP{}|ASDFGHJKL:\"ZXCVBNM<>?";

/// The keys of the layout `name`, as `de` or `ch(fr)`, and those of the US one where this host
/// cannot tell.
pub fn keys(name: &str) -> Vec<Key> {
    if ["", "us"].contains(&name) {
        return us();
    }
    named(name).unwrap_or_else(|| {
        log::warn!(
            target: "input",
            "No keyboard layout {:?} for vnc_keyboard_layout; typing on the US one",
            name.chars().take(48).collect::<String>()
        );
        us()
    })
}

fn us() -> Vec<Key> {
    let keys = PLAIN.iter().zip(SHIFTED);
    keys.map(|(plain, shifted)| {
        let [plain, shifted] = [*plain, *shifted].map(u32::from);
        Key {
            levels: [plain, shifted, plain, shifted],
            number: None,
        }
    })
    .collect()
}

/// The first layout of `name` on a PC keyboard of 105 keys, as libxkbcommon reads it.
#[cfg(target_os = "linux")]
fn named(name: &str) -> Option<Vec<Key>> {
    use pixelflux::wayland::keymap::{compile_keymap, compile_rmlvo};
    use xkbcommon::xkb::Keycode;

    use crate::input::keysyms::{
        character_to_layout_keysym, is_unicode_plane, keysym_to_character,
    };

    /// The numbers evdev gives the keys of a PC keyboard are its XT ones up to here.
    const SAME: u32 = 88;
    /// Two keys beyond, of a Japanese and of a Brazilian keyboard: evdev's number and the XT one.
    const OTHERS: [(u32, u32); 2] = [(89, 0x73), (124, 0x7d)];

    let (layout, variant) = crate::input::handler::parse_layout_hint(name)?;
    let text = compile_rmlvo("evdev", "pc105", &layout, &variant, "")?;
    let keymap = compile_keymap(&text)?;
    let types = |keysym: u32| match keysym {
        0xfe50..=0xfe93 => true, // a dead key
        0xfd00..=0xffff => false,
        _ => keysym_to_character(keysym).is_some(),
    };
    let numbers = (1..=SAME).map(|n| (n, n)).chain(OTHERS);
    let keys = numbers.filter_map(|(evdev, number)| {
        let code = Keycode::new(evdev + 8);
        let count = keymap.num_levels_for_key(code, 0);
        // A character that the layout gives by its code point goes by its name, as a page has it.
        let at = |level| match keymap.key_get_syms_by_level(code, 0, level) {
            [keysym] if is_unicode_plane(keysym.raw()) => {
                keysym_to_character(keysym.raw()).map_or(keysym.raw(), character_to_layout_keysym)
            }
            [keysym] => keysym.raw(),
            _ => 0,
        };
        // A key without the levels of AltGr ignores it, and one without a second level Shift. One
        // with three has the last for AltGr, with Shift or without.
        let levels = [0, 1, 2, 3].map(|level: u32| match count {
            0 | 1 => at(0),
            2 => at(level & 1),
            3 => at(level.min(2)),
            _ => at(level),
        });
        types(levels[0]).then_some(Key {
            levels,
            number: Some(number),
        })
    });
    let keys: Vec<Key> = keys.collect();
    (!keys.is_empty()).then_some(keys)
}

/// The XKB layouts are a Linux host's.
#[cfg(not(target_os = "linux"))]
fn named(_name: &str) -> Option<Vec<Key>> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_layout_has_its_characters_on_the_keys_of_a_pc_keyboard() {
        let place = |keys: &[Key], keysym: u32| {
            let at = |key: &Key| Some((key.number, key.levels.iter().position(|k| *k == keysym)?));
            keys.iter().filter_map(at).min_by_key(|(_, level)| *level)
        };
        let german = keys("de");
        for (keysym, number, level) in [
            ('z' as u32, 0x15, 0),
            ('Y' as u32, 0x2c, 1),
            ('/' as u32, 0x08, 1),
            ('@' as u32, 0x10, 2),
            (0xdf, 0x0c, 0),   // ß
            (0x07d9, 0x10, 3), // Ω
            (0xfe52, 0x29, 0), // the dead circumflex
            (0x0aae, 0x34, 2), // …, U2026 in the layout
            ('<' as u32, 0x56, 0),
            (' ' as u32, 0x39, 0),
        ] {
            assert_eq!(
                place(&german, keysym),
                Some((Some(number), level)),
                "{keysym:#x}"
            );
        }
        assert_eq!(place(&german, 0xff0d), None, "Return carries no character");
        assert_eq!(place(&keys("ch(fr)"), 0xe8), Some((Some(0x1a), 0)), "è");
        assert_eq!(place(&keys("ru"), 0x06c6), Some((Some(0x1e), 0)), "ф");
        let three = place(&keys("th(tis)"), 0x0100_0e5a);
        assert_eq!(three, Some((Some(0x18), 2)), "๚, on a key of three levels");
        for us in ["us", "", "no such layout", "de;x"] {
            assert_eq!(place(&keys(us), 'z' as u32), Some((None, 0)), "{us:?}");
            assert_eq!(keys(us).len(), 48);
        }
    }
}
