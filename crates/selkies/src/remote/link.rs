/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keyboard and the pointer of another machine behind the X server's interface, so the shim
//! that types on X11 types here with its rules for held modifiers and text.
//!
//! A VNC server is told keysyms, not keys, and finds the key on its own layout. One that stands
//! for a keyboard, as a virtual machine's does, presses that key and no more, so Shift has to be
//! down for a capital or a symbol above a digit as it would be on the keyboard it stands for. The
//! link is therefore a keyboard of the US layout: a character of it is a key and a level, for
//! which the shim presses Shift or lets it go, and what is sent is the keysym of that level. Every
//! other character is bound to a spare number, as on an X server, and sent by its own keysym, a
//! capital with Shift down: a server that adds a letter to its layout may add it in both cases, and
//! goes by Shift from then on. The keys that carry no character get a number as they are first
//! pressed.
//!
//! A virtual machine's system reads the keys with a layout of its own, which its server knows
//! nothing of. Where the settings name it (`vnc_keyboard_layout`), the link is a keyboard of that
//! layout in place of the US one, AltGr included, and a key is sent with its number on a PC
//! keyboard too, for a server that takes one. A character without a key goes to such a server by
//! the dead key and the letter that spell it, where the layout has them. The US keyboard goes
//! without numbers: a server that has another layout finds a character by its keysym alone.
//!
//! The pointer is told by where it is and which buttons are down, never by a distance, so the link
//! keeps both, and goes on from where the machine says that something else moved it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::{Mutex, MutexGuard};

use super::Machine;
use super::layout::{self, Key};
use crate::input::keysyms::{
    KEYSYM_ISO_LEVEL3_SHIFT, KEYSYM_LEFT_ARROW, KEYSYM_MODE_SWITCH, KEYSYM_SHIFT_L, KEYSYM_SHIFT_R,
    dead_key_keysyms, keysym_to_character,
};
use crate::input::x11_link::{LinkEvent, XCursorImage, XLink, XkbPlacement};

/// The first number of the keyboard, the character keys'.
const FIRST: u8 = 8;
/// The numbers of the keys that carry no character.
const NAMED: std::ops::RangeInclusive<u8> = 64..=150;
/// AltGr's number on a PC keyboard, sent with it since a server may not know its keysym.
const ALTGR: u32 = 0xb8;
/// The keysyms of the keys that select a level: Shift's two, and AltGr's.
const SHIFTS: [u32; 2] = [KEYSYM_SHIFT_L, KEYSYM_SHIFT_R];
const ALTGRS: [u32; 2] = [KEYSYM_ISO_LEVEL3_SHIFT, KEYSYM_MODE_SWITCH];
/// Where the shim looks for the left arrow on a keyboard whose spare numbers it may bind one
/// character after another to, in place of keeping to the few that every X client reads.
const LEFT_ARROW: u8 = 113;
/// The keysym a named number not in use shows, so that the shim takes it for no spare.
const UNUSED: u32 = 1;

/// The keysyms of the modifiers and locks.
const MODIFIERS: [u32; 15] = [
    0xffe1, 0xffe2, 0xffe3, 0xffe4, 0xffe5, 0xffe7, 0xffe8, 0xffe9, 0xffea, 0xffeb, 0xffec, 0xffed,
    0xffee, 0xfe03, 0xff7e,
];

/// The accents that are characters by themselves, in the order of their dead keys from
/// `dead_grave` on.
const ACCENTS: &str = "`´^~¯˘˙¨˚˝ˇ¸˛";
const DEAD_GRAVE: u32 = 0xfe50;

/// A key that is down, as it was pressed and is let go: the server may say in between that it takes
/// numbers.
struct Down {
    keysym: u32,
    /// Its number on a PC keyboard, where the server took one.
    number: Option<u32>,
    /// It went out as a dead key and another, both let go already.
    spelled: bool,
}

/// The keyboard: what each number stands for, and what is down.
struct Keys {
    /// The keys that carry characters, from [`FIRST`] on.
    characters: Vec<Key>,
    /// The keys that carry no character, by number.
    named: HashMap<u8, u32>,
    /// The characters bound to spare numbers.
    bound: HashMap<u8, u32>,
    /// The numbers down.
    down: HashMap<u8, Down>,
    /// The named numbers from the one pressed longest ago.
    used: Vec<u8>,
}

impl Keys {
    fn new(mut characters: Vec<Key>) -> Self {
        characters.truncate(usize::from(*NAMED.start() - FIRST));
        let mut keys = Self {
            characters,
            named: HashMap::from([(LEFT_ARROW, KEYSYM_LEFT_ARROW)]),
            bound: HashMap::new(),
            down: HashMap::new(),
            used: Vec::new(),
        };
        for keysym in MODIFIERS {
            keys.number(keysym);
        }
        keys
    }

    /// The number of a key that carries no character, given one now if it has none. With none
    /// left, the key pressed longest ago gives up its own, the modifiers and the held ones aside.
    fn number(&mut self, keysym: u32) -> u8 {
        if let Some((number, _)) = self.named.iter().find(|(_, named)| **named == keysym) {
            return *number;
        }
        let free = NAMED.clone().find(|n| !self.named.contains_key(n));
        let number = free.or_else(|| {
            let at = self
                .used
                .iter()
                .position(|n| !self.down.contains_key(n) && !MODIFIERS.contains(&self.named[n]))?;
            Some(self.used.remove(at))
        });
        let Some(number) = number else { return 0 };
        self.named.insert(number, keysym);
        if number != LEFT_ARROW {
            self.used.push(number);
        }
        number
    }

    /// The key of `number`, where it is one that carries characters.
    fn character(&self, number: u8) -> Option<&Key> {
        self.characters.get(usize::from(number.wrapping_sub(FIRST)))
    }

    /// The key that has `keysym`, by its place, and the level: `held` where a key has it there,
    /// else the lowest.
    fn place(&self, keysym: u32, held: usize) -> Option<(usize, usize)> {
        [held, 0, 1, 2, 3].into_iter().find_map(|level| {
            let has = |key: &Key| key.levels[level] == keysym;
            Some((self.characters.iter().position(has)?, level))
        })
    }

    /// What types a character the machine's layout has no key for: a dead key and a letter, each
    /// pressed and let go with the Shift and AltGr of its level, as keysyms with their numbers.
    /// Those held go up for it, and down again after.
    ///
    /// An accent alone is its dead key and the space bar. A page types it ahead of the letter and
    /// takes it back, so it has to be one character there, though a Linux system makes ´ an
    /// apostrophe.
    fn spelled(&self, keysym: u32) -> Option<Vec<(u32, bool, Option<u32>)>> {
        let numbered = |keysym| {
            let (at, level) = self.place(keysym, 0)?;
            Some((self.characters[at].number?, level))
        };
        let character = keysym_to_character(keysym)?;
        let parts = match ACCENTS.chars().position(|accent| accent == character) {
            Some(at) => [DEAD_GRAVE + at as u32, u32::from(b' ')],
            None => dead_key_keysyms(character, |k| numbered(k).is_some())?,
        };
        let held = self
            .down
            .values()
            .filter(|k| SHIFTS.contains(&k.keysym) || ALTGRS.contains(&k.keysym));
        let held: Vec<_> = held.map(|k| (k.keysym, k.number)).collect();
        let mut events: Vec<_> = held
            .iter()
            .map(|(k, number)| (*k, false, *number))
            .collect();
        for part in parts {
            let (number, level) = numbered(part)?;
            let mut chord = Vec::new();
            if level & 1 != 0 {
                chord.push((KEYSYM_SHIFT_L, None));
            }
            if level & 2 != 0 {
                chord.push((KEYSYM_ISO_LEVEL3_SHIFT, Some(ALTGR)));
            }
            chord.push((part, Some(number)));
            events.extend(chord.iter().map(|(k, number)| (*k, true, *number)));
            events.extend(chord.iter().rev().map(|(k, number)| (*k, false, *number)));
        }
        events.extend(held.iter().map(|(k, number)| (*k, true, *number)));
        Some(events)
    }

    /// The keysyms of `number` alone, with Shift, with AltGr, and with both.
    fn row(&self, number: u8) -> [u32; 4] {
        if let Some(key) = self.character(number) {
            return key.levels;
        }
        if NAMED.contains(&number) {
            return [self.named.get(&number).copied().unwrap_or(UNUSED); 4];
        }
        // One of the numbers a shorter keyboard leaves is no spare either.
        let none = if number < *NAMED.start() { UNUSED } else { 0 };
        [self.bound.get(&number).copied().unwrap_or(none); 4]
    }

    /// The level of a key that Shift and AltGr now select.
    fn level(&self) -> usize {
        let down = |keysyms: [u32; 2]| self.down.values().any(|k| keysyms.contains(&k.keysym));
        usize::from(down(SHIFTS)) + 2 * usize::from(down(ALTGRS))
    }

    /// The number of a key on a PC keyboard, where the machine's layout is known.
    fn pc_number(&self, number: u8, keysym: u32) -> Option<u32> {
        if let Some(key) = self.character(number) {
            return key.number;
        }
        let known = self.characters.iter().any(|key| key.number.is_some());
        (known && ALTGRS.contains(&keysym)).then_some(ALTGR)
    }
}

/// Where the pointer is on the machine's screen, and the buttons down, as a VNC server counts
/// them.
#[derive(Default)]
struct Pointer {
    x: i32,
    y: i32,
    buttons: u8,
}

/// The input of the machine the session shows.
pub struct RemoteLink {
    machine: Arc<Machine>,
    keys: Mutex<Keys>,
    pointer: Mutex<Pointer>,
    closed: AtomicBool,
}

/// Whether a keysym names a key rather than a character.
fn is_named(keysym: u32) -> bool {
    matches!(keysym, 0xfd00..=0xffff | 0x1000_0000..=0x1fff_ffff)
}

impl RemoteLink {
    pub fn new(machine: Arc<Machine>) -> Self {
        Self::with_layout(machine, "us")
    }

    /// The input of `machine`, whose keyboard has the XKB layout `layout`.
    pub fn with_layout(machine: Arc<Machine>, layout: &str) -> Self {
        Self {
            machine,
            keys: Mutex::new(Keys::new(layout::keys(layout))),
            pointer: Mutex::default(),
            closed: AtomicBool::new(false),
        }
    }

    /// The pointer, where the machine moved it itself if that was the last move.
    fn pointer(&self) -> MutexGuard<'_, Pointer> {
        let mut pointer = self.pointer.lock();
        if let Some((x, y)) = self.machine.moved_pointer() {
            (pointer.x, pointer.y) = (x, y);
        }
        pointer
    }

    /// Say where the pointer is and what it holds.
    fn point(&self, pointer: &mut Pointer) {
        let Some(remote) = self.machine.remote() else {
            return;
        };
        let (width, height) = remote.size().unwrap_or((u16::MAX, u16::MAX));
        pointer.x = pointer.x.clamp(0, i32::from(width.max(1)) - 1);
        pointer.y = pointer.y.clamp(0, i32::from(height.max(1)) - 1);
        remote.pointer(pointer.x as u16, pointer.y as u16, pointer.buttons);
    }
}

impl XLink for RemoteLink {
    fn keycode_range(&self) -> (u8, u8) {
        (FIRST, u8::MAX)
    }

    fn keysym_to_keycode(&self, keysym: u32) -> u8 {
        let mut keys = self.keys.lock();
        if let Some((at, _)) = keys.place(keysym, keys.level()) {
            return FIRST + at as u8;
        }
        if is_named(keysym) {
            return keys.number(keysym);
        }
        keys.bound
            .iter()
            .find(|(_, bound)| **bound == keysym)
            .map_or(0, |(number, _)| *number)
    }

    fn keycode_to_keysym(&self, keycode: u8, level: usize) -> u32 {
        self.keys
            .lock()
            .row(keycode)
            .get(level)
            .copied()
            .unwrap_or(0)
    }

    fn keyboard_mapping(&self, first: u8, count: u8) -> Result<Vec<Vec<u32>>, String> {
        let keys = self.keys.lock();
        let last = first.saturating_add(count.saturating_sub(1));
        let row = |number| {
            let mut row = keys.row(number).to_vec();
            // The shim takes a row of one character alone for a bind of its own.
            if keys.character(number).is_some() {
                row.push(UNUSED);
            }
            row
        };
        Ok((first..=last).map(row).collect())
    }

    fn modifier_mapping(&self) -> Result<Vec<u8>, String> {
        let mut keys = self.keys.lock();
        let numbers: BTreeSet<u8> = MODIFIERS.iter().map(|m| keys.number(*m)).collect();
        Ok(numbers.into_iter().collect())
    }

    fn change_keyboard_mapping(&self, first: u8, rows: &[Vec<u32>]) -> Result<(), String> {
        let mut keys = self.keys.lock();
        for (number, row) in (first..=u8::MAX).zip(rows) {
            keys.bound.insert(number, row.first().copied().unwrap_or(0));
        }
        Ok(())
    }

    fn refresh_keyboard_mapping(&self, _first: u8, _count: u8) -> Result<(), String> {
        Ok(())
    }

    /// Press or release a key. A release is of the keysym that was pressed, Shift gone up
    /// meanwhile or not; one of a key not held here is of a key another session may have left
    /// down, and goes out as well.
    fn fake_key(&self, keycode: u8, down: bool) {
        let mut keys = self.keys.lock();
        let remote = self.machine.remote();
        let numbers = remote.as_ref().is_some_and(|r| r.takes_key_numbers());
        let keysym = keys.row(keycode)[keys.level()];
        let number = keys.pc_number(keycode, keysym).filter(|_| numbers);
        let mut events = vec![(keysym, down, number)];
        if down {
            let parts =
                (numbers && keys.bound.contains_key(&keycode)).then(|| keys.spelled(keysym));
            let parts = parts.flatten();
            let spelled = parts.is_some();
            events = parts.unwrap_or(events);
            let pressed = Down {
                keysym,
                number,
                spelled,
            };
            keys.down.insert(keycode, pressed);
            if let Some(at) = keys.used.iter().position(|n| *n == keycode) {
                let number = keys.used.remove(at);
                keys.used.push(number);
            }
        } else if let Some(held) = keys.down.remove(&keycode) {
            events = if held.spelled {
                Vec::new()
            } else {
                vec![(held.keysym, false, held.number)]
            };
        }
        let Some(remote) = remote else { return };
        for (keysym, down, number) in events {
            if keysym > UNUSED {
                remote.key(keysym, down, number);
            }
        }
    }

    fn fake_motion(&self, x: i16, y: i16, relative: bool) {
        let mut pointer = self.pointer();
        let (x, y) = (i32::from(x), i32::from(y));
        (pointer.x, pointer.y) = if relative {
            (pointer.x + x, pointer.y + y)
        } else {
            (x, y)
        };
        self.point(&mut pointer);
    }

    /// Press or release an X button, whose first seven a VNC server counts alike.
    fn fake_button(&self, button: u8, down: bool) {
        if !(1..=7).contains(&button) {
            return;
        }
        let bit = 1 << (button - 1);
        let mut pointer = self.pointer();
        if down {
            pointer.buttons |= bit;
        } else {
            pointer.buttons &= !bit;
        }
        self.point(&mut pointer);
    }

    /// Each event went out as it was made.
    fn flush(&self) {}

    fn sync(&self) -> Result<(), String> {
        Ok(())
    }

    fn shifts_bound_capitals(&self) -> bool {
        true
    }

    fn has_xkb(&self) -> bool {
        false
    }

    fn xkb_placement(&self) -> Result<HashMap<u32, XkbPlacement>, String> {
        Err("a VNC server says nothing of its layout".into())
    }

    fn xkb_locked_group(&self) -> Result<u8, String> {
        Err("a VNC server says nothing of its layout".into())
    }

    fn xkb_lock_group(&self, _group: u8) {}

    /// Where the pointer was moved last. A VNC server does not say what is locked.
    fn query_pointer(&self) -> Result<(i16, i16, u16), String> {
        let pointer = self.pointer();
        let within = |v: i32| v.clamp(0, i32::from(i16::MAX)) as i16;
        Ok((within(pointer.x), within(pointer.y), 0))
    }

    fn cursor_image(&self) -> Result<XCursorImage, String> {
        Err("a VNC server's pointer comes with its picture".into())
    }

    fn screen_dpi(&self) -> Option<f64> {
        None
    }

    fn autorepeat(&self) -> Option<(u16, u16)> {
        None
    }

    fn reads_kernel_input(&self) -> bool {
        false
    }

    fn wait_event(&self) -> Option<LinkEvent> {
        None
    }

    fn broken(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}
