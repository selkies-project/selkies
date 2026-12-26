/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which slots have a controller plugged in on Windows, and in which order they get one.
//!
//! Windows gives XInput's four places to controllers as they come, the lowest free one to each, and
//! a game that takes the first controller takes the first place. So a slot has a controller only
//! while a client has a gamepad for it, which leaves the other places to controllers of the
//! machine's own, and one thread plugs them all in, one after another: where the driver ended them
//! all, as when the machine sleeps, they come back in the order of the slots. A controller that is
//! there is never unplugged for another slot's sake, so whoever stays keeps its place.
//!
//! Windows sets each new controller up in its own time, on a machine that never had one for up to
//! seconds, and gives the places in the order they are ready. So the next is plugged in only once
//! Windows shows the one before, or has not for [`ARRIVAL`].
//!
//! [`Places`] decides and [`Desk`] carries it out through a [`Maker`]. Nothing here calls Windows,
//! so both are tested on every platform.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::GAMEPAD_SLOTS;

/// How long a slot keeps its controller after its client left. A page that is loaded again is back
/// in seconds, but a browser shows it no gamepad before the user presses something; a game that
/// lost its controller in between would stop, or go on without it.
const GRACE: Duration = Duration::from_secs(15);
/// How long after the driver ended a controller the first is plugged in again, by when all it ended
/// are known, and how long after each try that failed.
const AGAIN: Duration = Duration::from_secs(3);
/// How often the driver may refuse a slot its controller before the slots after it go first.
const PATIENCE: u32 = 3;
/// How long Windows may take to show a controller that was plugged in before the next one is, and
/// how often it is looked for meanwhile.
const ARRIVAL: Duration = Duration::from_secs(3);
const LOOK: Duration = Duration::from_millis(10);
/// When a controller is given its state again after it was plugged in, each counted from there, and
/// from anew once Windows shows it. Windows takes a moment to read a new controller, and what it
/// was given before is lost: a button held all along would be at rest until the client next moves
/// something.
const TOLD_AGAIN: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(1000)];

/// The controllers a slot can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Xbox,
    DualShock4,
}

/// The device interface by which a controller is seen to be there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sign {
    /// That of the controllers XInput has.
    XInput,
    /// That of every HID device, on one with this in its path, which is compared in lower case.
    Hid(&'static str),
}

impl Sign {
    /// The one of a `kind`. Our `own` driver makes HID devices only, and an Xbox one of those gets
    /// to XInput by a `filter` of Windows', which Windows Server lacks. With the filter the HID
    /// interface comes too early: a Windows that never had the controller takes it away once more
    /// to put the filter on it.
    pub(super) fn of(kind: Kind, own: bool, filter: bool) -> Self {
        match kind {
            Kind::Xbox if own && !filter => Self::Hid("vid_045e&pid_0b12"),
            Kind::Xbox => Self::XInput,
            Kind::DualShock4 => Self::Hid("vid_054c"),
        }
    }
}

/// Why a controller was not made.
#[derive(Debug)]
pub(super) struct Refusal {
    /// The driver is not there, for any slot; else it refused this one.
    pub(super) away: bool,
    pub(super) why: String,
}

impl Refusal {
    pub(super) fn away(why: impl Into<String>) -> Self {
        let why = why.into();
        Self { away: true, why }
    }
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self { away: false, why }
    }
}

/// What makes the controllers and has them.
pub(super) trait Maker: Send + 'static {
    /// Plug a controller in for `slot`, which has none. `lost` is told where the driver ends it.
    fn plug(&self, slot: usize, kind: Kind, lost: Lost) -> Result<(), Refusal>;
    /// Take the controller of `slot` away.
    fn unplug(&self, slot: usize);
    /// Whether Windows shows the controller of `slot`, plugged in a moment ago, to programs.
    fn shown(&self, slot: usize) -> bool;
    /// Give the controller of `slot` the state its client holds, once more.
    fn tell(&self, slot: usize);
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    /// The controller the slot is to have.
    wanted: Option<Kind>,
    /// When it is to have none any more, its client having left.
    until: Option<Instant>,
    /// The controller it has, or is being given.
    there: Option<Kind>,
    /// The driver ended that one.
    lost: bool,
    /// When it was plugged in or Windows showed it, and how often it was given its state again
    /// since.
    since: Option<Instant>,
    told: usize,
    /// How often in a row the driver refused it one, and when it is asked again.
    refusals: u32,
    again: Option<Instant>,
}

/// What is to be done next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Plug(usize, Kind),
    Unplug(usize),
    /// See whether Windows shows it.
    Look(usize),
    Tell(usize),
    /// Nothing until then, or until something changes.
    Wait(Option<Instant>),
}

/// A controller that was plugged in and that Windows does not show yet.
#[derive(Clone, Copy, Debug)]
struct Arrival {
    slot: usize,
    /// When it is looked for next, and when it is waited for no more.
    look: Instant,
    until: Instant,
}

/// The slots, and what is to be done about them.
#[derive(Debug, Default)]
struct Places {
    slots: [Slot; GAMEPAD_SLOTS],
    /// The driver was not there at the last word of it.
    away: bool,
    /// No slot is given a controller before then, the driver having been away a moment ago.
    not_before: Option<Instant>,
    /// The controller the next one waits for.
    arrival: Option<Arrival>,
}

impl Slot {
    /// When its controller is to be given the state again next.
    fn tell_at(&self) -> Option<Instant> {
        Some(self.since? + *TOLD_AGAIN.get(self.told)?)
    }
}

impl Places {
    /// A client has a gamepad for `slot`, which is to be a `kind`.
    fn enter(&mut self, slot: usize, kind: Kind) {
        let slot = &mut self.slots[slot];
        if slot.wanted.is_none() {
            (slot.refusals, slot.again) = (0, None);
        }
        (slot.wanted, slot.until) = (Some(kind), None);
    }

    /// The client of `slot` left. The controller stays a while, if there is one.
    fn leave(&mut self, slot: usize, now: Instant) {
        let slot = &mut self.slots[slot];
        if slot.there.is_none() || slot.lost {
            (slot.wanted, slot.until) = (None, None);
        } else if slot.wanted.is_some() {
            slot.until.get_or_insert(now + GRACE);
        }
    }

    /// The driver ended the controller of `slot`. One whose client left does not come back.
    #[cfg_attr(
        not(any(test, feature = "gamepad-driver")),
        expect(dead_code, reason = "ViGEmBus says nothing of a controller it ended")
    )]
    fn lost(&mut self, slot: usize, now: Instant) {
        let slot = &mut self.slots[slot];
        slot.lost = true;
        if slot.until.take().is_some() {
            slot.wanted = None;
        }
        self.away = true;
        self.ask_anew(now);
    }

    /// The driver was gone. The one that comes is asked for each slot anew, in a while: what the one
    /// before refused says nothing of it.
    fn ask_anew(&mut self, now: Instant) {
        for slot in &mut self.slots {
            (slot.refusals, slot.again) = (0, None);
        }
        self.not_before = Some(now + AGAIN);
    }

    /// What is to be done now. Where that is to plug a controller in, the slot counts as having it.
    fn next(&mut self, now: Instant) -> Step {
        for slot in &mut self.slots {
            if slot.until.is_some_and(|until| until <= now) {
                (slot.wanted, slot.until) = (None, None);
            }
        }
        // What goes goes first: Windows starts no driver again while a handle of it is open.
        let goes = |slot: &Slot| slot.there.is_some() && (slot.lost || slot.there != slot.wanted);
        if let Some(slot) = self.slots.iter().position(goes) {
            return Step::Unplug(slot);
        }
        let due = |slot: &Slot| slot.tell_at().is_some_and(|at| at <= now);
        if let Some(index) = self.slots.iter().position(due) {
            self.slots[index].told += 1;
            return Step::Tell(index);
        }
        if let Some(arrival) = self.arrival.as_mut().filter(|arrival| arrival.look <= now) {
            arrival.look = now + LOOK;
            return Step::Look(arrival.slot);
        }
        let times = self
            .slots
            .iter()
            .flat_map(|slot| [slot.until, slot.tell_at()]);
        let look = self.arrival.map(|arrival| arrival.look);
        let mut wake = times.flatten().chain(look).min();
        if look.is_some() {
            return Step::Wait(wake);
        }
        let mut wait = |until: Instant| wake = Some(wake.map_or(until, |wake| wake.min(until)));
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let (Some(kind), None) = (slot.wanted, slot.there) else {
                continue;
            };
            if let Some(until) = self.not_before.filter(|until| *until > now) {
                wait(until);
                break;
            }
            if let Some(again) = slot.again.filter(|again| *again > now) {
                wait(again);
                if slot.refusals < PATIENCE {
                    break;
                }
                continue;
            }
            slot.there = Some(kind);
            return Step::Plug(index, kind);
        }
        Step::Wait(wake)
    }

    /// The slot [`Self::next`] named has its controller, which Windows is still to show.
    fn plugged(&mut self, slot: usize, now: Instant) {
        self.away = false;
        self.arrival = Some(Arrival {
            slot,
            look: now,
            until: now + ARRIVAL,
        });
        let slot = &mut self.slots[slot];
        (slot.refusals, slot.again) = (0, None);
        (slot.since, slot.told) = (Some(now), 0);
    }

    /// Windows shows the controller that was looked for, or not yet; whether it is waited for no
    /// more without having come.
    fn looked(&mut self, shown: bool, now: Instant) -> bool {
        let over = |arrival: &mut Arrival| shown || arrival.until <= now;
        let Some(arrival) = self.arrival.take_if(over) else {
            return false;
        };
        if shown {
            let slot = &mut self.slots[arrival.slot];
            (slot.since, slot.told) = (Some(now), 0);
        }
        !shown
    }

    /// It got none; whether that is the first word of it, which is worth a line of the log.
    fn refused(&mut self, slot: usize, away: bool, now: Instant) -> bool {
        let known = std::mem::replace(&mut self.away, away);
        let one = &mut self.slots[slot];
        one.there = None;
        if one.until.take().is_some() {
            one.wanted = None;
        }
        if away {
            self.ask_anew(now);
            return !known;
        }
        one.refusals = one.refusals.saturating_add(1);
        one.again = Some(now + AGAIN);
        one.refusals == 1
    }

    /// The controller of `slot` is gone.
    fn unplugged(&mut self, slot: usize) {
        self.arrival.take_if(|arrival| arrival.slot == slot);
        let slot = &mut self.slots[slot];
        (slot.there, slot.lost, slot.since) = (None, false, None);
    }
}

#[derive(Default)]
struct Table {
    places: Places,
    ended: bool,
}

/// What the desk's thread and those who tell it something have in common. The lock is held for a
/// decision, never while the driver is asked.
#[derive(Default)]
struct Shared {
    table: Mutex<Table>,
    changed: Condvar,
}

impl Shared {
    fn tell(&self, change: impl FnOnce(&mut Table)) {
        change(&mut self.table.lock());
        self.changed.notify_all();
    }

    /// Plug in and out through `maker` until the end, which takes every controller away.
    fn serve(self: &Arc<Self>, maker: &impl Maker) {
        let mut table = self.table.lock();
        while !table.ended {
            match table.places.next(Instant::now()) {
                Step::Wait(None) => self.changed.wait(&mut table),
                Step::Wait(Some(until)) => {
                    self.changed.wait_until(&mut table, until);
                }
                Step::Unplug(slot) => {
                    drop(table);
                    maker.unplug(slot);
                    log::info!(target: "gamepad", "slot {slot}: the controller is unplugged");
                    table = self.table.lock();
                    table.places.unplugged(slot);
                }
                Step::Look(slot) => {
                    drop(table);
                    let shown = maker.shown(slot);
                    table = self.table.lock();
                    if table.places.looked(shown, Instant::now()) {
                        log::info!(target: "gamepad", "slot {slot}: Windows does not show the controller yet; the next one waits no longer");
                    }
                }
                Step::Tell(slot) => {
                    drop(table);
                    maker.tell(slot);
                    table = self.table.lock();
                }
                Step::Plug(slot, kind) => {
                    drop(table);
                    let lost = Lost {
                        shared: self.clone(),
                        slot,
                    };
                    let made = maker.plug(slot, kind, lost);
                    table = self.table.lock();
                    match made {
                        Ok(()) => {
                            log::info!(target: "gamepad", "slot {slot}: a controller is plugged in ({kind:?})");
                            table.places.plugged(slot, Instant::now());
                        }
                        Err(refusal) => {
                            let first = table.places.refused(slot, refusal.away, Instant::now());
                            let level = if first {
                                log::Level::Warn
                            } else {
                                log::Level::Debug
                            };
                            log::log!(target: "gamepad", level, "slot {slot}: virtual gamepad unavailable, tried again: {}", refusal.why);
                        }
                    }
                }
            }
        }
        let there = table.places.slots.map(|slot| slot.there.is_some());
        drop(table);
        for (slot, _) in there.iter().enumerate().filter(|(_, there)| **there) {
            maker.unplug(slot);
        }
    }
}

/// Tells the desk that the driver ended a controller.
#[cfg_attr(
    not(any(test, feature = "gamepad-driver")),
    expect(dead_code, reason = "ViGEmBus says nothing of a controller it ended")
)]
pub(super) struct Lost {
    shared: Arc<Shared>,
    slot: usize,
}

impl Lost {
    #[cfg_attr(
        not(any(test, feature = "gamepad-driver")),
        expect(dead_code, reason = "ViGEmBus says nothing of a controller it ended")
    )]
    pub(super) fn tell(&self) {
        self.shared
            .tell(|table| table.places.lost(self.slot, Instant::now()));
    }
}

/// Plugs the slots' controllers in and out, on a thread of its own.
#[derive(Default)]
pub(super) struct Desk {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Desk {
    /// Begin, with the controllers `maker` makes, unless it has begun.
    pub(super) fn start(&self, maker: impl Maker) -> std::io::Result<()> {
        let mut thread = self.thread.lock();
        if thread.is_none() {
            let shared = self.shared.clone();
            *thread = Some(
                std::thread::Builder::new()
                    .name("gamepad-places".to_string())
                    .spawn(move || shared.serve(&maker))?,
            );
        }
        Ok(())
    }

    /// A client has a gamepad for `slot`, which is to be a `kind`.
    pub(super) fn enter(&self, slot: usize, kind: Kind) {
        self.shared.tell(|table| table.places.enter(slot, kind));
    }

    /// The client of `slot` left.
    pub(super) fn leave(&self, slot: usize) {
        self.shared
            .tell(|table| table.places.leave(slot, Instant::now()));
    }

    /// Take every controller away at once and end; waits for no more than a request under way.
    pub(super) fn end(&self) {
        self.shared.tell(|table| table.ended = true);
        let thread = self.thread.lock().take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.shared.tell(|table| table.ended = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    /// A driver that takes and refuses as it is told, and time that passes as it is told.
    struct Stage {
        places: Places,
        now: Instant,
        away: bool,
        refused: BTreeSet<usize>,
        /// XInput's places: the lowest free one goes to each Xbox controller that comes.
        xinput: [Option<usize>; 4],
        done: Vec<Step>,
        /// Which slot was given its state again, and how long after the start.
        told: Vec<(usize, Instant)>,
        /// How long Windows takes to show the controller of each slot; it gives it a place in
        /// XInput then.
        setup: [Duration; GAMEPAD_SLOTS],
        coming: Vec<(usize, Instant)>,
    }

    impl Stage {
        fn new() -> Self {
            Self {
                places: Places::default(),
                now: Instant::now(),
                away: false,
                refused: BTreeSet::new(),
                xinput: [None; 4],
                done: Vec::new(),
                told: Vec::new(),
                setup: [Duration::ZERO; GAMEPAD_SLOTS],
                coming: Vec::new(),
            }
        }

        fn with(slots: &[usize]) -> Self {
            let mut stage = Self::new();
            for slot in slots {
                stage.places.enter(*slot, Kind::Xbox);
            }
            stage.settle();
            stage
        }

        /// Do all there is to do now; when there is more.
        fn settle(&mut self) -> Option<Instant> {
            loop {
                let step = self.places.next(self.now);
                match step {
                    Step::Wait(until) => return until,
                    Step::Tell(slot) => {
                        self.told.push((slot, self.now));
                        continue;
                    }
                    Step::Unplug(slot) => {
                        for place in &mut self.xinput {
                            place.take_if(|of| *of == slot);
                        }
                        self.coming.retain(|(of, _)| *of != slot);
                        self.places.unplugged(slot);
                    }
                    Step::Plug(slot, _) if self.away || self.refused.contains(&slot) => {
                        self.places.refused(slot, self.away, self.now);
                    }
                    Step::Plug(slot, kind) => {
                        if kind == Kind::Xbox {
                            self.coming.push((slot, self.now + self.setup[slot]));
                        }
                        self.places.plugged(slot, self.now);
                        self.arrive();
                    }
                    Step::Look(slot) => {
                        self.arrive();
                        let shown = self.coming.iter().all(|(of, _)| *of != slot);
                        self.places.looked(shown, self.now);
                        continue;
                    }
                }
                self.done.push(step);
            }
        }

        /// Give each controller that is set up by now its place, in the order they are.
        fn arrive(&mut self) {
            self.coming.sort_by_key(|(_, at)| *at);
            while let Some((slot, _)) = self.coming.first().filter(|(_, at)| *at <= self.now) {
                let free = self.xinput.iter_mut().find(|place| place.is_none());
                *free.unwrap() = Some(*slot);
                self.coming.remove(0);
            }
        }

        /// Let `time` pass, doing what falls due when it does.
        fn pass(&mut self, time: Duration) {
            let end = self.now + time;
            while let Some(due) = self.settle().filter(|due| *due <= end) {
                assert!(due > self.now, "it waits rather than spins");
                self.now = due;
            }
            self.now = end;
            self.arrive();
        }

        fn lose(&mut self, slots: &[usize]) {
            for slot in slots {
                self.places.lost(*slot, self.now);
                self.settle();
            }
        }
    }

    #[test]
    fn an_xbox_controller_is_a_hid_device_only_where_nothing_makes_it_xinputs() {
        for own in [false, true] {
            for filter in [false, true] {
                let xbox = Sign::of(Kind::Xbox, own, filter);
                let hid = matches!(xbox, Sign::Hid(_));
                assert_eq!(hid, own && !filter, "own {own}, filter {filter}");
                let shock = Sign::of(Kind::DualShock4, own, filter);
                assert_eq!(shock, Sign::Hid("vid_054c"), "XInput never has it");
            }
        }
    }

    #[cfg(feature = "gamepad-driver")]
    #[test]
    fn the_sign_of_a_hid_controller_is_in_the_name_our_driver_gives_it() {
        let kinds = [
            (Kind::Xbox, selkies_pads::Kind::Xbox),
            (Kind::DualShock4, selkies_pads::Kind::DualShock4),
        ];
        for (kind, ours) in kinds {
            let Sign::Hid(sign) = Sign::of(kind, true, false) else {
                panic!("{kind:?} is waited for by its HID interface");
            };
            let device = ours.device();
            let numbers = format!("vid_{:04x}&pid_{:04x}", device.vendor, device.product);
            assert!(numbers.starts_with(sign), "{numbers}");
            let first = device.hardware_ids.split(|unit| *unit == 0).next().unwrap();
            let first = String::from_utf16(first).unwrap().to_ascii_lowercase();
            assert!(first.contains(sign), "{first}");
        }
    }

    #[test]
    fn no_controller_is_there_before_a_client_and_each_client_gets_one() {
        let mut stage = Stage::with(&[]);
        assert_eq!((stage.settle(), stage.done.len()), (None, 0));
        stage.places.enter(2, Kind::Xbox);
        stage.pass(AGAIN);
        assert_eq!(stage.settle(), None);
        assert_eq!(stage.done, [Step::Plug(2, Kind::Xbox)]);
        stage.places.enter(2, Kind::Xbox);
        stage.settle();
        assert_eq!(stage.done.len(), 1, "announced again, it stays as it is");
    }

    #[test]
    fn controllers_the_driver_ended_come_back_in_the_order_of_the_slots() {
        for order in [[3, 1, 2, 0], [0, 1, 2, 3], [2, 0, 3, 1]] {
            let mut stage = Stage::with(&[0, 1, 2, 3]);
            stage.away = true;
            stage.lose(&order);
            assert_eq!(stage.xinput, [None; 4], "every handle goes at once");
            stage.pass(4 * AGAIN);
            stage.away = false;
            stage.pass(AGAIN);
            assert_eq!(stage.xinput, [0, 1, 2, 3].map(Some), "ended as {order:?}");
        }
    }

    /// The driver may be back before the last controller is known to be gone.
    #[test]
    fn a_driver_that_is_back_at_once_gets_none_until_all_it_ended_are_known() {
        let mut stage = Stage::with(&[0, 1, 2, 3]);
        stage.xinput = [None; 4];
        for slot in [3, 2, 1, 0] {
            stage.lose(&[slot]);
            stage.pass(AGAIN / 10);
        }
        stage.pass(AGAIN);
        assert_eq!(stage.xinput, [0, 1, 2, 3].map(Some));
    }

    #[test]
    fn a_slot_that_is_refused_holds_the_others_up_a_while_and_not_for_ever() {
        let mut stage = Stage::with(&[0, 1, 2]);
        stage.refused.insert(0);
        stage.lose(&[0, 1, 2]);
        stage.pass(AGAIN + AGAIN / 2);
        assert_eq!(stage.xinput, [None; 4], "the slots after it wait for it");
        stage.pass(PATIENCE * AGAIN);
        assert_eq!(stage.xinput, [Some(1), Some(2), None, None]);
        stage.refused.clear();
        stage.pass(AGAIN);
        assert_eq!(stage.xinput, [Some(1), Some(2), Some(0), None]);
    }

    /// The driver ends all four at once, their threads hear of it in any order, and slot 2 is
    /// refused every time.
    #[test]
    fn controllers_come_back_in_order_past_one_that_does_not() {
        let mut stage = Stage::with(&[0, 1, 2, 3]);
        stage.refused.insert(2);
        stage.lose(&[3, 2, 1, 0]);
        stage.pass((PATIENCE + 1) * AGAIN);
        assert_eq!(stage.xinput, [Some(0), Some(1), Some(3), None]);
    }

    #[test]
    fn a_new_controller_is_given_its_state_again_until_windows_reads_it() {
        let mut stage = Stage::with(&[0, 1]);
        let start = stage.now;
        stage.pass(AGAIN);
        let twice = |slot| TOLD_AGAIN.map(|after| (slot, start + after));
        let mut wanted = [twice(0), twice(1)].concat();
        wanted.sort_by_key(|(slot, at)| (*at, *slot));
        assert_eq!(stage.told, wanted);
        // One that comes back is new to Windows; one that left is told nothing more.
        stage.told.clear();
        stage.lose(&[0]);
        stage.pass(AGAIN);
        stage.lose(&[0]);
        stage.pass(AGAIN - AGAIN / 10);
        assert_eq!(stage.told, []);
        stage.pass(AGAIN);
        assert_eq!(stage.told.len(), 2, "{:?}", stage.told);
    }

    /// A Windows that never had a gamepad sets each up in its own time, the first the longest.
    #[test]
    fn controllers_new_to_windows_come_up_in_the_order_of_the_slots() {
        let mut stage = Stage::new();
        stage.setup = [690, 320, 540, 20].map(Duration::from_millis);
        for slot in [2, 0, 3, 1] {
            stage.places.enter(slot, Kind::Xbox);
        }
        stage.pass(AGAIN);
        assert_eq!(stage.xinput, [0, 1, 2, 3].map(Some));
        let last = stage.told.iter().filter(|(slot, _)| *slot == 3).count();
        assert_eq!(last, TOLD_AGAIN.len(), "the last is told as the first is");
    }

    /// What it was given before Windows had it is lost.
    #[test]
    fn a_controller_that_took_long_is_given_its_state_again_once_it_is_there() {
        let mut stage = Stage::new();
        stage.setup[0] = ARRIVAL - LOOK / 2;
        let start = stage.now;
        stage.places.enter(0, Kind::Xbox);
        stage.pass(2 * ARRIVAL);
        let after: Vec<_> = stage.told.iter().map(|(_, at)| *at - start).collect();
        let anew = TOLD_AGAIN.map(|after| ARRIVAL + after);
        assert_eq!(after, [TOLD_AGAIN, anew].concat());
        assert_eq!(stage.settle(), None, "nothing is left to wait for");
    }

    #[test]
    fn a_controller_windows_does_not_show_holds_the_next_up_a_while_only() {
        let mut stage = Stage::new();
        stage.setup[0] = 100 * ARRIVAL;
        stage.places.enter(0, Kind::Xbox);
        stage.places.enter(1, Kind::Xbox);
        stage.pass(ARRIVAL - LOOK);
        assert_eq!(stage.done, [Step::Plug(0, Kind::Xbox)]);
        stage.pass(2 * LOOK);
        assert_eq!(stage.xinput, [Some(1), None, None, None]);
        let of_it = |told: &[(usize, Instant)]| told.iter().filter(|(of, _)| *of == 0).count();
        assert_eq!(
            of_it(&stage.told),
            TOLD_AGAIN.len(),
            "told from the plug on"
        );
    }

    /// The one that is waited for goes, or the one that waits does.
    #[test]
    fn a_wait_for_a_controller_ends_with_either_slot() {
        let mut stage = Stage::new();
        stage.setup[0] = 100 * ARRIVAL;
        for slot in [0, 1, 2] {
            stage.places.enter(slot, Kind::Xbox);
        }
        stage.pass(5 * LOOK);
        stage.places.leave(1, stage.now);
        stage.places.enter(0, Kind::DualShock4);
        stage.settle();
        let plugged: Vec<_> = stage.done.iter().skip(1).collect();
        let shock = Step::Plug(0, Kind::DualShock4);
        let wanted = [Step::Unplug(0), shock, Step::Plug(2, Kind::Xbox)];
        assert_eq!(plugged, wanted.iter().collect::<Vec<_>>());
    }

    /// The one it was refused by has gone, and another has come.
    #[test]
    fn a_refusal_of_the_driver_before_is_no_turn() {
        let mut stage = Stage::new();
        stage.refused.insert(0);
        for slot in [0, 1, 2] {
            stage.places.enter(slot, Kind::Xbox);
        }
        stage.pass(PATIENCE * AGAIN);
        assert_eq!(stage.xinput, [Some(1), Some(2), None, None]);
        stage.lose(&[2, 1]);
        stage.refused.clear();
        stage.refused.insert(0);
        stage.pass(AGAIN + AGAIN / 2);
        assert_eq!(stage.xinput, [None; 4], "slot 0 goes first again");
        stage.refused.clear();
        stage.pass(AGAIN);
        assert_eq!(stage.xinput, [Some(0), Some(1), Some(2), None]);
    }

    #[test]
    fn a_slot_that_is_refused_once_is_still_the_first() {
        let mut stage = Stage::with(&[0, 1]);
        stage.refused.insert(0);
        stage.lose(&[1, 0]);
        stage.pass(AGAIN + AGAIN / 2);
        stage.refused.clear();
        stage.pass(AGAIN);
        assert_eq!(stage.xinput, [Some(0), Some(1), None, None]);
    }

    #[test]
    fn a_controller_goes_a_while_after_its_client_and_the_others_keep_their_places() {
        let mut stage = Stage::with(&[0, 1, 2]);
        stage.places.leave(1, stage.now);
        stage.pass(GRACE - AGAIN);
        assert_eq!(stage.xinput, [Some(0), Some(1), Some(2), None]);
        stage.pass(AGAIN);
        stage.settle();
        assert_eq!(stage.xinput, [Some(0), None, Some(2), None]);
        stage.places.enter(3, Kind::Xbox);
        stage.settle();
        assert_eq!(stage.xinput, [Some(0), Some(3), Some(2), None]);
        stage.pass(AGAIN);
        assert_eq!(stage.settle(), None, "nothing is left to wait for");
    }

    /// A page loaded again, a socket that broke, a gamepad exchanged for another at the page.
    #[test]
    fn a_client_that_is_back_in_time_finds_its_controller_as_it_was() {
        let mut stage = Stage::with(&[0, 1]);
        let before = stage.done.len();
        for _ in 0..3 {
            stage.places.leave(0, stage.now);
            stage.places.leave(0, stage.now);
            stage.pass(GRACE / 2);
            stage.places.enter(0, Kind::Xbox);
            stage.pass(GRACE / 2);
        }
        stage.pass(2 * GRACE);
        assert_eq!(stage.done.len(), before, "{:?}", stage.done);
    }

    #[test]
    fn a_client_that_left_is_not_waited_for_when_the_driver_is_back() {
        let mut stage = Stage::with(&[0, 1, 2]);
        stage.places.leave(0, stage.now);
        stage.lose(&[2, 1, 0]);
        stage.places.leave(1, stage.now);
        stage.pass(AGAIN);
        stage.settle();
        assert_eq!(stage.xinput, [Some(2), None, None, None]);
        stage.pass(AGAIN);
        assert_eq!(stage.settle(), None);
    }

    #[test]
    fn motion_exchanges_the_controller_of_its_slot_alone() {
        let mut stage = Stage::with(&[0, 1]);
        stage.done.clear();
        stage.places.enter(0, Kind::DualShock4);
        stage.settle();
        assert_eq!(
            stage.done,
            [Step::Unplug(0), Step::Plug(0, Kind::DualShock4)]
        );
        assert_eq!(stage.xinput, [None, Some(1), None, None]);
        stage.places.enter(0, Kind::Xbox);
        stage.settle();
        assert_eq!(stage.xinput, [Some(0), Some(1), None, None]);
        // Asked for and taken back before anything came of it.
        stage.done.clear();
        stage.places.enter(0, Kind::DualShock4);
        stage.places.enter(0, Kind::Xbox);
        stage.settle();
        assert_eq!(stage.done, []);
    }

    /// What a client or the driver says while a controller is being made counts once it is.
    #[test]
    fn a_change_while_a_controller_is_made_is_not_missed() {
        let mut places = Places::default();
        let now = Instant::now();
        let made = Step::Plug(0, Kind::Xbox);
        places.enter(0, Kind::Xbox);
        assert_eq!(places.next(now), made);
        places.leave(0, now);
        places.enter(0, Kind::Xbox);
        places.plugged(0, now);
        assert_eq!(places.next(now), Step::Look(0));
        assert!(!places.looked(true, now));
        let told = Step::Wait(Some(now + TOLD_AGAIN[0]));
        assert_eq!(places.next(now), told, "it is as it was");
        places.lost(0, now);
        assert_eq!(places.next(now), Step::Unplug(0));
        places.unplugged(0);
        assert_eq!(places.next(now), Step::Wait(Some(now + AGAIN)));
        assert_eq!(places.next(now + AGAIN), made);
        places.lost(0, now + AGAIN);
        places.plugged(0, now);
        assert_eq!(places.next(now + AGAIN), Step::Unplug(0));
    }

    #[test]
    fn each_failure_is_worth_one_line() {
        let mut places = Places::default();
        let now = Instant::now();
        assert!(places.refused(0, true, now), "the driver is away");
        assert!(!places.refused(0, true, now), "and still is");
        assert!(places.refused(0, false, now), "it is back and refuses");
        assert!(!places.refused(0, false, now), "and refuses again");
        assert!(places.refused(1, false, now), "another slot too");
    }

    /// What the desk's thread did, as a stand-in for the driver was asked to, which answers each
    /// request for a controller with what the test sends.
    struct StandIn {
        told: mpsc::Sender<(&'static str, usize, Option<Lost>)>,
        answers: mpsc::Receiver<Result<(), Refusal>>,
    }

    /// The slot whose controller Windows does not show there.
    const NEVER_SHOWN: usize = 3;

    impl Maker for StandIn {
        fn plug(&self, slot: usize, _kind: Kind, lost: Lost) -> Result<(), Refusal> {
            self.told.send(("plug", slot, Some(lost))).unwrap();
            self.answers.recv().unwrap()
        }

        fn unplug(&self, slot: usize) {
            self.told.send(("unplug", slot, None)).unwrap();
        }

        fn shown(&self, slot: usize) -> bool {
            slot != NEVER_SHOWN
        }

        fn tell(&self, _slot: usize) {}
    }

    #[test]
    fn the_desk_waits_for_the_driver_with_no_lock_and_ends_without_waiting() {
        let (told, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let desk = Desk::default();
        desk.start(StandIn { told, answers }).unwrap();
        let next = || asked.recv_timeout(Duration::from_secs(20)).unwrap();

        desk.enter(0, Kind::Xbox);
        let (what, slot, first) = next();
        assert_eq!((what, slot), ("plug", 0));
        // The driver has not answered yet, and nobody else is kept waiting.
        desk.enter(2, Kind::Xbox);
        desk.enter(1, Kind::Xbox);
        desk.leave(2);
        desk.enter(2, Kind::Xbox);
        answer.send(Ok(())).unwrap();
        for wanted in [1, 2] {
            let (what, slot, _) = next();
            assert_eq!((what, slot), ("plug", wanted));
            answer.send(Ok(())).unwrap();
        }
        // The driver goes and is away, which the desk would try again for in a few seconds.
        first.unwrap().tell();
        let (what, slot, _) = next();
        assert_eq!((what, slot), ("unplug", 0));
        let (what, slot, _) = next();
        assert_eq!((what, slot), ("plug", 0));
        answer.send(Err(Refusal::away("away"))).unwrap();
        let begun = Instant::now();
        desk.end();
        assert!(begun.elapsed() < AGAIN / 2, "it ended within a wait");
        let rest: Vec<_> = asked.iter().map(|(what, slot, _)| (what, slot)).collect();
        assert_eq!(rest, [("unplug", 1), ("unplug", 2)]);
    }

    /// The driver takes its time over slot 0, and slot 1 is closed meanwhile.
    #[test]
    fn a_gamepad_that_is_closed_waits_for_no_other() {
        let (told, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let desk = Arc::new(Desk::default());
        desk.start(StandIn { told, answers }).unwrap();
        desk.enter(0, Kind::Xbox);
        desk.enter(1, Kind::Xbox);
        let limit = Duration::from_secs(20);
        let (what, slot, _) = asked.recv_timeout(limit).unwrap();
        assert_eq!((what, slot), ("plug", 0));
        let (closed, is_closed) = mpsc::channel();
        let second = desk.clone();
        std::thread::spawn(move || {
            second.leave(1);
            closed.send(()).unwrap();
        });
        assert_eq!(is_closed.recv_timeout(limit), Ok(()), "slot 1 is through");
        answer.send(Ok(())).unwrap();
        desk.end();
        let rest: Vec<_> = asked.iter().map(|(what, slot, _)| (what, slot)).collect();
        assert_eq!(rest, [("unplug", 0)], "slot 1 is not plugged in");
    }

    /// Nobody is kept waiting while a controller is on its way, nor is the end.
    #[test]
    fn the_desk_waits_for_windows_with_no_lock_and_ends_at_once() {
        let (told, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let desk = Desk::default();
        desk.start(StandIn { told, answers }).unwrap();
        desk.enter(NEVER_SHOWN, Kind::Xbox);
        answer.send(Ok(())).unwrap();
        let (what, slot, _) = asked.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!((what, slot), ("plug", NEVER_SHOWN));
        let begun = Instant::now();
        desk.enter(0, Kind::Xbox);
        desk.leave(0);
        desk.end();
        assert!(begun.elapsed() < ARRIVAL / 2, "it ended within the wait");
        let rest: Vec<_> = asked.iter().map(|(what, slot, _)| (what, slot)).collect();
        assert_eq!(rest, [("unplug", NEVER_SHOWN)]);
    }

    /// Slot 0 is to try again in a while, and slot 1 waits for it.
    #[test]
    fn a_gamepad_that_is_closed_gives_up_its_turn() {
        let mut stage = Stage::with(&[0, 1]);
        stage.refused.insert(0);
        stage.lose(&[0, 1]);
        stage.pass(AGAIN);
        stage.settle();
        assert_eq!(stage.xinput, [None; 4], "slot 1 lets slot 0 go first");
        stage.places.leave(0, stage.now);
        stage.settle();
        assert_eq!(stage.xinput, [Some(1), None, None, None]);
        stage.pass(GRACE);
        assert_eq!(
            stage.xinput,
            [Some(1), None, None, None],
            "slot 0 is let go"
        );
    }
}
