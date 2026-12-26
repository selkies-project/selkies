/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A paste waits for the copy it is to paste.
//!
//! A large copy goes up in parts, with the keys between them, so that typing does not wait behind it.
//! A paste typed meanwhile would paste what the session had before. So its key is held until the copy
//! is there, and with it what is done after it, in its order: every key, and the clicks, scrolls, and
//! touches, which would otherwise reach the session with the paste's Control still down and change
//! where it lands. The pointer goes on moving.
//!
//! A pen and the contacts of fingers are told of many times a second, and the queue to the session,
//! which all of it goes to at once, takes only so much and drops the rest. So of their long way
//! behind a paste the first [`WAY`] places are kept, and after them only the newest of each time that
//! what is down changes: a stroke may lose its shape, and never its end.
//!
//! Where the copy does not get there, or takes too long, the paste is dropped and the rest goes.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use selkies_client_core::input::encoder::key_heartbeat;
use selkies_client_core::input::keyboard::BEAT;

use crate::clipboard_io::Way;

/// The longest a paste is held.
pub(super) const PATIENCE: Duration = Duration::from_secs(10);

/// The most places of pens and fingers that are held one by one.
const WAY: usize = 100;

/// The keys that change what another means, by their keysyms: both sides of each.
const SHIFT: [u32; 2] = [0xffe1, 0xffe2];
const CONTROL: [u32; 2] = [0xffe3, 0xffe4];
const META: [u32; 4] = [0xffe7, 0xffe8, 0xffeb, 0xffec];
const ALT: [u32; 2] = [0xffe9, 0xffea];

/// What is held, each verb for the connection it goes to.
#[derive(Debug, Default)]
pub(super) struct Held<T> {
    verbs: VecDeque<(T, String)>,
    since: Option<Instant>,
    /// The modifiers that are down as the session was told.
    down: Vec<u32>,
    /// The buttons that are down as each connection was told, where any are.
    buttons: Vec<(T, u32)>,
    /// Where the pointer went to after a click that is held.
    moved: Option<(T, String)>,
    /// When the session last heard of the modifiers from here.
    beaten: Option<Instant>,
}

/// What was held, once it goes.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Gone<T> {
    /// What goes to the session, in its order.
    pub verbs: Vec<(T, String)>,
    /// A paste was dropped, as its copy did not get there.
    pub dropped: bool,
}

/// What the pointer does by a verb.
struct Pointer<'a> {
    verb: &'a str,
    x: &'a str,
    y: &'a str,
    buttons: u32,
    scroll: &'a str,
}

impl<'a> Pointer<'a> {
    fn of(verb: &'a str) -> Option<Self> {
        let mut parts = verb.split(',');
        let kind = parts.next().filter(|kind| matches!(*kind, "m" | "m2"))?;
        Some(Self {
            verb: kind,
            x: parts.next()?,
            y: parts.next()?,
            buttons: parts.next()?.parse().ok()?,
            scroll: parts.next()?,
        })
    }

    /// The same movement with these buttons, and nothing scrolled.
    fn moving(&self, buttons: u32) -> String {
        let Self { verb, x, y, .. } = self;
        format!("{verb},{x},{y},{buttons},0")
    }

    /// What it does without the movement, where that has gone already. It has no number of its own, as
    /// later ones may have been read by the time it goes.
    fn doing(&self) -> String {
        let Self {
            verb,
            buttons,
            scroll,
            ..
        } = self;
        let (x, y) = if *verb == "m2" {
            ("0", "0")
        } else {
            (self.x, self.y)
        };
        format!("{verb},{x},{y},{buttons},{scroll}")
    }
}

/// The key that a verb of this kind names.
fn key_of(verb: &str, kind: &str) -> Option<u32> {
    let key = verb.strip_prefix(kind)?.split(',').next()?;
    key.parse().ok()
}

/// Whether a verb is a key's, finished text, or a hand's, but for the pointer's own.
fn is_done(verb: &str) -> bool {
    let kind = verb.split(',').next().unwrap_or(verb);
    matches!(kind, "kd" | "ku" | "kr" | "co" | "tc" | "pn" | "sf" | "sfe")
}

/// What is down by a verb that tells of a pen or of every finger, after the verb's kind: the pen's
/// flags and the buttons of its barrel, or whether fingers were canceled and the numbers of the rest.
fn down_by_hand(verb: &str) -> Option<Vec<&str>> {
    let mut parts = verb.split(',');
    let kind = parts.next()?;
    let mut down = vec![kind];
    match kind {
        "pn" => down.extend(parts.skip(6)),
        "tc" => {
            down.push(parts.next()?);
            // A finger's number is followed by its place, and the last is the message's own.
            let fingers: Vec<_> = parts.collect();
            let (fingers, _) = fingers.as_chunks::<3>();
            down.extend(fingers.iter().map(|[number, ..]| number));
        }
        _ => return None,
    }
    Some(down)
}

impl<T: Clone + PartialEq> Held<T> {
    /// Whether one of these is down.
    fn holds(&self, keys: &[u32]) -> bool {
        self.down.iter().any(|down| keys.contains(down))
    }

    /// Whether a verb presses the last key of a paste: V with Control or Command, or Insert with
    /// Shift.
    fn pastes(&self, verb: &str) -> bool {
        const V: [u32; 2] = [0x56, 0x76];
        const INSERT: [u32; 2] = [0xff63, 0xff9e];
        let chord = (self.holds(&CONTROL) || self.holds(&META)) && !self.holds(&ALT);
        key_of(verb, "kd,").is_some_and(|key| {
            (V.contains(&key) && chord) || (INSERT.contains(&key) && self.holds(&SHIFT))
        })
    }

    /// The buttons `to` knows of.
    fn pressed(&self, to: &T) -> u32 {
        let known = self.buttons.iter().find(|(other, _)| other == to);
        known.map_or(0, |(_, buttons)| *buttons)
    }

    /// Notes which modifiers and buttons are down once the session hears this.
    fn note(&mut self, to: &T, verb: &str) {
        if verb == "kr" {
            self.down.clear();
        } else if let Some(key) = key_of(verb, "ku,") {
            self.down.retain(|down| *down != key);
        } else if let Some(key) = key_of(verb, "kd,") {
            let modifier = [&SHIFT[..], &CONTROL, &META, &ALT].concat().contains(&key);
            if modifier && !self.down.contains(&key) {
                self.down.push(key);
            }
        } else if let Some(pointer) = Pointer::of(verb)
            && pointer.buttons != self.pressed(to)
        {
            self.buttons.retain(|(other, _)| other != to);
            if pointer.buttons != 0 {
                self.buttons.push((to.clone(), pointer.buttons));
            }
        }
    }

    /// Takes a verb, and returns what goes at once: the verb itself, unless a paste is held, or this
    /// is one and a copy is `busy` on its way. While one is held only the pointer moves, with the
    /// buttons the session knows of, and which keys are down is told from here
    /// ([`beat`](Self::beat)).
    pub(super) fn pass(
        &mut self,
        to: T,
        verb: String,
        busy: impl FnOnce() -> bool,
    ) -> Option<(T, String)> {
        if self.since.is_none() {
            if !(self.pastes(&verb) && busy()) {
                self.note(&to, &verb);
                return Some((to, verb));
            }
            self.since = Some(Instant::now());
        }
        if let Some(pointer) = Pointer::of(&verb) {
            let known = self.pressed(&to);
            let last = self.verbs.iter().rev().find_map(|(other, verb)| {
                let pointer = Pointer::of(verb).filter(|_| *other == to)?;
                Some(pointer.buttons)
            });
            let moves = pointer.scroll == "0" && pointer.buttons == last.unwrap_or(known);
            let goes = pointer.moving(known);
            if !moves {
                self.verbs.push_back((to.clone(), pointer.doing()));
                self.moved = None;
            } else if last.is_some() && pointer.verb == "m" {
                self.moved = Some((to.clone(), pointer.moving(pointer.buttons)));
            }
            return Some((to, goes));
        }
        if verb.starts_with("kh,") {
            return None;
        }
        if !is_done(&verb) {
            return Some((to, verb));
        }
        if let Some(down) = down_by_hand(&verb) {
            let places = self.verbs.iter();
            let places = places.filter(|(_, held)| down_by_hand(held).is_some());
            if places.count() >= WAY
                && let Some((other, held)) = self.verbs.back_mut()
                && *other == to
                && down_by_hand(held) == Some(down)
            {
                *held = verb;
                return None;
            }
        }
        self.verbs.push_back((to, verb));
        None
    }

    /// What goes now, by the `way` of the copy that is waited for.
    pub(super) fn due(&mut self, way: impl FnOnce() -> Way) -> Gone<T> {
        let mut gone = Gone {
            verbs: Vec::new(),
            dropped: false,
        };
        let Some(since) = self.since else {
            return gone;
        };
        let there = match way() {
            Way::Busy if since.elapsed() < PATIENCE => return gone,
            way => way == Way::Clear,
        };
        (self.since, self.beaten) = (None, None);
        let held = std::mem::take(&mut self.verbs);
        for (to, verb) in held.into_iter().chain(self.moved.take()) {
            if !there && self.pastes(&verb) {
                gone.dropped = true;
                continue;
            }
            self.note(&to, &verb);
            gone.verbs.push((to, verb));
        }
        gone
    }

    /// Forgets what is held for a connection that is gone. Returns whether there was anything: the
    /// session is to let go of every key then, as nobody else tells it of these.
    pub(super) fn leave(&mut self, to: &T) -> bool {
        let before = self.verbs.len();
        self.verbs.retain(|(other, _)| other != to);
        self.buttons.retain(|(other, _)| other != to);
        self.moved.take_if(|(other, _)| other == to);
        let left = self.verbs.len() < before;
        if left {
            self.down.clear();
        }
        if self.verbs.is_empty() {
            (self.since, self.beaten) = (None, None);
        }
        left
    }

    /// Whether anything waits for a copy.
    pub(super) const fn waits(&self) -> bool {
        self.since.is_some()
    }

    /// Says that the modifiers of a held paste are down, where that is due: its user may have let go of
    /// them, and the session drops a key it hears nothing of, so that a V alone would come.
    pub(super) fn beat(&mut self, now: Instant) -> Option<(T, String)> {
        self.since?;
        let (to, _) = self.verbs.front()?;
        let due = |last| now.saturating_duration_since(last) >= BEAT;
        if !self.beaten.is_none_or(due) {
            return None;
        }
        self.beaten = Some(now);
        Some((to.clone(), key_heartbeat(&self.down)?))
    }
}

#[cfg(test)]
mod tests {
    use selkies_client_core::input::encoder::key_release_all;

    use super::*;

    const V: &str = "kd,118";

    fn pass(held: &mut Held<u8>, verb: &str, busy: bool) -> bool {
        held.pass(0, verb.to_owned(), || busy).is_some()
    }

    #[test]
    fn the_keys_of_a_paste_are_known() {
        let [shift, control, alt, meta] = [SHIFT[0], CONTROL[1], ALT[0], META[2]];
        for (down, key, is) in [
            (&[control][..], 0x76, true),
            (&[control, shift], 0x56, true),
            (&[meta], 0x76, true),
            (&[shift], 0xff63, true),
            (&[], 0x76, false),
            (&[control, alt], 0x76, false),
            (&[control], 0x63, false),
            (&[control], 0xff63, false),
        ] {
            let mut held = Held::default();
            for key in down {
                assert!(pass(&mut held, &format!("kd,{key}"), true));
            }
            assert_eq!(
                !pass(&mut held, &format!("kd,{key}"), true),
                is,
                "{down:x?} {key:x}"
            );
        }
        // One let go before, by itself or with all, makes no paste.
        for up in ["ku,65508", "kr"] {
            let mut held = Held::default();
            for verb in ["kd,65508", up, V] {
                assert!(pass(&mut held, verb, true), "{verb} after {up}");
            }
        }
    }

    /// The verbs that go by the `way` of the copy, and whether a paste was dropped.
    fn due(held: &mut Held<u8>, way: Way) -> (Vec<String>, bool) {
        let gone = held.due(|| way);
        let verbs = gone.verbs.into_iter().map(|(_, verb)| verb);
        (verbs.collect(), gone.dropped)
    }

    fn holding() -> Held<u8> {
        let mut held = Held::default();
        assert!(pass(&mut held, "kd,65507", true));
        assert!(!pass(&mut held, V, true));
        held
    }

    #[test]
    fn a_paste_waits_for_the_copy_and_what_is_typed_after_it_for_the_paste() {
        let mut held = Held::default();
        assert!(pass(&mut held, "kd,65507", true));
        assert!(pass(&mut held, V, false), "nothing on its way");
        assert!(pass(&mut held, "ku,118", false));
        let all = key_release_all();
        let chord = [V, "ku,118", "ku,65507", "kd,97", "co,end,말", &all];
        for verb in chord {
            assert!(!pass(&mut held, verb, true), "{verb}");
        }
        assert!(pass(&mut held, "r,800x600", true), "no hand's");
        assert_eq!(due(&mut held, Way::Busy), (vec![], false));

        // Control stays down in the session, though it is up here and the window says so.
        let now = Instant::now();
        assert!(!pass(&mut held, "kh,97", true));
        assert_eq!(held.beat(now), Some((0, "kh,65507".to_owned())));
        assert_eq!(held.beat(now + BEAT / 2), None);
        assert!(held.beat(now + BEAT).is_some());

        let (gone, dropped) = due(&mut held, Way::Clear);
        assert_eq!(
            (gone.as_slice(), dropped),
            (&chord.map(str::to_owned)[..], false)
        );
        assert_eq!(held.beat(now + 2 * BEAT), None);
        assert!(pass(&mut held, V, true), "Control is up by now");
    }

    #[test]
    fn a_click_behind_a_held_paste_waits_for_it_and_the_pointer_moves_on() {
        let mut held = holding();
        let hand = |held: &mut Held<u8>, verb: &str| {
            let goes = held.pass(0, verb.to_owned(), || true);
            goes.map(|(_, verb)| verb).unwrap_or_default()
        };
        assert_eq!(hand(&mut held, "m,5,5,0,0"), "m,5,5,0,0");
        assert!(!pass(&mut held, "ku,65507", true));
        assert_eq!(hand(&mut held, "m,9,9,1,0"), "m,9,9,0,0", "pressed");
        assert_eq!(hand(&mut held, "m,10,9,1,0"), "m,10,9,0,0", "dragged");
        assert_eq!(hand(&mut held, "m,20,9,0,0"), "m,20,9,0,0", "let go");
        assert_eq!(hand(&mut held, "m,21,9,8,1"), "m,21,9,0,0", "a notch");
        assert_eq!(hand(&mut held, "m,21,9,0,0"), "m,21,9,0,0");
        assert_eq!(hand(&mut held, "m,30,9,0,0"), "m,30,9,0,0");
        for touch in ["tc,0,4,2,4,1", "sf,0.00,3.00"] {
            assert_eq!(hand(&mut held, touch), "");
        }
        let behind = [
            V,
            "ku,65507",
            "m,9,9,1,0",
            "m,20,9,0,0",
            "m,21,9,8,1",
            "m,21,9,0,0",
            "tc,0,4,2,4,1",
            "sf,0.00,3.00",
            "m,30,9,0,0",
        ];
        assert_eq!(due(&mut held, Way::Clear).0, behind);

        // By distances, none is gone twice; a button that was down before stays so.
        assert!(pass(&mut held, "m2,1,1,4,0", true));
        assert!(pass(&mut held, "kd,65507", true));
        assert!(!pass(&mut held, V, true));
        assert_eq!(hand(&mut held, "m2,3,4,4,0"), "m2,3,4,4,0");
        assert_eq!(hand(&mut held, "m2,5,6,5,0"), "m2,5,6,4,0");
        assert_eq!(hand(&mut held, "m2,7,8,5,0"), "m2,7,8,4,0");
        assert_eq!(due(&mut held, Way::Clear).0, [V, "m2,0,0,5,0"]);
        assert_eq!(held.pressed(&0), 5);
    }

    /// The session's queue takes 256 verbs, so that no stroke may be held as more.
    #[test]
    fn a_pens_strokes_behind_a_held_paste_end_as_they_did() {
        let pen = |x: usize, down: bool| {
            let pressure = if down { 0.5 } else { 0.0 };
            format!("pn,{x},7,{pressure},0.00,0.00,0.00,{},0", u8::from(down))
        };
        for (way, first) in [(Way::Clear, Some(V)), (Way::Lost, None)] {
            let mut held = Held::default();
            // One that began before is held as it is, and lifts behind the paste.
            assert!(pass(&mut held, &pen(1, true), true));
            assert!(pass(&mut held, "kd,65507", true));
            assert!(!pass(&mut held, V, true));
            for x in 2..2000 {
                assert!(!pass(&mut held, &pen(x, true), true));
            }
            assert!(!pass(&mut held, &pen(2000, false), true));
            for x in 3000..4000 {
                assert!(!pass(&mut held, &pen(x, true), true));
            }
            assert!(!pass(&mut held, &pen(4000, false), true));
            assert!(!pass(&mut held, "ku,65507", true));

            let (gone, _) = due(&mut held, way);
            assert!(gone.len() < 120, "{} verbs", gone.len());
            let second = pen(2, true);
            assert_eq!(
                gone.first().map(String::as_str),
                first.or(Some(second.as_str()))
            );
            let ends = [
                pen(1999, true),
                pen(2000, false),
                pen(3999, true),
                pen(4000, false),
                "ku,65507".to_owned(),
            ];
            assert_eq!(gone[gone.len() - ends.len()..], ends);
            assert!(pass(&mut held, &pen(4001, true), true), "and the next goes");
        }
    }

    #[test]
    fn fingers_behind_a_held_paste_are_lifted_as_they_were() {
        let mut held = holding();
        let mut number = 0;
        let mut say = |held: &mut Held<u8>, fingers: &str| {
            number += 1;
            let verb = format!("tc,{fingers},{number}");
            assert!(!pass(held, &verb, true), "{verb}");
            verb
        };
        let mut ends = Vec::new();
        for x in 0..1000 {
            say(&mut held, &format!("0,4,{x},9"));
        }
        for x in 0..999 {
            say(&mut held, &format!("0,4,7,9,5,{x},9"));
        }
        ends.push(say(&mut held, "0,4,7,9,5,999,9"));
        // One lifts and another lands where it was: as many as before, and not the same.
        ends.push(say(&mut held, "0,5,999,9"));
        for x in 0..999 {
            say(&mut held, &format!("0,5,{x},9,6,7,9"));
        }
        ends.push(say(&mut held, "0,5,999,9,6,7,9"));
        ends.push(say(&mut held, "0,6,7,9"));
        ends.push(say(&mut held, "1"));

        let (gone, _) = due(&mut held, Way::Clear);
        assert!(gone.len() < 120, "{} verbs", gone.len());
        assert_eq!(gone[0], V);
        assert_eq!(gone[1], "tc,0,4,0,9,1", "the first places are kept");
        assert_eq!(gone[gone.len() - ends.len()..], ends);
    }

    #[test]
    fn a_paste_whose_copy_does_not_come_is_dropped_and_the_rest_goes() {
        for (way, late) in [(Way::Lost, false), (Way::Busy, true)] {
            let mut held = holding();
            let more = ["ku,118", V, "ku,118", "ku,65507", V, "ku,118", "m,1,1,1,0"];
            for verb in more {
                pass(&mut held, verb, true);
            }
            if late {
                held.since = Instant::now().checked_sub(PATIENCE);
            }
            let rest = ["ku,118", "ku,118", "ku,65507", V, "ku,118", "m,1,1,1,0"];
            let (gone, dropped) = due(&mut held, way);
            assert_eq!(gone, rest, "{way:?}: a V by itself is typed");
            assert!(dropped);
        }
    }

    /// A paste is held with its Control still down; whichever way it ends, the session hears that
    /// Control is up, and nothing keeps it down any longer.
    #[test]
    fn control_is_let_go_on_every_way_out_of_a_held_paste() {
        let over = |mut held: Held<u8>, way: &str| {
            assert_eq!(held.beat(Instant::now() + 9 * BEAT), None, "{way}");
            assert_eq!((held.down.len(), held.verbs.len()), (0, 0), "{way}");
            assert!(pass(&mut held, V, true), "{way}: no paste without Control");
        };
        for (up, way, goes, name) in [
            (
                "ku,65507",
                Way::Clear,
                true,
                "the copy came, or none may go",
            ),
            ("ku,65507", Way::Lost, false, "the copy was lost"),
            ("kr", Way::Clear, true, "the window lost the focus"),
            ("kr", Way::Busy, false, "and then the time was over"),
        ] {
            let mut held = holding();
            assert!(held.beat(Instant::now()).is_some());
            assert!(!pass(&mut held, up, true));
            if way == Way::Busy {
                held.since = Instant::now().checked_sub(PATIENCE);
            }
            let (gone, _) = due(&mut held, way);
            assert_eq!(gone, if goes { vec![V, up] } else { vec![up] }, "{name}");
            over(held, name);
        }

        let mut held = holding();
        assert!(!held.leave(&1), "another's");
        assert!(held.beat(Instant::now() + BEAT).is_some());
        assert!(held.leave(&0));
        over(held, "its window was closed");
    }
}
