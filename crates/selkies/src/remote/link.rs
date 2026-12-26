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
//! The pointer is told by where it is and which buttons are down, never by a distance, so the link
//! keeps both.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use super::Machine;
use crate::input::keysyms::{KEYSYM_LEFT_ARROW, KEYSYM_SHIFT_L, KEYSYM_SHIFT_R};
use crate::input::x11_link::{LinkEvent, XCursorImage, XLink, XkbPlacement};

/// The characters of the US layout by key: each without Shift, then with it.
const PLAIN: &[u8] = b" `1234567890-=qwertyuiop[]\\asdfghjkl;'zxcvbnm,./";
const SHIFTED: &[u8] = b" ~!@#$%^&*()_+QWERTYUIOP{}|ASDFGHJKL:\"ZXCVBNM<>?";

/// The first number of the keyboard, the character keys'.
const FIRST: u8 = 8;
/// The numbers of the keys that carry no character.
const NAMED: std::ops::RangeInclusive<u8> = 56..=150;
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

/// The keyboard: what each number stands for, and what is down.
struct Keys {
    /// The keys that carry no character, by number.
    named: HashMap<u8, u32>,
    /// The characters bound to spare numbers.
    bound: HashMap<u8, u32>,
    /// The numbers down, with the keysym each was pressed as.
    down: HashMap<u8, u32>,
    /// The named numbers from the one pressed longest ago.
    used: Vec<u8>,
}

impl Keys {
    fn new() -> Self {
        let mut keys = Self {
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

    /// The keysyms of `number` without Shift and with it.
    fn row(&self, number: u8) -> [u32; 2] {
        let character = usize::from(number.wrapping_sub(FIRST));
        if let (Some(plain), Some(shifted)) = (PLAIN.get(character), SHIFTED.get(character)) {
            return [u32::from(*plain), u32::from(*shifted)];
        }
        if NAMED.contains(&number) {
            return [self.named.get(&number).copied().unwrap_or(UNUSED); 2];
        }
        [self.bound.get(&number).copied().unwrap_or(0); 2]
    }

    fn shifted(&self) -> bool {
        self.down
            .values()
            .any(|keysym| [KEYSYM_SHIFT_L, KEYSYM_SHIFT_R].contains(keysym))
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
        Self {
            machine,
            keys: Mutex::new(Keys::new()),
            pointer: Mutex::default(),
            closed: AtomicBool::new(false),
        }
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
        if let Ok(character) = u8::try_from(keysym)
            && let Some(at) = PLAIN
                .iter()
                .position(|c| *c == character)
                .or_else(|| SHIFTED.iter().position(|c| *c == character))
        {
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
        Ok((first..=last).map(|n| keys.row(n).to_vec()).collect())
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
        let level = usize::from(keys.shifted());
        let keysym = if down {
            let keysym = keys.row(keycode)[level];
            keys.down.insert(keycode, keysym);
            if let Some(at) = keys.used.iter().position(|n| *n == keycode) {
                let number = keys.used.remove(at);
                keys.used.push(number);
            }
            keysym
        } else {
            let held = keys.down.remove(&keycode);
            held.unwrap_or_else(|| keys.row(keycode)[level])
        };
        if keysym > UNUSED
            && let Some(remote) = self.machine.remote()
        {
            remote.key(keysym, down, None);
        }
    }

    fn fake_motion(&self, x: i16, y: i16, relative: bool) {
        let mut pointer = self.pointer.lock();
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
        let mut pointer = self.pointer.lock();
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

    /// Where this link put the pointer: a VNC server does not say where it is, nor what is locked.
    fn query_pointer(&self) -> Result<(i16, i16, u16), String> {
        let pointer = self.pointer.lock();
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
