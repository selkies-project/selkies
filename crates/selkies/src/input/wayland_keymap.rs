/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keysym policy owner for the Wayland compositor seat.
//!
//! Resolves keysyms to keycodes against the compositor's own keymap (synthesizing Shift and
//! AltGr for leveled glyphs) and binds unmapped keysyms, Unicode codepoints and IME output, to
//! spare overlay keycodes by swapping in a rebuilt keymap. Everything is delivered through
//! `inject_key`/`inject_keys` and `set_keymap_overlay` on the one compositor channel, so key
//! ordering holds. A failure is returned so the caller can fall back to the next injection rung.
//!
//! Overlay keycodes are chosen from the live keymap, not a fixed range: an X11 keycode is a
//! byte, so a bind above 255 reaches Wayland apps only and XWayland clients never see it. The
//! sub-256 range is nearly full on a pc105 keymap, so only unbound keycodes and keycodes
//! carrying only XF86 vendor keysyms (media and browser keys a streamed session does not need)
//! are taken; everything else down there is load bearing (modifiers, F-keys, punctuation,
//! Print) and never touched. Of those, the text spares (`TEXT_SPARES`) come first and are
//! recycled before any other is taken, and `type_text` types a longer run in chunks that fit
//! them. An overflow band past the ceiling keeps a layout with no room working for Wayland
//! clients instead of failing outright.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use xkbcommon::xkb;

use super::keysyms::{
    KEYSYM_ISO_LEVEL3_SHIFT, KEYSYM_SHIFT_L, KEYSYM_SHIFT_R, character_to_layout_keysym,
    cyrillic_to_qwerty, dead_key_keysyms, hangul_to_qwerty, keysym_to_character,
    overlay_bind_keysym, spacing_accent_keysyms, universal_text_keysym,
};
use super::seat::WaylandSeat;
use pixelflux::wayland::keymap::SeatKeymap;

/// Spare keycodes every client types a character on: F13 to F24, then the JIS IntlRo and
/// IntlYen keys. A Wayland client may read a key's code as the physical key it names before the
/// keysym the keymap gives, and Chromium drops a code naming no key it knows and runs its
/// browser, media, and launcher keys as commands, so a character on another spare reaches every
/// client but Chromium.
pub const TEXT_SPARES: [u32; 14] = [
    191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 97, 132,
];

/// The key `<LVL3>`, AltGr in every keymap and on no keyboard.
const LEVEL3_KEYCODE: u32 = 92;
/// The right Alt key, AltGr on the layouts that have one.
const RIGHT_ALT_KEYCODE: u32 = 108;
/// Keycodes below this reach XWayland clients.
const SUB256_CEILING: u32 = 256;
/// Where the overflow band starts.
const OVERFLOW_BASE_KEYCODE: u32 = 257;
/// How many overflow keycodes serve Wayland clients when the sub-256 pool is spent.
const OVERFLOW_SLOTS: u32 = 64;
/// XF86 vendor keysym block, matched numerically: a name lookup per keysym doubled the cost of
/// building the map.
const VENDOR_FIRST: u32 = 0x1008_0000;
const VENDOR_LAST: u32 = 0x1008_FFFF;

/// A keysym's place in the base keymap: keycode and level.
type Placement = (u32, u32);

/// The seat's keysym policy; see the module docstring.
pub struct WaylandKeymapOwner {
    seat: Arc<dyn WaylandSeat>,
    /// Keysym to `(keycode, level)` in the base keymap.
    map: HashMap<u32, Placement>,
    /// Keysym to overlay keycode.
    overlay: HashMap<u32, u32>,
    /// Overlay keysyms in bind order, for round-robin recycling.
    overlay_order: Vec<u32>,
    /// Overlay keycode pool in preference order, the text spares first.
    overlay_codes: Vec<u32>,
    /// How many of `overlay_codes` are text spares.
    text_codes: usize,
    /// The places of a US keyboard's keysyms, where the seat types with physical keys alone
    /// ([`Self::physical`]).
    us: Option<HashMap<u32, Placement>>,
    /// Held keysym to `(keycode, synthesized modifier keycodes)`.
    pressed: HashMap<u32, (u32, Vec<u32>)>,
    /// Synthesized modifier keycode to holder count.
    mod_refs: HashMap<u32, u32>,
    /// Every keycode currently injected down; the one live view that synth-skip and
    /// conflict-lift decisions read (no compositor query).
    down: HashSet<u32>,
    shift_kc: u32,
    shift_r_kc: u32,
    altgr_kc: u32,
    /// Whether the keymap is a host's that keys pass through to ([`SeatKeymap::host`]): nothing
    /// is bound there, so a keysym it lacks is not pressed.
    host: bool,
    /// On a host, the keysyms its active layout lacks that another of its layouts has, to
    /// their keys there: where a chord goes, as a shortcut names a key of any layout. A Latin
    /// letter none of them has is on its US key ([`Self::us_letters`]).
    elsewhere: HashMap<u32, Placement>,
}

impl WaylandKeymapOwner {
    /// Compile `base_keymap_text` and index every keysym plus the overlay pool.
    ///
    /// One walk over the keymap fills the keysym-to-placement map, collects overlay
    /// candidates, and resolves the synth-modifier keycodes.
    pub fn new(seat: Arc<dyn WaylandSeat>, base_keymap_text: &str) -> Result<Self, String> {
        Self::with_overlay(seat, base_keymap_text, &[])
    }

    /// `new` over the seat's keymap with `carried`, the `(keysym, keycode)` overlay binds of a
    /// previous owner (`overlay_binds`), spliced on it. The compositor keeps them across a
    /// base-layout change, and every overlay send replaces its whole set, so they stay this
    /// owner's binds, each on its keycode in the pool's class it came from (text spare, other
    /// spare, overflow), rather than base keys: indexed as base, the first bind of its own would
    /// drop them from the keymap while they were still typed on.
    pub fn with_overlay(
        seat: Arc<dyn WaylandSeat>,
        base_keymap_text: &str,
        carried: &[(u32, u32)],
    ) -> Result<Self, String> {
        Self::build(seat, base_keymap_text, 0, false, carried)
    }

    /// The owner over the keymap the seat places keys in ([`WaylandSeat::get_seat_keymap`]): the
    /// seat's own, binds carried as [`Self::with_overlay`] carries them, or a host's, indexed on
    /// its active layout with nothing bound. On a host only keys an X client can receive count
    /// (at most 255), as they do for its text ([`WaylandSeat::type_text_host`]), so a keysym that
    /// is only past them goes as text rather than to a key X11 programs never see.
    pub fn for_seat(
        seat: Arc<dyn WaylandSeat>,
        keymap: &SeatKeymap,
        carried: &[(u32, u32)],
    ) -> Result<Self, String> {
        if keymap.host {
            Self::build(seat, &keymap.text, keymap.layout, true, &[])
        } else {
            Self::build(seat, &keymap.text, 0, false, carried)
        }
    }

    fn build(
        seat: Arc<dyn WaylandSeat>,
        base_keymap_text: &str,
        layout: u32,
        host: bool,
        carried: &[(u32, u32)],
    ) -> Result<Self, String> {
        if base_keymap_text.is_empty() {
            return Err("empty compositor keymap".into());
        }
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let km = xkb::Keymap::new_from_string(
            &ctx,
            base_keymap_text.to_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| "keymap compile failed".to_string())?;
        let lo = km.min_keycode().raw();
        let hi = km.max_keycode().raw();
        let carried_codes: Vec<u32> = carried.iter().map(|(_, kc)| *kc).collect();
        let mut map: HashMap<u32, Placement> = HashMap::new();
        let mut elsewhere: HashMap<u32, Placement> = HashMap::new();
        let mut unbound = Vec::new();
        let mut shadowable = Vec::new();
        for kc in lo..=hi {
            // A carried bind's key gives its keysym, not the base's: it was a spare of the
            // previous owner's pool, and stays one in its class.
            if carried_codes.contains(&kc) {
                if kc < SUB256_CEILING && kc >= lo.max(9) {
                    unbound.push(kc);
                }
                continue;
            }
            let key = xkb::Keycode::new(kc);
            if host && kc >= SUB256_CEILING {
                continue;
            }
            let group = layout.checked_rem(km.num_layouts_for_key(key)).unwrap_or(0);
            if host {
                for other in (0..km.num_layouts_for_key(key)).filter(|g| *g != group) {
                    for level in 0..km.num_levels_for_key(key, other).min(2) {
                        for sym in km.key_get_syms_by_level(key, other, level) {
                            elsewhere.entry(sym.raw()).or_insert((kc, level));
                        }
                    }
                }
            }
            let levels = km.num_levels_for_key(key, group).min(4);
            let (mut seen, mut spare) = (0u32, 0u32);
            for level in 0..levels {
                for sym in km.key_get_syms_by_level(key, group, level) {
                    let sym = sym.raw();
                    if sym == 0 {
                        continue;
                    }
                    seen += 1;
                    if (VENDOR_FIRST..=VENDOR_LAST).contains(&sym) {
                        spare += 1;
                    }
                    let place = map.entry(sym).or_insert((kc, level));
                    // The key that has it without AltGr: the dead circumflex of a German
                    // keyboard is a key of its own, which a guest knows, and on AltGr+ä. The
                    // euro's and the dollar's own keys are past the ceiling and on no keyboard.
                    let without_altgr = place.1 >= 2 && level < 2 && kc < SUB256_CEILING;
                    // A guest knows the right Alt key. Where Shift makes that one another key,
                    // it is no AltGr for a level that has both.
                    let right_alt = sym == KEYSYM_ISO_LEVEL3_SHIFT
                        && (place.0, kc, levels) == (LEVEL3_KEYCODE, RIGHT_ALT_KEYCODE, 1);
                    if without_altgr || right_alt {
                        *place = (kc, level);
                    }
                }
            }
            if kc < SUB256_CEILING && kc >= lo.max(9) {
                if seen == 0 {
                    unbound.push(kc);
                } else if seen == spare {
                    shadowable.push(kc);
                }
            }
        }
        let spares: Vec<u32> = if host {
            Vec::new()
        } else {
            unbound.into_iter().chain(shadowable).collect()
        };
        let text: Vec<u32> = TEXT_SPARES
            .iter()
            .copied()
            .filter(|kc| spares.contains(kc))
            .collect();
        let text_codes = text.len();
        let mut overlay_codes = text.clone();
        overlay_codes.extend(spares.iter().copied().filter(|kc| !text.contains(kc)));
        if !host {
            overlay_codes.extend(OVERFLOW_BASE_KEYCODE..OVERFLOW_BASE_KEYCODE + OVERFLOW_SLOTS);
        }
        if host {
            for (sym, place) in Self::us_letters(&seat) {
                elsewhere.entry(sym).or_insert(place);
            }
        }
        elsewhere.retain(|sym, _| *sym != 0 && !map.contains_key(sym));
        // Fallbacks are the conventional evdev+8 keycodes.
        let kc_of = |ks: u32, dflt: u32| map.get(&ks).map(|p| p.0).unwrap_or(dflt);
        Ok(Self {
            shift_kc: kc_of(KEYSYM_SHIFT_L, 50),
            shift_r_kc: kc_of(KEYSYM_SHIFT_R, 62),
            altgr_kc: kc_of(KEYSYM_ISO_LEVEL3_SHIFT, RIGHT_ALT_KEYCODE),
            seat,
            map,
            overlay: carried.iter().copied().collect(),
            overlay_order: carried.iter().map(|(sym, _)| *sym).collect(),
            overlay_codes,
            text_codes,
            us: None,
            pressed: HashMap::new(),
            mod_refs: HashMap::new(),
            down: HashSet::new(),
            host,
            elsewhere,
        })
    }

    /// The Latin letters to the keys a US keyboard has them on: where a chord on a letter goes
    /// on a host none of whose layouts has it, as a Russian keyboard's user presses Ctrl+C on
    /// the key that is C on a US one.
    fn us_letters(seat: &Arc<dyn WaylandSeat>) -> Vec<(u32, Placement)> {
        pixelflux::wayland::keymap::compile_rmlvo("", "", "us", "", "")
            .and_then(|text| Self::new(seat.clone(), &text).ok())
            .map(|us| {
                us.map
                    .into_iter()
                    .filter(|(sym, _)| {
                        char::from_u32(*sym).is_some_and(|c| c.is_ascii_alphabetic())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Types with the keys of the base layout alone and binds none, for a program that passes
    /// on the keys it gets rather than their characters, such as a virtual machine's display:
    /// the guest reads them with a layout of its own, where a spare key says nothing or
    /// something else.
    pub fn physical(mut self) -> Self {
        let us = pixelflux::wayland::keymap::compile_rmlvo("", "", "us", "", "")
            .and_then(|text| Self::new(self.seat.clone(), &text).ok())
            .map(|owner| owner.map);
        self.us = Some(us.unwrap_or_default());
        self.overlay_codes.clear();
        self.text_codes = 0;
        self
    }

    /// The keys that type `keysym` under [`Self::physical`]: its own; the dead key and letter
    /// that spell it (ê); those a Hangul syllable is made of on a Korean keyboard, for the
    /// guest's own input method to compose; the one a Cyrillic letter shares with a Latin one
    /// the layout has; or the one it has on a US keyboard, since the guest may have switched
    /// between that and this layout. Empty where there is none.
    fn physical_places(&self, keysym: u32) -> Vec<Placement> {
        let own = |k: u32| self.map.get(&k).copied();
        let ch = keysym_to_character(keysym);
        // A layout names a letter by its own keysym, where the client may give the code point.
        let keysym = ch.map_or(keysym, character_to_layout_keysym);
        if let Some(place) = own(keysym) {
            return vec![place];
        }
        if let Some(pair) = ch.and_then(|ch| dead_key_keysyms(ch, |k| self.map.contains_key(&k))) {
            return pair.into_iter().filter_map(own).collect();
        }
        let us = |keysym: u32| self.us.as_ref()?.get(&keysym).copied();
        if let Some(keys) = ch.and_then(hangul_to_qwerty) {
            let place = |key: char| own(key as u32).or_else(|| us(key as u32));
            return keys.chars().filter_map(place).collect();
        }
        cyrillic_to_qwerty(keysym)
            .and_then(own)
            .or_else(|| us(keysym))
            .into_iter()
            .collect()
    }

    /// Whether the base keymap carries this keysym on some key and level, so it can be
    /// injected without an overlay bind; on a host, also where a dead key and a key after it
    /// spell it.
    pub fn resolves(&self, keysym: u32) -> bool {
        self.map.contains_key(&keysym) || (self.host && !self.spelled(keysym).is_empty())
    }

    /// Whether a chord on this keysym has a key: on a host, also one of another of its layouts,
    /// or a Latin letter's US key (`elsewhere`), never a dead key, whose chord would be a
    /// different shortcut.
    pub fn resolves_chord(&self, keysym: u32) -> bool {
        self.map.contains_key(&keysym) || self.elsewhere.contains_key(&keysym)
    }

    /// Whether [`Self::press`] settles this keysym on a host: those [`Self::resolves`] finds, and
    /// with physical keys every one, since what has no key is left out there rather than sent
    /// another way.
    pub fn presses(&self, keysym: u32) -> bool {
        self.us.is_some() || self.resolves(keysym)
    }

    /// Whether the keys of a host settle all of `text`, each character as [`Self::presses`].
    pub fn spells(&self, text: &str) -> bool {
        self.host && text.chars().all(|ch| self.presses(self.text_keysym(ch)))
    }

    /// The keysym to type `ch` by: its layout's own where the layout has it, else the universal
    /// one an overlay bind carries, 0 for a character no key types.
    fn text_keysym(&self, ch: char) -> u32 {
        let own = character_to_layout_keysym(ch);
        if self.map.contains_key(&own) {
            own
        } else {
            universal_text_keysym(ch).unwrap_or(0)
        }
    }

    /// Whether the keymap is a host's that keys pass through to, where nothing is bound.
    pub fn on_host(&self) -> bool {
        self.host
    }

    /// The dead key and the key after it that spell `keysym` on this layout, as its user types
    /// a `^` or a `ê` the layout has no key for, and a `´` with its dead key twice; empty where
    /// it has neither.
    fn spelled(&self, keysym: u32) -> Vec<Placement> {
        let has = |k: u32| self.map.contains_key(&k);
        keysym_to_character(keysym)
            .and_then(|ch| dead_key_keysyms(ch, has).or_else(|| spacing_accent_keysyms(ch, has)))
            .map(|pair| {
                pair.iter()
                    .filter_map(|k| self.map.get(k).copied())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The base keycode of a keysym the layout carries.
    pub fn base_keycode(&self, keysym: u32) -> Option<u32> {
        self.map.get(&keysym).map(|p| p.0)
    }

    /// How many keysyms the base keymap carries.
    pub fn map_len(&self) -> usize {
        self.map.len()
    }

    /// How many keys are held through this owner.
    pub fn held_count(&self) -> usize {
        self.pressed.len()
    }

    /// The keycode a held keysym went down at, and whether that keycode is down.
    pub fn held_keycode(&self, keysym: u32) -> Option<u32> {
        self.pressed.get(&keysym).map(|(kc, _)| *kc)
    }

    /// Whether `keycode` is injected down.
    pub fn is_down(&self, keycode: u32) -> bool {
        self.down.contains(&keycode)
    }

    /// The overlay keycode a keysym is bound to.
    pub fn overlay_keycode(&self, keysym: u32) -> Option<u32> {
        self.overlay.get(&keysym).copied()
    }

    /// How many overlay binds exist.
    pub fn overlay_len(&self) -> usize {
        self.overlay.len()
    }

    /// Every overlay bind as `(keysym, keycode)`, oldest first: what the compositor splices on
    /// the base for this owner.
    pub fn overlay_binds(&self) -> Vec<(u32, u32)> {
        self.overlay_order
            .iter()
            .map(|sym| (*sym, self.overlay[sym]))
            .collect()
    }

    /// Shift/AltGr keycodes currently down that the target level rejects.
    ///
    /// Held (client-pressed or synthesized), they would shift the injected key onto a different
    /// glyph. A required Shift is satisfied by either side, so neither Shift keycode is lifted
    /// then.
    fn held_conflicts(&self, required: &[u32]) -> Vec<u32> {
        let shift_wanted = required.contains(&self.shift_kc);
        [self.shift_kc, self.shift_r_kc, self.altgr_kc]
            .into_iter()
            .filter(|kc| *kc != 0 && self.down.contains(kc) && !required.contains(kc))
            .filter(|kc| !(shift_wanted && (*kc == self.shift_kc || *kc == self.shift_r_kc)))
            .collect()
    }

    fn inject(&mut self, kc: u32, state: u32) -> Result<(), String> {
        if state != 0 {
            self.down.insert(kc);
        } else {
            self.down.remove(&kc);
        }
        self.seat.inject_key(kc, state).map_err(|e| e.to_string())
    }

    /// The Shift/AltGr keycodes whose held state selects this keymap level.
    fn mods_for_level(&self, level: u32) -> Vec<u32> {
        let mut mods = Vec::new();
        if level & 1 != 0 {
            mods.push(self.shift_kc);
        }
        if level & 2 != 0 {
            mods.push(self.altgr_kc);
        }
        mods
    }

    /// Assign overlay keycodes to a batch of keysyms in one keymap swap.
    ///
    /// A swap costs milliseconds on the compositor thread (which also drives input and
    /// rendering), so binding a burst one at a time would stall it proportionally. Once the
    /// text spares are bound, the oldest bind on one not held down is recycled before any
    /// other keycode is taken, and a full pool recycles the oldest slot not held down:
    /// rebinding a pressed keycode would make its release report a different symbol than its
    /// press did. The swap rides the same command channel as the key events and never awaits a
    /// reply, so it drains before the keys that need it while this thread is never blocked on
    /// the compositor.
    ///
    /// Returns keysym to keycode for every requested keysym; a keysym that could not be bound
    /// (every slot held down) maps to 0.
    pub fn overlay_bind_many(&mut self, keysyms: &[u32]) -> Result<HashMap<u32, u32>, String> {
        let mut unique: Vec<u32> = Vec::new();
        for ks in keysyms {
            if !unique.contains(ks) {
                unique.push(*ks);
            }
        }
        // The batch's own binds are as untouchable as a held key: one swap binds them all, so a
        // recycled one would type the other keysym.
        let mut held: HashSet<u32> = self.pressed.values().map(|(kc, _)| *kc).collect();
        held.extend(unique.iter().filter_map(|k| self.overlay.get(k).copied()));
        let mut out = HashMap::new();
        let mut fresh = false;
        for keysym in unique {
            let kc = match self.overlay.get(&keysym) {
                Some(kc) => *kc,
                None => {
                    // A free text spare, else the oldest text bind not held, else a free
                    // keycode past the text spares, else the oldest bind not held. Binds carried
                    // across a base-layout change sit anywhere in the pool, so a free keycode is
                    // looked up rather than taken by position.
                    let bound: HashSet<u32> = self.overlay.values().copied().collect();
                    let (text, rest) = self.overlay_codes.split_at(self.text_codes);
                    let free = |codes: &[u32]| codes.iter().copied().find(|kc| !bound.contains(kc));
                    let oldest = |text_only: bool| {
                        self.overlay_order.iter().copied().find(|s| {
                            let kc = self.overlay[s];
                            (!text_only || text.contains(&kc)) && !held.contains(&kc)
                        })
                    };
                    let (victim, slot) = match free(text) {
                        Some(kc) => (None, Some(kc)),
                        None => match oldest(true) {
                            Some(v) => (Some(v), None),
                            None => match free(rest) {
                                Some(kc) => (None, Some(kc)),
                                None => (oldest(false), None),
                            },
                        },
                    };
                    let kc = match (victim, slot) {
                        (_, Some(kc)) => kc,
                        (Some(v), None) => {
                            self.overlay_order.retain(|s| *s != v);
                            self.overlay.remove(&v).unwrap_or(0)
                        }
                        (None, None) => {
                            out.insert(keysym, 0);
                            continue;
                        }
                    };
                    self.overlay.insert(keysym, kc);
                    self.overlay_order.push(keysym);
                    held.insert(kc);
                    fresh = true;
                    kc
                }
            };
            out.insert(keysym, kc);
        }
        if fresh {
            let binds: Vec<(u32, u32)> = self
                .overlay
                .iter()
                .map(|(sym, kc)| (*kc, overlay_bind_keysym(*sym)))
                .collect();
            self.seat
                .set_keymap_overlay(binds)
                .map_err(|e| e.to_string())?;
        }
        Ok(out)
    }

    /// Bind one keysym (`overlay_bind_many`).
    pub fn overlay_bind(&mut self, keysym: u32) -> Result<u32, String> {
        Ok(self
            .overlay_bind_many(&[keysym])?
            .get(&keysym)
            .copied()
            .unwrap_or(0))
    }

    /// Momentary press and release with refcounted modifier synthesis appended to `into`; a
    /// modifier the client itself holds down is left alone. A caller typing a run of characters
    /// hands the compositor one ordered batch, since an event at a time costs a channel send
    /// and a calloop wake each, on the thread that also renders.
    fn tap(&mut self, kc: u32, mods: &[u32], into: &mut Vec<(u32, u32)>) {
        let mut synthed = Vec::new();
        for m in mods {
            if self.down.contains(m) && !self.mod_refs.contains_key(m) {
                continue;
            }
            let refs = self.mod_refs.entry(*m).or_insert(0);
            *refs += 1;
            if *refs == 1 {
                into.push((*m, 1));
            }
            synthed.push(*m);
        }
        into.push((kc, 1));
        into.push((kc, 0));
        for m in synthed.iter().rev() {
            let refs = self.mod_refs.get(m).copied().unwrap_or(0).saturating_sub(1);
            if refs == 0 {
                self.mod_refs.remove(m);
                into.push((*m, 0));
            } else {
                self.mod_refs.insert(*m, refs);
            }
        }
    }

    /// Deliver an ordered run of `(keycode, state)` events as one batch.
    fn inject_run(&mut self, events: Vec<(u32, u32)>) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        for (kc, state) in &events {
            if *state != 0 {
                self.down.insert(*kc);
            } else {
                self.down.remove(kc);
            }
        }
        self.seat.inject_keys(events).map_err(|e| e.to_string())
    }

    /// Type text as momentary taps, with one keymap swap per run.
    ///
    /// Every missing keysym of a run resolves in a single swap (no per-character swap storm).
    /// A run holds as many missing keysyms as there are text spares not held down, so a longer
    /// text goes out in runs that fit them, each swap riding the channel behind the taps before
    /// it. Each character prefers its canonical layout keysym (a ru layout types ф on its own
    /// key) before falling to the overlay. With `neutralize`, conflicting held Shift/AltGr are
    /// lifted around the whole run so the taps land on their resolved levels.
    ///
    /// Returns false, having typed nothing, when a character cannot be bound at all (every
    /// overlay keycode is held down, which only the first run can meet, or the keymap is a
    /// host's, whose keys do not spell it: [`Self::spells`]); true once the full text is
    /// injected.
    pub fn type_text(&mut self, text: &str, neutralize: bool) -> Result<bool, String> {
        if self.host && !self.spells(text) {
            return Ok(false);
        }
        if self.host || self.us.is_some() {
            let places: Vec<Placement> = text
                .chars()
                .map(|ch| self.text_keysym(ch))
                .filter(|keysym| *keysym != 0)
                .flat_map(|keysym| match self.map.get(&keysym) {
                    Some(place) => vec![*place],
                    None if self.us.is_some() => self.physical_places(keysym),
                    None => self.spelled(keysym),
                })
                .collect();
            self.tap_places(&places, neutralize)?;
            return Ok(true);
        }
        let mut keysyms = Vec::new();
        for ch in text.chars() {
            let mut ks = character_to_layout_keysym(ch);
            if !self.map.contains_key(&ks) {
                match universal_text_keysym(ch) {
                    Some(u) => ks = u,
                    None => continue,
                }
            }
            keysyms.push(ks);
        }
        let held: HashSet<u32> = self.pressed.values().map(|(kc, _)| *kc).collect();
        let room = self.overlay_codes[..self.text_codes]
            .iter()
            .filter(|kc| !held.contains(kc))
            .count();
        let mut runs: Vec<(Vec<u32>, Vec<u32>)> = vec![(Vec::new(), Vec::new())];
        for ks in keysyms {
            let needs_bind = !self.map.contains_key(&ks);
            let last = runs.len() - 1;
            if needs_bind && !runs[last].1.contains(&ks) {
                if room > 0 && runs[last].1.len() >= room {
                    runs.push((vec![ks], vec![ks]));
                    continue;
                }
                runs[last].1.push(ks);
            }
            runs[last].0.push(ks);
        }
        let mut lifted = Vec::new();
        let last = runs.len() - 1;
        for (i, (run, missing)) in runs.into_iter().enumerate() {
            let overlay = if missing.is_empty() {
                HashMap::new()
            } else {
                self.overlay_bind_many(&missing)?
            };
            // Resolve the run before touching state: the false path must have typed nothing
            // and charged no modifier refs.
            let mut resolved_keys = Vec::with_capacity(run.len());
            for ks in &run {
                let resolved = match self.map.get(ks) {
                    Some(p) => *p,
                    None => match overlay.get(ks) {
                        Some(kc) if *kc != 0 => (*kc, 0),
                        _ => return Ok(false),
                    },
                };
                resolved_keys.push(resolved);
            }
            if i == 0 && neutralize {
                // Lift conflicts before building the taps so `down` reflects the lift and a
                // shifted character inside the run synthesizes its Shift normally.
                lifted = self.held_conflicts(&[]);
                for kc in lifted.clone() {
                    self.inject(kc, 0)?;
                }
            }
            let mut events = Vec::new();
            for (kc, level) in resolved_keys {
                let mods = self.mods_for_level(level);
                self.tap(kc, &mods, &mut events);
            }
            if i == last {
                events.extend(lifted.iter().rev().map(|kc| (*kc, 1)));
            }
            self.inject_run(events)?;
        }
        Ok(true)
    }

    /// Tap `places` in order; with `neutralize`, with the held Shift and AltGr lifted around
    /// them.
    fn tap_places(&mut self, places: &[Placement], neutralize: bool) -> Result<(), String> {
        if places.is_empty() {
            return Ok(());
        }
        let lifted = if neutralize {
            self.lift_level_mods()?
        } else {
            Vec::new()
        };
        let mut events = Vec::new();
        for (kc, level) in places {
            let mods = self.mods_for_level(*level);
            self.tap(*kc, &mods, &mut events);
        }
        self.inject_run(events)?;
        self.restore_level_mods(&lifted)
    }

    /// Press a keysym, overlay-binding it first when the base layout lacks it.
    ///
    /// Only modifiers not already down are synthesized; a modifier the client holds as its own
    /// key is neither charged nor released here. With `neutralize`, a conflicting held
    /// Shift/AltGr is lifted around the press and restored after: a client layout's Shift
    /// pairing rarely matches the seat layout's, so the held modifier would move the key onto a
    /// different glyph. Chords pass false so Ctrl+Shift+X passes through untouched; on a host,
    /// a chord on a keysym its active layout lacks goes on the key another of its layouts has
    /// it on, and is never spelled.
    pub fn press(&mut self, keysym: u32, neutralize: bool) -> Result<(), String> {
        if let Some((kc, _)) = self.pressed.get(&keysym).cloned() {
            // Auto-repeat re-press: the first press already charged the refcounts.
            return self.inject(kc, 1);
        }
        let mut place = self.map.get(&keysym).copied();
        if place.is_none() && self.host && !neutralize {
            place = self.elsewhere.get(&keysym).copied();
            if place.is_none() {
                log::debug!(target: "input", "no layout of the host has a key for a chord; left out");
                return Ok(());
            }
        }
        if place.is_none() && self.us.is_some() {
            let mut places = self.physical_places(keysym);
            place = places.pop();
            if place.is_none() {
                log::debug!(target: "input", "no key of the layout types a character; left out");
                return Ok(());
            }
            self.tap_places(&places, neutralize)?;
        }
        if place.is_none() && self.host {
            let places = self.spelled(keysym);
            if places.is_empty() {
                log::debug!(target: "input", "the host's layout has no key for a character; left out");
            }
            return self.tap_places(&places, neutralize);
        }
        let (kc, mods) = match place {
            Some((kc, level)) => (kc, self.mods_for_level(level)),
            None => {
                let kc = self.overlay_bind(keysym)?;
                if kc == 0 {
                    // Pool exhausted (every slot held down); keycode 0 is not a key.
                    return Ok(());
                }
                (kc, Vec::new())
            }
        };
        let lifted = if neutralize {
            self.held_conflicts(&mods)
        } else {
            Vec::new()
        };
        for m in &lifted {
            self.inject(*m, 0)?;
        }
        let mut synthed = Vec::new();
        for m in &mods {
            let already = self.down.contains(m)
                || (*m == self.shift_kc && self.down.contains(&self.shift_r_kc));
            if already && !self.mod_refs.contains_key(m) {
                continue;
            }
            let refs = self.mod_refs.entry(*m).or_insert(0);
            *refs += 1;
            if *refs == 1 {
                self.inject(*m, 1)?;
            }
            synthed.push(*m);
        }
        self.pressed.insert(keysym, (kc, synthed));
        self.inject(kc, 1)?;
        for m in lifted.iter().rev() {
            self.inject(*m, 1)?;
        }
        Ok(())
    }

    /// Release the Shift and AltGr keycodes held down, for keys typed past this keymap that
    /// pick their own level (KWin's fake input); the keycodes [`Self::restore_level_mods`]
    /// presses again after them.
    pub fn lift_level_mods(&mut self) -> Result<Vec<u32>, String> {
        let lifted = self.held_conflicts(&[]);
        self.inject_run(lifted.iter().map(|kc| (*kc, 0)).collect())?;
        Ok(lifted)
    }

    /// Press again the keycodes [`Self::lift_level_mods`] released.
    pub fn restore_level_mods(&mut self, lifted: &[u32]) -> Result<(), String> {
        self.inject_run(lifted.iter().rev().map(|kc| (*kc, 1)).collect())
    }

    /// Release a pressed keysym and un-refcount the modifiers its press synthesized.
    pub fn release(&mut self, keysym: u32) -> Result<(), String> {
        let Some((kc, mods)) = self.pressed.remove(&keysym) else {
            return Ok(());
        };
        self.inject(kc, 0)?;
        for m in mods.iter().rev() {
            let refs = self.mod_refs.get(m).copied().unwrap_or(0).saturating_sub(1);
            if refs == 0 {
                self.mod_refs.remove(m);
                self.inject(*m, 0)?;
            } else {
                self.mod_refs.insert(*m, refs);
            }
        }
        Ok(())
    }

    /// Release every held key and synthetic modifier.
    pub fn reset(&mut self) {
        let pressed: Vec<_> = self.pressed.keys().copied().collect();
        for keysym in pressed {
            if self.release(keysym).is_err() {
                self.pressed.remove(&keysym);
            }
        }
        let mods: Vec<_> = self.mod_refs.keys().copied().collect();
        for m in mods {
            let _ = self.inject(m, 0);
        }
        self.mod_refs.clear();
        self.down.clear();
    }

    /// Carry what a previous owner left down across a base-layout change.
    ///
    /// Held keys and synthesized modifiers are physical keycodes the compositor still has
    /// pressed, valid under any base keymap, so the releases that follow the change must reach
    /// them: a fresh owner would drop them as no-ops and leave the keys held for good. Its
    /// overlay binds are carried by `with_overlay`.
    pub fn adopt_held(&mut self, previous: &WaylandKeymapOwner) {
        self.pressed
            .extend(previous.pressed.iter().map(|(k, v)| (*k, v.clone())));
        self.mod_refs
            .extend(previous.mod_refs.iter().map(|(k, v)| (*k, *v)));
        self.down.extend(previous.down.iter().copied());
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Stand-ins the Wayland suites share: a compiled layout's text and a recording seat.

    use std::sync::Mutex;

    use pixelflux::Error;
    use pixelflux::wayland::keymap::{KeymapPolicy, SeatKeymap, compile_rmlvo};
    use xkbcommon::xkb;

    use super::super::seat::WaylandSeat;

    /// The XKB text of `layout` on evdev/pc105 from libxkbcommon, or empty when the xkb data
    /// files are missing.
    pub fn keymap_text(layout: &str) -> String {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        match xkb::Keymap::new_from_names(
            &ctx,
            "evdev",
            "pc105",
            layout,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) {
            Some(km) => km.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
            None => String::new(),
        }
    }

    /// One `set_xkb_layout` push: layout, variant, options, model, and rules.
    pub type Rmlvo = (String, String, String, String, String);

    /// Compositor keymap plus key channel: serves whichever base text is current and records
    /// every injected `(keycode, state)`. Built with `compositor`, it keeps the keymap as the
    /// compositor does instead: pixelflux's seat policy, which splices the overlay binds on the
    /// base and keeps them across a base-layout change.
    #[derive(Default)]
    pub struct FakeSeat {
        pub text: Mutex<String>,
        pub policy: Mutex<Option<KeymapPolicy>>,
        pub injected: Mutex<Vec<(u32, u32)>>,
        /// When each injected event went in, beside `injected`.
        pub stamps: Mutex<Vec<std::time::Instant>>,
        pub down: Mutex<Vec<u32>>,
        pub layouts: Mutex<Vec<Rmlvo>>,
        pub typed: Mutex<Vec<Vec<u32>>>,
        pub scrolls: Mutex<Vec<(f64, f64)>>,
        /// The keycodes the seat held down as each of `scrolls` went in.
        pub scroll_held: Mutex<Vec<Vec<u32>>>,
        pub finger: Mutex<Vec<Option<(f64, f64)>>>,
        pub pens: Mutex<Vec<pixelflux::PenSample>>,
        pub moves: Mutex<Vec<(&'static str, f64, f64)>>,
        pub buttons: Mutex<Vec<(u32, u32)>>,
        pub typer_unavailable: Mutex<bool>,
        /// What KWin's fake input typed, batch by batch (an empty one is no batch); `None` for a
        /// compositor without it.
        pub fake_input: Mutex<Option<Vec<Vec<u32>>>>,
        /// The texts the host typed, or `None` for a host that takes no text.
        pub host_text: Mutex<Option<Vec<String>>>,
        /// The keycodes the seat held down as each of those batches was typed.
        pub fake_input_held: Mutex<Vec<Vec<u32>>>,
        pub location: Mutex<Option<(f64, f64, f64, u64)>>,
        /// The host's keymap and active layout keys pass through to, for a host capture over
        /// EIS; `None` where keys are placed in the seat's own.
        pub host: Mutex<Option<(String, u32)>>,
        /// [`WaylandSeat::keymap_generation`], moved by [`Self::switch_host`].
        pub generation: std::sync::atomic::AtomicU64,
        /// Whether the seat takes no key and no keymap, as one whose compositor is gone.
        pub refuses: std::sync::atomic::AtomicBool,
    }

    impl FakeSeat {
        /// A host capture whose keys pass to a host of `layout` over EIS, which offers no
        /// virtual keyboard to type text with.
        pub fn host(layout: &str) -> Self {
            FakeSeat {
                host: Mutex::new(Some((keymap_text(layout), 0))),
                typer_unavailable: Mutex::new(true),
                ..Default::default()
            }
        }

        fn taken(&self) -> Result<(), Error> {
            if self.refuses.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Capture("the seat is gone".into()));
            }
            Ok(())
        }

        /// The host switches to `keymap` on `layout`, as its user does.
        pub fn switch_host(&self, keymap: &str, layout: u32) {
            *self.host.lock().unwrap() = Some((keymap.to_string(), layout));
            self.generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        pub fn new(text: &str) -> Self {
            FakeSeat {
                text: Mutex::new(text.to_string()),
                ..Default::default()
            }
        }

        /// A seat whose keymap is the compositor's: `base` with the overlay binds spliced on.
        pub fn compositor(base: &str) -> Self {
            let mut policy = KeymapPolicy::seat();
            assert!(
                policy.rebuild_base(base.to_string()),
                "the base keymap compiles"
            );
            FakeSeat {
                policy: Mutex::new(Some(policy)),
                ..Default::default()
            }
        }

        /// The keysyms the keymap the seat serves gives `keycode` at its first level.
        pub fn keysyms_at(&self, keycode: u32) -> Vec<u32> {
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            let text = self.get_xkb_keymap_string().unwrap_or_default();
            xkb::Keymap::new_from_string(
                &ctx,
                text,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .map(|km| {
                km.key_get_syms_by_level(xkb::Keycode::new(keycode), 0, 0)
                    .iter()
                    .map(|s| s.raw())
                    .collect()
            })
            .unwrap_or_default()
        }

        pub fn set_text(&self, text: &str) {
            *self.text.lock().unwrap() = text.to_string();
        }

        pub fn injected(&self) -> Vec<(u32, u32)> {
            self.injected.lock().unwrap().clone()
        }

        pub fn clear(&self) {
            self.injected.lock().unwrap().clear();
            self.stamps.lock().unwrap().clear();
        }

        pub fn pressed(&self) -> Vec<u32> {
            let mut d = self.down.lock().unwrap().clone();
            d.sort_unstable();
            d
        }
    }

    impl WaylandSeat for FakeSeat {
        fn inject_key(&self, kc: u32, state: u32) -> Result<(), Error> {
            self.taken()?;
            self.injected.lock().unwrap().push((kc, state));
            self.stamps.lock().unwrap().push(std::time::Instant::now());
            let mut down = self.down.lock().unwrap();
            if state != 0 {
                if !down.contains(&kc) {
                    down.push(kc);
                }
            } else {
                down.retain(|k| *k != kc);
            }
            Ok(())
        }

        fn inject_keys(&self, events: Vec<(u32, u32)>) -> Result<(), Error> {
            for (kc, state) in events {
                self.inject_key(kc, state)?;
            }
            Ok(())
        }

        fn set_keymap_overlay(&self, binds: Vec<(u32, u32)>) -> Result<(), Error> {
            self.taken()?;
            if let Some(policy) = self.policy.lock().unwrap().as_mut() {
                policy.set_manual_overlay(&binds);
            }
            Ok(())
        }

        fn get_xkb_keymap_string(&self) -> Result<String, Error> {
            if let Some(policy) = self.policy.lock().unwrap().as_ref() {
                return Ok(policy.keymap_text());
            }
            Ok(self.text.lock().unwrap().clone())
        }

        fn get_seat_keymap(&self) -> Result<SeatKeymap, Error> {
            if let Some((text, layout)) = self.host.lock().unwrap().clone() {
                return Ok(SeatKeymap {
                    text,
                    layout,
                    host: true,
                });
            }
            Ok(SeatKeymap {
                text: self.get_xkb_keymap_string()?,
                layout: 0,
                host: false,
            })
        }

        fn keymap_generation(&self) -> u64 {
            self.generation.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn set_xkb_layout(
            &self,
            l: String,
            v: String,
            o: String,
            m: String,
            r: String,
        ) -> Result<bool, Error> {
            if let Some(policy) = self.policy.lock().unwrap().as_mut() {
                let Some(text) = compile_rmlvo(&r, &m, &l, &v, &o) else {
                    return Ok(false);
                };
                policy.rebuild_base(text);
            }
            self.layouts.lock().unwrap().push((l, v, o, m, r));
            Ok(true)
        }

        fn get_keyboard_state(&self) -> Result<(Vec<u32>, u32), Error> {
            Ok((self.pressed(), 0))
        }

        fn type_keysyms_wayland(&self, _display: String, keysyms: Vec<u32>) -> Result<(), Error> {
            if *self.typer_unavailable.lock().unwrap() {
                return Err(Error::Unavailable(
                    "zwp_virtual_keyboard_manager_v1 missing".into(),
                ));
            }
            self.typed.lock().unwrap().push(keysyms);
            Ok(())
        }

        fn type_keysyms_fake_input(&self, keysyms: Vec<u32>) -> Result<(), Error> {
            match self.fake_input.lock().unwrap().as_mut() {
                Some(_) if keysyms.is_empty() => Ok(()),
                Some(typed) => {
                    typed.push(keysyms);
                    self.fake_input_held.lock().unwrap().push(self.pressed());
                    Ok(())
                }
                None => Err(Error::Unavailable("no org_kde_kwin_fake_input".into())),
            }
        }

        fn type_text_host(&self, text: String) -> Result<(), Error> {
            match self.host_text.lock().unwrap().as_mut() {
                Some(typed) => {
                    typed.extend(Some(text).filter(|text| !text.is_empty()));
                    Ok(())
                }
                None => Err(Error::Unavailable("no host capture".into())),
            }
        }

        fn inject_mouse_move(&self, x: f64, y: f64) -> Result<Option<u64>, Error> {
            self.moves.lock().unwrap().push(("absolute", x, y));
            Ok(None)
        }

        fn inject_relative_mouse_move(&self, dx: f64, dy: f64) -> Result<Option<u64>, Error> {
            self.moves.lock().unwrap().push(("relative", dx, dy));
            Ok(None)
        }

        fn inject_mouse_button(&self, button: u32, state: u32) -> Result<(), Error> {
            self.buttons.lock().unwrap().push((button, state));
            Ok(())
        }

        fn inject_mouse_scroll(&self, x: f64, y: f64) -> Result<(), Error> {
            // Under `down`'s lock, so no key lands between the scroll and what it saw held.
            let down = self.down.lock().unwrap();
            self.scrolls.lock().unwrap().push((x, y));
            self.scroll_held.lock().unwrap().push(down.clone());
            Ok(())
        }

        fn inject_finger_scroll(&self, dx: f64, dy: f64) -> Result<(), Error> {
            self.finger.lock().unwrap().push(Some((dx, dy)));
            Ok(())
        }

        fn inject_finger_scroll_end(&self) -> Result<(), Error> {
            self.finger.lock().unwrap().push(None);
            Ok(())
        }
        fn inject_pen(&self, sample: pixelflux::PenSample) -> Result<(), Error> {
            self.pens.lock().unwrap().push(sample);
            Ok(())
        }

        fn pointer_location(&self) -> Option<(f64, f64, f64, u64)> {
            *self.location.lock().unwrap()
        }

        fn set_app_wayland_display(&self, _display: String) {}

        fn clipboard_unwatch_app(&self, _display: String) {}
        fn set_text_caret_sink(&self, _sink: std::sync::Arc<dyn pixelflux::sink::TextCaretSink>) {}
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{FakeSeat, keymap_text};
    use super::*;

    #[test]
    fn overlay_binds_take_text_spares_first_and_recycle_them() {
        let us = keymap_text("us");
        if us.is_empty() {
            eprintln!("skipped: xkb data files unavailable");
            return;
        }
        let seat = Arc::new(FakeSeat::new(&us));
        let mut owner = WaylandKeymapOwner::new(seat.clone(), &us).unwrap();
        assert!(owner.resolves(0x61));
        assert!(!owner.resolves(0x0100_D55C));
        let text = owner.text_codes;
        assert!(text > 0, "a pc105 us keymap leaves F13-F24 free");
        let first: Vec<u32> = (0..text as u32)
            .map(|i| owner.overlay_bind(0x0100_AC00 + i).unwrap())
            .collect();
        assert_eq!(first, owner.overlay_codes[..text].to_vec());
        let next = owner.overlay_bind(0x0100_AC00 + text as u32).unwrap();
        assert_eq!(
            next, first[0],
            "the oldest text spare is recycled before any other keycode"
        );
        assert!(owner.type_text("한국어 입력 abc", false).unwrap());
        let typed = seat.injected();
        assert!(typed.iter().filter(|(_, s)| *s == 1).count() >= 10);
    }

    /// The keys that go down, by keycode.
    fn presses(seat: &FakeSeat) -> Vec<u32> {
        let downs = seat.injected().into_iter().filter(|(_, state)| *state == 1);
        let keys = downs.map(|(kc, _)| kc).collect();
        seat.clear();
        keys
    }

    /// An owner over a host's keymap that keys pass through to.
    fn host_owner(text: &str, layout: u32) -> (WaylandKeymapOwner, Arc<FakeSeat>) {
        let seat = Arc::new(FakeSeat::default());
        let keymap = SeatKeymap {
            text: text.to_string(),
            layout,
            host: true,
        };
        (
            WaylandKeymapOwner::for_seat(seat.clone(), &keymap, &[]).unwrap(),
            seat,
        )
    }

    /// The French `^` is AltGr+9: the host reads the keys it is sent through that keymap, so
    /// they are AltGr and 9 themselves, the Shift the user holds lifted around them, and never
    /// the 6 that carries `^` on a US keyboard.
    #[test]
    fn a_hosts_character_goes_on_the_keys_that_type_it_on_the_hosts_layout() {
        const SHIFT: u32 = 50;
        // The right Alt key, which a French layout makes ISO_Level3_Shift.
        const ALTGR: u32 = 108;
        const AE09: u32 = 18;
        let fr = keymap_text("fr");
        assert!(!fr.is_empty(), "the xkb data files are in the sandbox");
        let (mut owner, seat) = host_owner(&fr, 0);
        owner.press(KEYSYM_SHIFT_L, false).unwrap();
        seat.clear();
        owner.press(0x5e, true).unwrap();
        owner.release(0x5e).unwrap();
        assert_eq!(
            seat.injected(),
            [
                (SHIFT, 0),
                (ALTGR, 1),
                (AE09, 1),
                (SHIFT, 1),
                (AE09, 0),
                (ALTGR, 0)
            ]
        );
        owner.release(KEYSYM_SHIFT_L).unwrap();
        seat.clear();
        owner.press(0x21, true).unwrap();
        owner.release(0x21).unwrap();
        assert_eq!(presses(&seat), [61], "! is the key left of the right Shift");

        // É, which Chrome sends for the é key under Caps Lock, is the dead acute on AltGr and
        // the comma key, then Shift and E: under AltGr, E would type the euro sign.
        const AB07: u32 = 58;
        const AD03: u32 = 26;
        owner.press(0xC9, true).unwrap();
        owner.release(0xC9).unwrap();
        let mut held = HashSet::new();
        let mut downs = Vec::new();
        for (keycode, state) in seat.injected() {
            if state == 1 {
                if keycode == AD03 {
                    assert!(held.contains(&SHIFT) && !held.contains(&ALTGR), "{held:?}");
                }
                held.insert(keycode);
                downs.push(keycode);
            } else {
                held.remove(&keycode);
            }
        }
        assert_eq!(downs, [ALTGR, AB07, SHIFT, AD03]);
        assert!(held.is_empty(), "{held:?}");
    }

    /// A host takes no binds: what its layout has no key for is spelled with a dead key where
    /// it can be, and otherwise pressed nowhere, so its caller types it as text.
    #[test]
    fn a_host_is_never_given_a_bind() {
        let de = keymap_text("de");
        assert!(!de.is_empty(), "the xkb data files are in the sandbox");
        let (mut owner, seat) = host_owner(&de, 0);
        assert!(owner.on_host());
        assert!(
            owner.resolves(0x5e),
            "the dead circumflex and space spell ^"
        );
        owner.press(0x5e, true).unwrap();
        owner.release(0x5e).unwrap();
        assert_eq!(presses(&seat), [49, 65]);
        assert!(!owner.resolves(0x0100_65E5));
        owner.press(0x0100_65E5, true).unwrap();
        owner.release(0x0100_65E5).unwrap();
        assert_eq!(seat.injected(), Vec::new());
        assert_eq!(owner.overlay_len(), 0);
    }

    /// Keys are placed on the layout the host has active, not its first.
    #[test]
    fn a_host_with_two_layouts_is_typed_on_the_active_one() {
        let both = keymap_text("us,fr");
        assert!(!both.is_empty(), "the xkb data files are in the sandbox");
        let (mut us, seat) = host_owner(&both, 0);
        us.press(0x21, true).unwrap();
        assert_eq!(presses(&seat), [50, 10]);
        let (mut fr, seat) = host_owner(&both, 1);
        fr.press(0x21, true).unwrap();
        assert_eq!(presses(&seat), [61]);
    }

    #[test]
    fn physical_keys_spell_what_the_layout_has_no_key_for() {
        const SHIFT: u32 = 50;
        let (de, us, ru) = (keymap_text("de"), keymap_text("us"), keymap_text("ru"));
        if de.is_empty() {
            eprintln!("skipped: xkb data files unavailable");
            return;
        }
        let owner = |text: &str| {
            let seat = Arc::new(FakeSeat::new(text));
            let owner = WaylandKeymapOwner::new(seat.clone(), text).unwrap();
            (owner.physical(), seat)
        };
        let base: HashSet<u32> = (9..=133).collect();

        // The dead circumflex left of 1 and the e; z where the German keyboard has it; the dead
        // acute left of Backspace and a shifted E.
        let (mut german, seat) = owner(&de);
        assert!(german.type_text("êz", true).unwrap());
        assert_eq!(presses(&seat), [49, 26, 29]);
        german.press(0xC9, true).unwrap();
        assert_eq!(presses(&seat), [21, SHIFT, 26]);
        german.release(0xC9).unwrap();
        assert_eq!(seat.pressed(), Vec::<u32>::new());

        // No key of the layout, no spare one either: the rest is typed.
        assert!(german.type_text("a日b", true).unwrap());
        assert_eq!(presses(&seat), [38, 56]);
        german.press(0x0100_65E5, true).unwrap();
        german.release(0x0100_65E5).unwrap();
        assert_eq!(seat.injected(), Vec::new());

        // A spacing accent the layout has only as a dead key is no key of it either.
        assert!(german.type_text("a´b", true).unwrap());
        assert_eq!(presses(&seat), [38, 56]);

        // A client that switched its own layout after the seat's was set: the key it struck.
        let (mut russian, seat) = owner(&ru);
        assert!(russian.type_text("ф", true).unwrap());
        assert!(russian.type_text("a", true).unwrap());
        assert_eq!(presses(&seat), [38, 38]);
        let (mut american, seat) = owner(&us);
        assert!(american.type_text("ф", true).unwrap());
        assert_eq!(presses(&seat), [38]);

        american.press(0x0100_0444, true).unwrap();
        assert_eq!(presses(&seat), [38]);
        american.release(0x0100_0444).unwrap();
        assert_eq!(seat.pressed(), Vec::<u32>::new());

        // A syllable by the keys it is made of, the last held as long as the client holds it.
        assert!(american.type_text("한", true).unwrap());
        assert_eq!(presses(&seat), [42, 45, 39]);
        american.press(0x0100_AF49, true).unwrap();
        assert_eq!(seat.pressed(), [27]);
        assert_eq!(presses(&seat), [SHIFT, 27, 43, 45, 27]);
        american.release(0x0100_AF49).unwrap();
        assert_eq!(seat.pressed(), Vec::<u32>::new());

        american.type_text("Größe, naïve, 한글!", true).unwrap();
        assert!(presses(&seat).iter().all(|kc| base.contains(kc)));
    }

    #[test]
    fn carried_binds_keep_their_class_and_text_recycles_onto_text_spares() {
        let us = keymap_text("us");
        if us.is_empty() {
            eprintln!("skipped: xkb data files unavailable");
            return;
        }
        let seat = Arc::new(FakeSeat::new(&us));
        let fresh = WaylandKeymapOwner::new(seat.clone(), &us).unwrap();
        let text = fresh.text_codes;
        assert!(
            fresh.overlay_codes.len() > text + OVERFLOW_SLOTS as usize,
            "a pc105 us keymap has spares past the text ones"
        );
        let other = fresh.overlay_codes[text];
        // One bind each on a text spare, another spare, and the overflow band, as an owner that
        // had run past its text spares leaves them.
        let carried = [
            (0x0100_B000, fresh.overlay_codes[0]),
            (0x0100_B001, other),
            (0x0100_B002, OVERFLOW_BASE_KEYCODE),
        ];
        let mut owner = WaylandKeymapOwner::with_overlay(seat, &us, &carried).unwrap();
        assert_eq!(owner.text_codes, text, "the text spares stay as many");
        assert_eq!(
            owner.overlay_codes, fresh.overlay_codes,
            "and the pool as it was"
        );
        for (sym, kc) in carried {
            assert_eq!(owner.overlay_keycode(sym), Some(kc));
        }
        let filled: Vec<u32> = (1..text as u32)
            .map(|i| owner.overlay_bind(0x0100_AC00 + i).unwrap())
            .collect();
        assert_eq!(
            filled,
            fresh.overlay_codes[1..text].to_vec(),
            "the free text spares first"
        );
        let next = owner.overlay_bind(0x0100_AD00).unwrap();
        assert_eq!(
            next, fresh.overlay_codes[0],
            "then the oldest text bind, the carried one"
        );
        let again = owner.overlay_bind(0x0100_AD01).unwrap();
        assert_eq!(
            again, filled[0],
            "a text spare again, not the carried keycodes past the text spares"
        );
        assert_eq!(owner.overlay_keycode(0x0100_B001), Some(other));
        assert_eq!(
            owner.overlay_keycode(0x0100_B002),
            Some(OVERFLOW_BASE_KEYCODE)
        );
    }
}
