/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keymap a host's EIS keyboard types text with.

use std::collections::HashMap;

/// What the symbols section of a keymap carrying binds of ours is named with.
pub(crate) const MARKER: &str = "+selkies-text";

/// The compositor's keymap, and characters its layouts lack bound to its spare keys.
pub(crate) struct TextKeymap {
    _layouts: Vec<HashMap<u32, (u32, u32)>>,
}

impl TextKeymap {
    /// The keymap over `base`, or `None` where it does not compile.
    pub(crate) fn new(base: String) -> Option<Self> {
        let _ = base;
        None
    }

    /// How many characters can be bound at once.
    pub(crate) fn capacity(&self) -> usize {
        0
    }

    /// The key that types `sym` on `layout`, and the modifier keys its level needs.
    pub(crate) fn key(&self, sym: u32, layout: u32) -> Option<(u32, Vec<u32>)> {
        let _ = (sym, layout);
        None
    }

    /// Bind `syms` to spare keys; the keys taken.
    pub(crate) fn bind(&mut self, syms: &[u32]) -> Vec<u32> {
        let _ = syms;
        Vec::new()
    }

    /// The keymap text with the binds.
    pub(crate) fn text(&self) -> String {
        String::new()
    }
}

/// Whether keymap `text` types every one of `syms` on a key of its own.
pub(crate) fn carries(text: &str, syms: &[u32]) -> bool {
    let _ = (text, syms);
    false
}

/// Whether keymap `text` carries binds of ours.
pub(crate) fn marked(text: &str) -> bool {
    let _ = text;
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::keymap::{compile_keymap, compile_rmlvo};
    use smithay::input::keyboard::xkb;

    const E_ACUTE: u32 = 0xe9;
    const SHRUG: u32 = 0x0101_f937;

    fn layouts(names: &str) -> String {
        compile_rmlvo("", "pc105", names, "", "").expect("the xkb data files are in the sandbox")
    }

    /// What `code` types with `layout` active and no modifier, through a state as a client
    /// keeps one: a key with fewer layouts than the active one wraps to its first.
    fn typed(text: &str, code: u32, layout: u32) -> u32 {
        let keymap = compile_keymap(text).expect("keymap compiles");
        let mut state = xkb::State::new(&keymap);
        state.update_mask(0, 0, 0, 0, 0, layout);
        state.key_get_one_sym(xkb::Keycode::new(code)).raw()
    }

    /// Every spare key is one an X client can receive and the compositor's keymap gives no
    /// symbol in any layout: a key pressed against a keymap that lost the bind types nothing,
    /// rather than F13 or a kana key. Every layout of xkeyboard-config leaves at least 15.
    #[test]
    fn spare_keys_are_unbound_and_below_256() {
        let base = layouts("us");
        let mut keymap = TextKeymap::new(base.clone()).expect("us compiles");
        assert!(keymap.capacity() >= 15, "{} spare keys", keymap.capacity());
        let syms: Vec<u32> = (0..keymap.capacity() as u32).map(|i| 0x0100_4e00 + i).collect();
        let codes = keymap.bind(&syms);
        assert_eq!(codes.len(), syms.len());
        let compiled = compile_keymap(&base).expect("us compiles");
        for code in codes {
            assert!((9..=255).contains(&code), "{code} is past what X carries");
            assert_eq!(compiled.num_layouts_for_key(xkb::Keycode::new(code)), 0);
        }
    }

    /// A character the active layout has is typed on its key, with the modifiers its level
    /// needs, and the layout is the one the user is on: `z` sits on another key in German.
    #[test]
    fn a_character_the_layout_has_is_typed_on_its_own_key() {
        let keymap = TextKeymap::new(layouts("de,us")).expect("de,us compiles");
        let (a, mods) = keymap.key(0x61, 1).expect("a on us");
        assert!(mods.is_empty());
        let (upper, mods) = keymap.key(0x41, 1).expect("A on us");
        assert_eq!(upper, a);
        assert_eq!(mods.len(), 1, "Shift");
        assert_eq!(keymap.key(0x7a, 0).map(|k| k.0), Some(29), "z on de's AD06");
        assert_eq!(keymap.key(0x7a, 1).map(|k| k.0), Some(52), "z on us's AB01");
        assert_eq!(keymap.key(E_ACUTE, 1), None, "é has no key on us");
    }

    /// A bound character sits on a spare key of one level, which Caps Lock cannot change, in
    /// the first layout only, which every layout of the keymap wraps to; the layouts keep
    /// their names, which is what GNOME's indicator labels them by.
    #[test]
    fn a_bound_character_is_typed_on_its_spare_key_in_every_layout() {
        let base = layouts("de,us");
        let mut keymap = TextKeymap::new(base.clone()).expect("de,us compiles");
        let codes = keymap.bind(&[E_ACUTE, SHRUG]);
        assert_eq!(codes.len(), 2);
        let text = keymap.text();
        for layout in [0, 1] {
            assert_eq!(typed(&text, codes[0], layout), E_ACUTE);
            assert_eq!(typed(&text, codes[1], layout), SHRUG);
            assert_eq!(keymap.key(SHRUG, layout).map(|k| k.0), Some(codes[1]));
        }
        let compiled = compile_keymap(&text).expect("bound keymap compiles");
        let code = xkb::Keycode::new(codes[0]);
        assert_eq!(compiled.num_levels_for_key(code, 0), 1);
        let before = compile_keymap(&base).expect("base compiles");
        for layout in 0..before.num_layouts() {
            assert_eq!(compiled.layout_get_name(layout), before.layout_get_name(layout));
        }
    }

    /// A keymap with binds says so through the name of its symbols, which survives the
    /// compositor compiling it and writing it back, as Mutter hands it to the EIS keyboard; a
    /// keymap the user chose does not.
    #[test]
    fn binds_are_marked_through_a_round_trip_and_found() {
        let base = layouts("us");
        let mut keymap = TextKeymap::new(base.clone()).expect("us compiles");
        assert!(!marked(&base));
        keymap.bind(&[E_ACUTE]);
        let written = compile_keymap(&keymap.text())
            .expect("bound keymap compiles")
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        assert!(marked(&written));
        assert!(carries(&written, &[E_ACUTE]));
        assert!(!carries(&written, &[E_ACUTE, SHRUG]));
        assert!(!carries(&base, &[E_ACUTE]));
    }

    /// More characters than there are spare keys take the keys of the oldest binds, at most
    /// every spare key in one bind, and a character bound before is not bound again.
    #[test]
    fn a_long_text_takes_the_keys_of_the_oldest_binds() {
        let mut keymap = TextKeymap::new(layouts("us")).expect("us compiles");
        let n = keymap.capacity();
        let first: Vec<u32> = (0..n as u32).map(|i| 0x0100_4e00 + i).collect();
        let old = keymap.bind(&first);
        assert_eq!(keymap.bind(&first[..3]), Vec::<u32>::new(), "already bound");
        let more: Vec<u32> = (0..3).map(|i| 0x0100_5e00 + i).collect();
        let taken = keymap.bind(&more);
        assert_eq!(taken.len(), 3);
        for code in &taken {
            assert!(old[3..].contains(code), "{code} is not among the oldest binds");
        }
        let over: Vec<u32> = (0..n as u32 + 5).map(|i| 0x0100_6e00 + i).collect();
        assert_eq!(keymap.bind(&over).len(), n);
        assert_eq!(keymap.key(over[0], 0).map(|k| k.0).is_some(), true);
        assert!(keymap.key(over[n], 0).is_none());
    }
}
