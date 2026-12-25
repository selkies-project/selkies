/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the helper does for the server that asks, and what it never does.
//!
//! The helper runs as SYSTEM and the server as the user, so a [`Guard`] stands between a request and
//! Windows and lets through what the person at the keyboard has as well:
//!
//! - Input goes in, and pictures are handed over, only while the desktop that has the input is
//!   Windows' own. A window of an administrator's program on the user's desktop is none of it: it
//!   takes no input from the server, as without the helper.
//! - Ctrl+Alt+Del is pressed on request, seldom enough that nobody is kept from working.
//!
//! The place is looked at again before every batch goes in, never taken from the request. As the
//! input leaves Windows' desktop, the pictures end, and what the helper pressed is released there,
//! before the helper follows, and as the server goes too: the table of what is down is the helper's
//! own, since a server that crashed releases nothing. On the user's desktop a release is an event
//! with SYSTEM's rights, which reaches a window of an administrator's program as nothing of the
//! server's may. So what Windows' desktop no longer takes is left to the server, which releases what
//! it held where the input went (`input::windows_queue`).

use std::time::{Duration, Instant};

use super::wire::{Monitor, Outcome, Place, Refusal, Reply, Request, Shared};
use crate::input::windows_queue::{Event, note};

/// The most monitors shown at once.
pub const SHOWN: usize = 8;
/// The shortest time from one Ctrl+Alt+Del to the next, pressed or not.
pub const PAUSE: Duration = Duration::from_secs(2);

/// Windows, or a test's stand-in.
pub trait Desk {
    /// Follow the input to the desktop that has it, and tell which that is and the keyboard layout
    /// of the window in front, 0 where none is known. Where it left the one it was on, the events
    /// `held` go into that one first.
    fn look(&mut self, held: &[Event]) -> (Place, u64);
    /// Inject `events` into that desktop; how many were taken.
    fn send(&mut self, events: &[Event]) -> usize;
    /// Have pictures of `monitor` handed over under `number`.
    fn show(&mut self, number: u32, monitor: Monitor) -> Result<Shared, Refusal>;
    /// End the pictures of `number`.
    fn hide(&mut self, number: u32);
    /// Have Ctrl+Alt+Del pressed.
    fn attention(&mut self) -> Result<(), Refusal>;
}

/// The helper of one connected server.
pub struct Guard<D: Desk> {
    desk: D,
    place: Place,
    layout: u64,
    /// The releases of what the helper pressed.
    held: Vec<Event>,
    shown: Vec<u32>,
    attention: Option<Instant>,
}

impl<D: Desk> Guard<D> {
    pub fn new(desk: D) -> Self {
        Self {
            desk,
            place: Place::User,
            layout: 0,
            held: Vec::new(),
            shown: Vec::new(),
            attention: None,
        }
    }

    /// Whether something is to end soon after the input moves: a key or button held, or a
    /// monitor's pictures.
    pub fn busy(&self) -> bool {
        !self.held.is_empty() || !self.shown.is_empty()
    }

    /// Look where the input is, and where it moved to another desktop, have what is down released on
    /// the one it left and end the pictures.
    pub fn look(&mut self) {
        let before = self.place;
        (self.place, self.layout) = self.desk.look(&self.held);
        if before != self.place {
            self.held.clear();
            self.hide_all();
        }
    }

    fn hide_all(&mut self) {
        for number in std::mem::take(&mut self.shown) {
            self.desk.hide(number);
        }
    }

    /// Release what is down on the desktop it was pressed on, which still has the input.
    fn let_go(&mut self) {
        let held = std::mem::take(&mut self.held);
        if !held.is_empty() {
            self.desk.send(&held);
        }
    }

    /// Serve the request in `message`, at `now`; `None` for a message no server sends, which is
    /// the end of the connection.
    pub fn serve(&mut self, message: &[u8], now: Instant) -> Option<Reply> {
        let request = Request::read(message)?;
        self.look();
        let outcome = match request {
            Request::Look => Outcome::Done,
            Request::Input(events) => self.inject(&events),
            Request::Show { number, monitor } => self.show(number, monitor),
            Request::Hide(number) => {
                self.hide(number);
                Outcome::Done
            }
            Request::Attention => self.press(now),
        };
        Some(Reply {
            place: self.place,
            layout: self.layout,
            outcome,
        })
    }

    /// Inject `events`, looking where the input is before every try.
    fn inject(&mut self, events: &[Event]) -> Outcome {
        if self.place != Place::Secure {
            return Outcome::Refused(Refusal::NotNeeded);
        }
        let mut left = events;
        while !left.is_empty() && self.place == Place::Secure {
            let taken = self.desk.send(left).min(left.len());
            if taken == 0 {
                break;
            }
            let (went, rest) = left.split_at(taken);
            for event in went {
                note(&mut self.held, *event);
            }
            left = rest;
            if !left.is_empty() {
                self.look();
            }
        }
        // A request carries no more events than fit the count.
        Outcome::Took(u8::try_from(events.len() - left.len()).unwrap_or(u8::MAX))
    }

    fn show(&mut self, number: u32, monitor: Monitor) -> Outcome {
        self.hide(number);
        if self.place != Place::Secure {
            return Outcome::Refused(Refusal::NotNeeded);
        }
        if self.shown.len() == SHOWN {
            return Outcome::Refused(Refusal::Monitor);
        }
        match self.desk.show(number, monitor) {
            Ok(shared) => {
                self.shown.push(number);
                Outcome::Shown(shared)
            }
            Err(refusal) => Outcome::Refused(refusal),
        }
    }

    fn hide(&mut self, number: u32) {
        if let Some(at) = self.shown.iter().position(|shown| *shown == number) {
            self.shown.swap_remove(at);
            self.desk.hide(number);
        }
    }

    fn press(&mut self, now: Instant) -> Outcome {
        if self
            .attention
            .is_some_and(|last| now.saturating_duration_since(last) < PAUSE)
        {
            return Outcome::Refused(Refusal::TooSoon);
        }
        // One that is refused costs the service and its log as much as one that is not.
        self.attention = Some(now);
        match self.desk.attention() {
            Ok(()) => Outcome::Done,
            Err(refusal) => Outcome::Refused(refusal),
        }
    }

    /// The server is gone: release what is down, and hand over nothing more.
    pub fn end(mut self) -> D {
        self.look();
        self.let_go();
        self.hide_all();
        self.desk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A machine whose input is at each look where the script says next, and stays at the last.
    #[derive(Default)]
    struct Script {
        places: VecDeque<Place>,
        at: Place,
        /// How many events each call takes, then all.
        takes: VecDeque<usize>,
        /// What was injected, and where.
        injected: Vec<(Place, Event)>,
        shown: Vec<u32>,
        pressed: usize,
        /// Whether the service presses nothing.
        refuses: bool,
    }

    impl Desk for Script {
        fn look(&mut self, held: &[Event]) -> (Place, u64) {
            let next = self.places.pop_front().unwrap_or(self.at);
            if next != self.at {
                self.injected.extend(held.iter().map(|e| (self.at, *e)));
            }
            self.at = next;
            (self.at, 0x409)
        }

        fn send(&mut self, events: &[Event]) -> usize {
            let taken = self.takes.pop_front().unwrap_or(events.len());
            let taken = &events[..taken.min(events.len())];
            self.injected.extend(taken.iter().map(|e| (self.at, *e)));
            taken.len()
        }

        fn show(&mut self, number: u32, _monitor: Monitor) -> Result<Shared, Refusal> {
            self.shown.push(number);
            Ok(Shared {
                memory: 4,
                wanted: 8,
                ready: 12,
            })
        }

        fn hide(&mut self, number: u32) {
            self.shown.retain(|shown| *shown != number);
        }

        fn attention(&mut self) -> Result<(), Refusal> {
            self.pressed += 1;
            if self.refuses {
                Err(Refusal::Policy)
            } else {
                Ok(())
            }
        }
    }

    fn key(vk: u8, down: bool) -> Event {
        Event::Key {
            vk,
            scan: 0,
            extended: false,
            down,
        }
    }

    fn guard(places: &[Place]) -> Guard<Script> {
        Guard::new(Script {
            places: places.iter().copied().collect(),
            ..Script::default()
        })
    }

    fn ask(guard: &mut Guard<Script>, request: &Request) -> Reply {
        guard.serve(&request.write(), Instant::now()).unwrap()
    }

    const MONITOR: Monitor = Monitor {
        x: 0,
        y: 0,
        width: 64,
        height: 32,
        output_width: 64,
        output_height: 32,
        pointer: false,
    };

    #[test]
    fn nothing_goes_into_the_users_own_desktop() {
        let mut guard = guard(&[Place::User]);
        let reply = ask(&mut guard, &Request::Input(vec![key(65, true)]));
        assert_eq!(reply.outcome, Outcome::Refused(Refusal::NotNeeded));
        let reply = ask(
            &mut guard,
            &Request::Show {
                number: 1,
                monitor: MONITOR,
            },
        );
        assert_eq!(reply.outcome, Outcome::Refused(Refusal::NotNeeded));
        let desk = guard.end();
        assert!(desk.injected.is_empty() && desk.shown.is_empty());
    }

    #[test]
    fn input_goes_to_the_prompt() {
        let mut guard = guard(&[Place::Secure]);
        let reply = ask(
            &mut guard,
            &Request::Input(vec![key(65, true), key(65, false)]),
        );
        assert_eq!(
            (reply.place, reply.outcome, reply.layout),
            (Place::Secure, Outcome::Took(2), 0x409)
        );
        assert!(!guard.busy());
    }

    #[test]
    fn pictures_are_of_windows_own_desktop_alone() {
        let mut guard = guard(&[Place::User, Place::Secure]);
        let show = Request::Show {
            number: 3,
            monitor: MONITOR,
        };
        assert_eq!(
            ask(&mut guard, &show).outcome,
            Outcome::Refused(Refusal::NotNeeded)
        );
        assert!(matches!(
            ask(&mut guard, &show).outcome,
            Outcome::Shown(Shared { memory: 4, .. })
        ));
        assert_eq!(ask(&mut guard, &Request::Hide(3)).outcome, Outcome::Done);
        assert!(guard.desk.shown.is_empty());
    }

    /// The prompt went as a batch was half in: the rest of it belongs to no window of the user's.
    #[test]
    fn a_batch_ends_where_the_input_leaves() {
        let mut guard = guard(&[Place::Secure, Place::User]);
        guard.desk.takes = [1].into();
        let reply = ask(
            &mut guard,
            &Request::Input(vec![key(65, true), key(65, false), key(66, true)]),
        );
        assert_eq!(reply.outcome, Outcome::Took(1));
        assert_eq!(
            guard.desk.injected,
            [
                (Place::Secure, key(65, true)),
                (Place::Secure, key(65, false))
            ]
        );
        assert!(!guard.busy());
    }

    #[test]
    fn what_is_down_is_released_where_it_was_pressed_as_the_input_moves_and_as_the_server_goes() {
        let held = || {
            let mut moved = guard(&[Place::Secure, Place::User]);
            let button = Event::Button {
                button: 3,
                down: true,
            };
            ask(&mut moved, &Request::Input(vec![key(0xa2, true), button]));
            assert!(moved.busy());
            moved
        };
        let released_there = |desk: &Script| {
            desk.injected.len() == 4 && desk.injected.iter().all(|(at, _)| *at == Place::Secure)
        };
        let mut moved = held();
        moved.look();
        assert!(!moved.busy());
        assert!(released_there(&moved.desk), "{:?}", moved.desk.injected);
        let desk = held().end();
        assert!(released_there(&desk), "{:?}", desk.injected);

        let mut left = guard(&[Place::Secure]);
        ask(
            &mut left,
            &Request::Input(vec![
                key(0xa2, true),
                Event::Button {
                    button: 1,
                    down: true,
                },
            ]),
        );
        let desk = left.end();
        assert_eq!(
            desk.injected[2..],
            [
                (Place::Secure, key(0xa2, false)),
                (
                    Place::Secure,
                    Event::Button {
                        button: 1,
                        down: false
                    }
                )
            ]
        );
    }

    #[test]
    fn a_key_stays_down_and_a_monitor_shown_while_the_input_stays() {
        let mut guard = guard(&[Place::Secure]);
        ask(&mut guard, &Request::Input(vec![key(0xa0, true)]));
        ask(
            &mut guard,
            &Request::Show {
                number: 1,
                monitor: MONITOR,
            },
        );
        guard.look();
        assert!(guard.busy());
        assert_eq!((guard.desk.injected.len(), guard.desk.shown.len()), (1, 1));
        guard.desk.places = [Place::User].into();
        guard.look();
        assert!(!guard.busy());
        assert_eq!((guard.desk.injected.len(), guard.desk.shown.len()), (2, 0));
    }

    #[test]
    fn the_monitors_shown_are_bounded_and_gone_with_the_server() {
        let mut guard = guard(&[Place::Secure]);
        let show = |number| Request::Show {
            number,
            monitor: MONITOR,
        };
        for number in 0..SHOWN as u32 {
            assert!(matches!(
                ask(&mut guard, &show(number)).outcome,
                Outcome::Shown(_)
            ));
        }
        assert_eq!(
            ask(&mut guard, &show(99)).outcome,
            Outcome::Refused(Refusal::Monitor)
        );
        assert!(matches!(
            ask(&mut guard, &show(0)).outcome,
            Outcome::Shown(_)
        ));
        assert_eq!(guard.desk.shown.len(), SHOWN);
        assert!(guard.end().shown.is_empty());
    }

    #[test]
    fn ctrl_alt_del_is_pressed_seldom() {
        let mut guard = guard(&[]);
        let start = Instant::now();
        let press = Request::Attention.write();
        let mut at = |after| guard.serve(&press, start + after).unwrap().outcome;
        assert_eq!(at(Duration::ZERO), Outcome::Done);
        assert_eq!(at(PAUSE / 2), Outcome::Refused(Refusal::TooSoon));
        assert_eq!(at(PAUSE), Outcome::Done);
        assert_eq!(guard.desk.pressed, 2);
    }

    #[test]
    fn ctrl_alt_del_that_is_refused_is_asked_for_as_seldom() {
        let mut guard = guard(&[]);
        guard.desk.refuses = true;
        let start = Instant::now();
        let press = Request::Attention.write();
        let mut at = |after| guard.serve(&press, start + after).unwrap().outcome;
        assert_eq!(at(Duration::ZERO), Outcome::Refused(Refusal::Policy));
        for _ in 0..1000 {
            assert_eq!(at(PAUSE / 2), Outcome::Refused(Refusal::TooSoon));
        }
        assert_eq!(at(PAUSE), Outcome::Refused(Refusal::Policy));
        assert_eq!(guard.desk.pressed, 2);
    }

    #[test]
    fn a_message_no_server_sends_ends_the_connection() {
        let mut guard = guard(&[Place::Secure]);
        assert_eq!(guard.serve(&[0; 4], Instant::now()), None);
        assert_eq!(
            guard.serve(&[9; super::super::wire::REQUEST], Instant::now()),
            None
        );
        assert!(guard.desk.injected.is_empty());
    }
}
