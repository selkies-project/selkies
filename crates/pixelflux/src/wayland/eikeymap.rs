/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keymap a host's EIS keyboard types text with.
//!
//! A compositor driven over EIS types a key by the keymap it holds itself, so a character none
//! of its layouts has (é on a US layout, an emoji, an input method's commit) has no key to send.
//! Mutter (50 on) takes a keymap from the session that drives it (`SetKeymap`); this builds the
//! one it is handed: the compositor's own keymap, every layout and name kept, with such
//! characters bound to its spare keys. A spare key is one an X client can receive (at most
//! 255) that the compositor's keymap names but gives no symbol in any layout, so a key that
//! arrives after the binds are gone types nothing rather than F13 or a kana key; every layout
//! of xkeyboard-config 2.46 leaves at least 15 (measured, `us` 17). A bound key has one level,
//! which Caps Lock cannot change, and one layout, which every layout wraps to. Its symbol is
//! the code point's keysym written as a number, as xkbcommon writes it back.
//!
//! The binds stand until they are reset, and a text with more new characters than there are
//! spare keys takes the keys of the oldest binds, one keymap change at a time. The name of the
//! symbols section carries [`MARKER`], so a later session can tell binds left by one that died
//! from a keymap the user chose. xkbcommon writes a section name back with every character but
//! letters, digits, `_` and parentheses replaced (Mutter hands `pc+us+inet(evdev)` on as
//! `pc_us_inet(evdev)`), so the marker is made of those alone.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use smithay::input::keyboard::xkb;

use crate::wayland::keymap::compile_keymap;

/// What the symbols section of a keymap carrying binds of ours is named with.
pub(crate) const MARKER: &str = "_selkies_text";

/// The key type of a spare key: one level that consumes Caps Lock, so a locked Caps Lock
/// leaves the character as bound where `ONE_LEVEL`, which consumes nothing, lets xkb's
/// capitalization turn é into É.
const SPARE_TYPE: &str = "SELKIES_TEXT";

const SHIFT_L: u32 = 0xffe1;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;

/// The compositor's keymap, and characters its layouts lack bound to its spare keys.
#[derive(Clone)]
pub(crate) struct TextKeymap {
    base: String,
    /// Per layout, each keysym's key (xkb keycode) and level, the lowest level first.
    layouts: Vec<HashMap<u32, (u32, u32)>>,
    /// The keys that give Shift and AltGr (`ISO_Level3_Shift`), in the first layout that has
    /// them.
    shift: Option<u32>,
    altgr: Option<u32>,
    /// Spare keys by name and xkb keycode, the highest keycode first.
    spares: Vec<(String, u32)>,
    /// Bound keysym by spare keycode, and the reverse.
    bound: HashMap<u32, u32>,
    by_sym: HashMap<u32, u32>,
    /// Spare keycodes holding a bind, the least recently asked for first.
    lru: VecDeque<u32>,
}

impl TextKeymap {
    /// The keymap over the compositor's own `base`, with nothing bound; `None` where it does
    /// not compile.
    pub(crate) fn new(base: String) -> Option<Self> {
        let keymap = compile_keymap(&base)?;
        let layouts = keymap.num_layouts();
        let mut maps = vec![HashMap::new(); usize::try_from(layouts).ok()?];
        let mut spares = Vec::new();
        let (lo, hi) = (keymap.min_keycode().raw(), keymap.max_keycode().raw());
        for kc in lo..=hi {
            let code = xkb::Keycode::new(kc);
            if keymap.num_layouts_for_key(code) == 0
                && (9..=255).contains(&kc)
                && let Some(name) = keymap.key_get_name(code)
            {
                spares.push((name.to_string(), kc));
            }
        }
        for (map, layout) in maps.iter_mut().zip(0u32..) {
            for level in 0..4 {
                for kc in lo..=hi.min(255) {
                    let code = xkb::Keycode::new(kc);
                    let own = keymap.num_layouts_for_key(code);
                    if own == 0 {
                        continue;
                    }
                    let group = layout % own;
                    if keymap.num_levels_for_key(code, group) <= level {
                        continue;
                    }
                    for sym in keymap.key_get_syms_by_level(code, group, level) {
                        if sym.raw() != 0 {
                            map.entry(sym.raw()).or_insert((kc, level));
                        }
                    }
                }
            }
        }
        let first = |sym: u32| {
            maps.iter()
                .find_map(|m| m.get(&sym).filter(|(_, l)| *l == 0).map(|(kc, _)| *kc))
        };
        spares.sort_by_key(|(_, kc)| std::cmp::Reverse(*kc));
        Some(Self {
            shift: first(SHIFT_L),
            altgr: first(ISO_LEVEL3_SHIFT),
            base,
            layouts: maps,
            spares,
            bound: HashMap::new(),
            by_sym: HashMap::new(),
            lru: VecDeque::new(),
        })
    }

    /// The compositor's own keymap this one binds over.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// How many characters can be bound at once: the spare keys.
    pub(crate) fn capacity(&self) -> usize {
        self.spares.len()
    }

    /// The key (xkb keycode) and level of `sym` on `layout`, where Shift and AltGr reach it: a
    /// level's bit 0 is Shift, its bit 1 AltGr.
    pub(crate) fn place(&self, sym: u32, layout: u32) -> Option<(u32, u32)> {
        let layout = usize::try_from(layout).ok()?;
        self.layouts.get(layout)?.get(&sym).copied()
    }

    /// The key (xkb keycode) that types `sym` with `layout` active, and the modifier keys its
    /// level needs: a key of that layout at a level Shift and AltGr reach, else a spare key
    /// bound to it. Only keys an X client can receive count, at most 255: every evdev layout
    /// also has `€` and `$` past that, which would type nothing in an X11 program, so `€` on a
    /// layout that has it nowhere else is bound like any character the layout lacks.
    pub(crate) fn key(&self, sym: u32, layout: u32) -> Option<(u32, Vec<u32>)> {
        if let Some((kc, level)) = self.place(sym, layout) {
            let mods = match level {
                0 => Some(Vec::new()),
                1 => self.shift.map(|s| vec![s]),
                2 => self.altgr.map(|a| vec![a]),
                3 => self.shift.zip(self.altgr).map(|(s, a)| vec![s, a]),
                _ => None,
            };
            if let Some(mods) = mods {
                return Some((kc, mods));
            }
        }
        self.by_sym.get(&sym).map(|&kc| (kc, Vec::new()))
    }

    /// The spare key `sym` is bound to, if any.
    pub(crate) fn spare(&self, sym: u32) -> Option<u32> {
        self.by_sym.get(&sym).copied()
    }

    /// Bind each of `syms` not bound yet to a spare key, a free one first, else the one whose
    /// bind was asked for longest ago and not by this call; at most every spare key at once,
    /// the rest left unbound. The keycodes taken, whose meaning the next keymap changes.
    pub(crate) fn bind(&mut self, syms: &[u32]) -> Vec<u32> {
        let mut kept = HashSet::new();
        let mut taken = Vec::new();
        for &sym in syms {
            if kept.len() == self.spares.len() {
                break;
            }
            if let Some(&kc) = self.by_sym.get(&sym) {
                self.lru.retain(|&c| c != kc);
                self.lru.push_back(kc);
                kept.insert(kc);
                continue;
            }
            let free = self
                .spares
                .iter()
                .map(|(_, kc)| *kc)
                .find(|kc| !self.bound.contains_key(kc));
            let kc = match free {
                Some(kc) => kc,
                None => {
                    let Some(at) = self.lru.iter().position(|kc| !kept.contains(kc)) else {
                        break;
                    };
                    let kc = self.lru.remove(at).expect("position is in range");
                    if let Some(old) = self.bound.remove(&kc) {
                        self.by_sym.remove(&old);
                    }
                    kc
                }
            };
            self.bound.insert(kc, sym);
            self.by_sym.insert(sym, kc);
            self.lru.push_back(kc);
            kept.insert(kc);
            taken.push(kc);
        }
        taken
    }

    /// The keymap text to hand the compositor: its own, the symbols section named with
    /// [`MARKER`] and carrying the binds.
    pub(crate) fn text(&self) -> String {
        let Some(sym_at) = self.base.find("xkb_symbols") else {
            return self.base.clone();
        };
        let Some(close) = section_close(&self.base, sym_at) else {
            return self.base.clone();
        };
        let mut text = String::with_capacity(self.base.len() + self.bound.len() * 80);
        let head = &self.base[..close];
        match head[sym_at..].find('"').map(|q| sym_at + q + 1) {
            Some(open) => match head[open..].find('"').map(|q| open + q) {
                Some(end) => {
                    text.push_str(&head[..end]);
                    text.push_str(MARKER);
                    text.push_str(&head[end..]);
                }
                None => text.push_str(head),
            },
            None => text.push_str(head),
        }
        let typed = text.find("xkb_types").and_then(|at| {
            let open = at + text[at..].find('{')?;
            Some(open + text[open..].find('\n')? + 1)
        });
        let kind = if typed.is_some() {
            SPARE_TYPE
        } else {
            "ONE_LEVEL"
        };
        for (name, kc) in &self.spares {
            if let Some(sym) = self.bound.get(kc) {
                let _ = writeln!(
                    text,
                    "\tkey <{name}> {{ type= \"{kind}\", symbols[Group1]= [ {sym:#x} ] }};"
                );
            }
        }
        text.push_str(&self.base[close..]);
        if let Some(at) = typed {
            text.insert_str(
                at,
                &format!("\ttype \"{SPARE_TYPE}\" {{\n\t\tmodifiers= Lock;\n\t\tlevel_name[1]= \"Any\";\n\t}};\n"),
            );
        }
        text
    }
}

/// Byte offset of the `}` closing the block that opens at or after `from`.
fn section_close(text: &str, from: usize) -> Option<usize> {
    let open = from + text[from..].find('{')?;
    let mut depth = 0usize;
    for (i, ch) in text[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether keymap `text` types every one of `syms` on some key an X client receives, at most
/// 255, as the keymap a compositor hands back after taking binds does.
pub(crate) fn carries(text: &str, syms: &[u32]) -> bool {
    let Some(keymap) = compile_keymap(text) else {
        return false;
    };
    let mut have = HashSet::new();
    for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw().min(255) {
        let code = xkb::Keycode::new(kc);
        for layout in 0..keymap.num_layouts_for_key(code) {
            for level in 0..keymap.num_levels_for_key(code, layout) {
                have.extend(
                    keymap
                        .key_get_syms_by_level(code, layout, level)
                        .iter()
                        .map(|s| s.raw()),
                );
            }
        }
    }
    syms.iter().all(|s| have.contains(s))
}

/// Whether keymap `text` carries binds of ours: its symbols section is named with
/// [`MARKER`].
pub(crate) fn marked(text: &str) -> bool {
    text.find("xkb_symbols").is_some_and(|at| {
        text[at..]
            .lines()
            .next()
            .is_some_and(|line| line.contains(MARKER))
    })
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

    /// What a keymap carries counts the keys an X client receives, as a bind does: `€`, which
    /// us has past 255 alone, is not carried there.
    #[test]
    fn a_keymap_carries_only_what_keys_up_to_255_type() {
        assert!(!carries(&layouts("us"), &[0x20ac]));
        assert!(carries(&layouts("de"), &[0x20ac]));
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
    /// rather than F13 or a kana key. How many there are is up to the data files, a text with more
    /// new characters taking several keymaps: 17 on `us` in 2.46, 14 in 2.48.
    #[test]
    fn spare_keys_are_unbound_and_below_256() {
        let base = layouts("us");
        let mut keymap = TextKeymap::new(base.clone()).expect("us compiles");
        assert!(keymap.capacity() >= 8, "{} spare keys", keymap.capacity());
        let syms: Vec<u32> = (0..keymap.capacity() as u32)
            .map(|i| 0x0100_4e00 + i)
            .collect();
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

    /// A character is typed on a key an X client can receive, at most 255: every evdev layout
    /// also has `€` on `<I443>` and `$` on `<I442>`, past that, at the first level. So `€` is
    /// typed with AltGr on de and fr, `$` with Shift on us, and `€` on us, which has it nowhere
    /// else, counts as missing and is bound to a spare key.
    #[test]
    fn a_character_is_typed_on_a_key_an_x_client_receives() {
        const EURO: u32 = 0x20ac;
        const DOLLAR: u32 = 0x24;
        for names in ["de", "fr"] {
            let keymap = TextKeymap::new(layouts(names)).expect("layout compiles");
            let (code, mods) = keymap.key(EURO, 0).expect("€ on the layout");
            assert!(code <= 255, "€ on {code} on {names}");
            assert_eq!(mods.len(), 1, "AltGr for € on {names}");
        }
        let mut us = TextKeymap::new(layouts("us")).expect("us compiles");
        let (code, mods) = us.key(DOLLAR, 0).expect("$ on us");
        assert_eq!((code, mods.len()), (13, 1), "$ on Shift+AE04");
        assert_eq!(us.key(EURO, 0), None, "€ is past 255 alone on us");
        let codes = us.bind(&[EURO]);
        assert_eq!(us.key(EURO, 0).map(|k| k.0), codes.first().copied());
        assert!(codes.iter().all(|c| (9..=255).contains(c)));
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
            assert_eq!(
                compiled.layout_get_name(layout),
                before.layout_get_name(layout)
            );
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
            assert!(
                old[3..].contains(code),
                "{code} is not among the oldest binds"
            );
        }
        let over: Vec<u32> = (0..n as u32 + 5).map(|i| 0x0100_6e00 + i).collect();
        assert_eq!(keymap.bind(&over).len(), n);
        assert!(keymap.key(over[0], 0).is_some());
        assert!(keymap.key(over[n], 0).is_none());
    }
}
