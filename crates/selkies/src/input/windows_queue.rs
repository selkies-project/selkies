/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What is on its way to `SendInput`, and what Windows holds down for it.
//!
//! Windows has several desktops and gives the input to one: the user's, the sign-in's and the
//! elevation prompt's, the screen saver's. A thread injects into the desktop it is attached to, so
//! a batch may be taken in part or not at all when the input moves. The queue then follows it
//! ([`Desktop::follow`]) and sends what was not taken, never an event twice. A key that was down
//! as the input moved is released on the desktop it moved to and forgotten: its key-up went to
//! neither, and the state of the keys is the session's rather than a desktop's.
//!
//! A desktop this process may not use takes nothing. What was meant for it is dropped, but for the
//! releases of what is still down, which are owed: they go first the next time a desktop takes
//! input. Nothing here calls Windows, so the rule is tested on every platform.

/// One input event, in the terms `SendInput` has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key {
        vk: u8,
        scan: u8,
        extended: bool,
        down: bool,
    },
    /// One UTF-16 unit of text no key of the layout carries.
    Unicode { unit: u16, down: bool },
    /// A button by its X number: 1 left, 2 middle, 3 right, 8 back, 9 forward.
    Button { button: u8, down: bool },
    /// Wheel travel, a notch being 120, positive up or to the right.
    Wheel { horizontal: bool, delta: i32 },
    /// Motion by a delta, or to a point of the virtual desktop on the 0 to 65535 scale.
    Move { x: i32, y: i32, absolute: bool },
}

impl Event {
    /// The release of the key or button this event presses; `None` for any other event.
    pub fn released(self) -> Option<Event> {
        self.release()
            .and_then(|(release, is_release)| (!is_release).then_some(release))
    }

    /// What releases the key or button this event is about, and whether it is that release
    /// itself; `None` for an event that holds nothing.
    pub fn release(self) -> Option<(Event, bool)> {
        let (release, down) = match self {
            Event::Key {
                vk,
                scan,
                extended,
                down,
            } => {
                let release = Event::Key {
                    vk,
                    scan,
                    extended,
                    down: false,
                };
                (release, down)
            }
            Event::Unicode { unit, down } => (Event::Unicode { unit, down: false }, down),
            Event::Button { button, down } => (
                Event::Button {
                    button,
                    down: false,
                },
                down,
            ),
            Event::Wheel { .. } | Event::Move { .. } => return None,
        };
        Some((release, !down))
    }
}

/// What became of the thread's desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    /// The thread was on the desktop that has the input.
    Same,
    /// The input had moved, and the thread is attached to where it went.
    Moved,
    /// The input is on a desktop this process may not use.
    Closed,
}

/// Take in what one event Windows took left held: `held` has the releases of what is down, in the
/// order it was pressed.
pub fn note(held: &mut Vec<Event>, event: Event) {
    let Some((release, is_release)) = event.release() else {
        return;
    };
    if is_release {
        held.retain(|held| *held != release);
    } else if !held.contains(&release) {
        held.push(release);
    }
}

/// The desktop the events go to.
pub trait Desktop {
    /// Inject `events` in order; how many were taken.
    fn send(&mut self, events: &[Event]) -> usize;
    /// Attach the thread to the desktop that has the input.
    fn follow(&mut self) -> Follow;
}

/// Events no desktop took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lost {
    pub events: usize,
    /// The input is on a desktop this process may not use, rather than refused on its own.
    pub closed: bool,
}

/// How often one batch follows the input before it is given up: a desktop that comes and goes
/// must not hold the thread.
const MOVES: usize = 3;

/// The events queued until the next flush, and the state they leave.
#[derive(Default)]
pub struct Queue {
    pending: Vec<Event>,
    /// The releases of what Windows holds down, in the order it was pressed.
    held: Vec<Event>,
    /// Releases of `held` that no desktop has taken yet.
    owed: Vec<Event>,
}

impl Queue {
    pub fn push(&mut self, event: Event) {
        self.pending.push(event);
    }

    /// What is queued.
    #[cfg(all(test, windows))]
    pub fn pending(&self) -> &[Event] {
        &self.pending
    }

    /// Whether Windows holds down one of the keys `vks`, or will once the queue is flushed.
    pub fn holds_key(&self, vks: &[u8]) -> bool {
        let of = |event: &Event| matches!(event, Event::Key { vk, .. } if vks.contains(vk));
        match self.pending.iter().rev().find(|event| of(event)) {
            Some(Event::Key { down, .. }) => *down,
            _ => self.held.iter().any(of),
        }
    }

    /// Send what is queued, following the input where a desktop does not take it, or before the
    /// first event where `moved` says that the input is known to have moved.
    ///
    /// # Errors
    /// No desktop took the rest, which is dropped but for the releases owed.
    pub fn flush(&mut self, desktop: &mut impl Desktop, moved: bool) -> Result<(), Lost> {
        let mut left = std::mem::take(&mut self.owed);
        left.append(&mut self.pending);
        if moved && desktop.follow() == Follow::Moved {
            self.let_go(&mut left);
        }
        let mut moves = 0;
        while !left.is_empty() {
            let taken = desktop.send(&left).min(left.len());
            for event in left.drain(..taken) {
                note(&mut self.held, event);
            }
            if left.is_empty() {
                break;
            }
            match desktop.follow() {
                Follow::Moved if moves < MOVES => {
                    moves += 1;
                    self.let_go(&mut left);
                }
                Follow::Same if taken > 0 => {}
                follow => return Err(self.lose(&left, follow)),
            }
        }
        Ok(())
    }

    /// Put the releases of everything held ahead of `left`, in place of the ones it carries.
    fn let_go(&mut self, left: &mut Vec<Event>) {
        for held in &self.held {
            let next = left
                .iter()
                .position(|event| event.release().is_some_and(|(release, _)| release == *held));
            if let Some(at) = next
                && left[at] == *held
            {
                left.remove(at);
            }
        }
        left.splice(0..0, std::mem::take(&mut self.held));
    }

    /// Drop `left` but for the releases of what is still held.
    fn lose(&mut self, left: &[Event], follow: Follow) -> Lost {
        for event in left {
            if self.held.contains(event) && !self.owed.contains(event) {
                self.owed.push(*event);
            }
        }
        Lost {
            events: left.len() - self.owed.len(),
            closed: follow == Follow::Closed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A desktop that takes as many events per call as scripted, then all of them.
    #[derive(Default)]
    struct Scripted {
        takes: VecDeque<usize>,
        follows: VecDeque<Follow>,
        taken: Vec<Event>,
        /// Where in `taken` the input moved.
        moved_at: Vec<usize>,
    }

    impl Desktop for Scripted {
        fn send(&mut self, events: &[Event]) -> usize {
            let n = self.takes.pop_front().unwrap_or(events.len());
            self.taken.extend(&events[..n.min(events.len())]);
            n
        }

        fn follow(&mut self) -> Follow {
            let follow = self.follows.pop_front().unwrap_or(Follow::Same);
            if follow == Follow::Moved {
                self.moved_at.push(self.taken.len());
            }
            follow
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

    fn button(button: u8, down: bool) -> Event {
        Event::Button { button, down }
    }

    const MOTION: Event = Event::Move {
        x: 1,
        y: 1,
        absolute: false,
    };

    fn queue(events: &[Event]) -> Queue {
        let mut queue = Queue::default();
        for event in events {
            queue.push(*event);
        }
        queue
    }

    #[test]
    fn a_short_write_sends_only_what_was_not_taken() {
        let events = [key(1, true), key(1, false), MOTION, key(2, true)];
        let mut desktop = Scripted {
            takes: [1, 2].into(),
            ..Scripted::default()
        };
        let mut queue = queue(&events);
        assert_eq!(queue.flush(&mut desktop, false), Ok(()));
        assert_eq!(desktop.taken, events);
        assert_eq!(queue.held, [key(2, false)]);
    }

    #[test]
    fn what_was_held_is_released_where_the_input_went_and_forgotten() {
        let mut desktop = Scripted::default();
        let mut queue = queue(&[key(0xa2, true), button(1, true)]);
        queue.flush(&mut desktop, false).unwrap();
        desktop.taken.clear();
        desktop.takes = [0].into();
        desktop.follows = [Follow::Moved].into();
        queue.push(key(5, true));
        assert_eq!(queue.flush(&mut desktop, false), Ok(()));
        assert_eq!(
            desktop.taken,
            [key(0xa2, false), button(1, false), key(5, true)]
        );
        assert_eq!(queue.held, [key(5, false)]);
    }

    #[test]
    fn a_release_already_queued_is_not_sent_twice_where_the_input_went() {
        let mut desktop = Scripted::default();
        let mut queue = queue(&[button(3, true)]);
        queue.flush(&mut desktop, false).unwrap();
        desktop.taken.clear();
        desktop.takes = [0].into();
        desktop.follows = [Follow::Moved].into();
        for event in [button(3, false), button(3, true), button(3, false)] {
            queue.push(event);
        }
        queue.flush(&mut desktop, false).unwrap();
        assert_eq!(
            desktop.taken,
            [button(3, false), button(3, true), button(3, false)]
        );
        assert!(queue.held.is_empty());
    }

    #[test]
    fn a_known_move_is_followed_before_the_first_event_and_with_none() {
        let mut desktop = Scripted::default();
        let mut queue = queue(&[key(7, true)]);
        queue.flush(&mut desktop, false).unwrap();
        desktop.follows = [Follow::Moved].into();
        assert_eq!(queue.flush(&mut desktop, true), Ok(()));
        assert_eq!(desktop.taken, [key(7, true), key(7, false)]);
        assert_eq!(desktop.moved_at, [1]);
    }

    #[test]
    fn a_release_no_desktop_took_is_owed_and_goes_first() {
        let mut desktop = Scripted::default();
        let mut queue = queue(&[key(7, true)]);
        queue.flush(&mut desktop, false).unwrap();
        desktop.takes = [0].into();
        desktop.follows = [Follow::Closed].into();
        for event in [MOTION, key(7, false), key(8, true), key(8, false)] {
            queue.push(event);
        }
        assert_eq!(
            queue.flush(&mut desktop, false),
            Err(Lost {
                events: 3,
                closed: true
            })
        );
        assert_eq!(desktop.taken, [key(7, true)]);
        queue.push(MOTION);
        assert_eq!(queue.flush(&mut desktop, false), Ok(()));
        assert_eq!(desktop.taken, [key(7, true), key(7, false), MOTION]);
        assert!(queue.held.is_empty() && queue.owed.is_empty());
    }

    #[test]
    fn a_refusal_on_the_same_desktop_ends_the_batch() {
        let mut desktop = Scripted {
            takes: [0].into(),
            ..Scripted::default()
        };
        assert_eq!(
            queue(&[MOTION, MOTION]).flush(&mut desktop, false),
            Err(Lost {
                events: 2,
                closed: false
            })
        );
    }

    #[test]
    fn an_input_that_keeps_moving_does_not_hold_the_thread() {
        let mut desktop = Scripted {
            takes: [0; 64].into(),
            follows: [Follow::Moved; 64].into(),
            ..Scripted::default()
        };
        assert!(queue(&[MOTION]).flush(&mut desktop, false).is_err());
        assert_eq!(desktop.moved_at.len(), MOVES + 1);
    }

    #[test]
    fn a_key_is_held_from_its_press_to_its_release_flushed_or_not() {
        let mut desktop = Scripted::default();
        let mut queue = queue(&[key(0xa2, true)]);
        assert!(queue.holds_key(&[0xa2, 0xa3]));
        queue.flush(&mut desktop, false).unwrap();
        assert!(queue.holds_key(&[0xa2]) && !queue.holds_key(&[0xa3]));
        queue.push(key(0xa2, false));
        assert!(!queue.holds_key(&[0xa2, 0xa3]));
    }
}
