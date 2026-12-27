/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the user does while the connection takes nothing.
//!
//! The queue to a connection has an end, and the window's thread may not wait for it. A verb that
//! found it full used to be dropped: where that was the release of a button, of a key, or of a pen,
//! it stayed down in the session. A [`Backlog`] stands before the queue and has no end, so nothing
//! that presses or lets go is ever lost, and everything goes in its order once there is room.
//!
//! What would make it long is motion, of which the newest place is what matters. So motion that
//! stands behind motion with the same held down takes its place ([`merged`]): the first place after
//! each change is kept and the last before the next. A pointer that is told of by its distance, and
//! a touchpad's scroll, are added up instead.

use std::collections::VecDeque;

use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;

use super::encoder::finger_scroll;

/// Something that waits for a connection, which may be a verb.
pub trait Waits {
    /// The verb it is.
    fn verb(&self) -> Option<&str>;
    /// A verb as one of these.
    fn of(verb: String) -> Self;
}

impl Waits for String {
    fn verb(&self) -> Option<&str> {
        Some(self)
    }

    fn of(verb: String) -> Self {
        verb
    }
}

/// What waits before a queue that is full.
#[derive(Debug)]
pub struct Backlog<T> {
    waiting: VecDeque<T>,
}

impl<T> Default for Backlog<T> {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
        }
    }
}

impl<T: Waits> Backlog<T> {
    /// Put `next` into `queue`, behind all that waits for it already.
    pub fn say(&mut self, queue: &Sender<T>, next: T) {
        self.go(queue);
        let before = self.waiting.iter().rev().nth(1).and_then(T::verb);
        let last = self.waiting.back().and_then(T::verb);
        let one = last.zip(next.verb());
        match one.and_then(|(last, next)| merged(before, last, next)) {
            Some(one) => {
                self.waiting.pop_back();
                self.waiting.push_back(T::of(one));
            }
            None => self.waiting.push_back(next),
        }
        self.go(queue);
    }

    /// Whether something waits. Nothing tells of the room it waits for, so who has it looks often.
    #[must_use]
    pub fn waits(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Put what waits into `queue`, as far as there is room. Called now and then, as nothing else
    /// tells of the room.
    pub fn go(&mut self, queue: &Sender<T>) {
        while let Some(first) = self.waiting.pop_front() {
            match queue.try_send(first) {
                Ok(()) => {}
                Err(TrySendError::Full(first)) => {
                    self.waiting.push_front(first);
                    return;
                }
                Err(TrySendError::Closed(_)) => {
                    self.waiting.clear();
                    return;
                }
            }
        }
    }
}

/// A verb that only moves something, by what is down with it: two of the same move the same.
#[derive(PartialEq, Eq)]
struct Motion<'a> {
    kind: &'a str,
    down: Vec<&'a str>,
}

impl<'a> Motion<'a> {
    fn of(verb: &'a str) -> Option<Self> {
        let mut parts = verb.split(',');
        let kind = parts.next()?;
        let down = match kind {
            // The buttons. One that turns the wheel does more than move.
            "m" | "m2" => {
                let buttons = parts.nth(2)?;
                if parts.next() != Some("0") {
                    return None;
                }
                vec![buttons]
            }
            // The flags, and the buttons of the barrel.
            "pn" => parts.skip(6).take(2).collect(),
            // Whether fingers were canceled, and the numbers of those there are, each followed by its
            // place; the last is the message's own.
            "tc" => {
                let canceled = parts.next()?;
                let fingers: Vec<_> = parts.collect();
                let (fingers, _) = fingers.as_chunks::<3>();
                let numbers = fingers.iter().map(|[number, ..]| *number);
                std::iter::once(canceled).chain(numbers).collect()
            }
            // The keys that are still held, and a touchpad's scroll.
            "kh" | "sf" => Vec::new(),
            _ => return None,
        };
        Some(Self { kind, down })
    }
}

/// The two numbers behind a verb's kind.
fn distance<N: std::str::FromStr>(verb: &str) -> Option<(N, N)> {
    let mut parts = verb.split(',').skip(1);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The one verb that does what `last` and `next` do, where `last` only moves on from `before`: the
/// place where something was pressed is not that of a motion. `None` where both have to go.
fn merged(before: Option<&str>, last: &str, next: &str) -> Option<String> {
    let motion = Motion::of(next)?;
    if Motion::of(last)? != motion {
        return None;
    }
    let presses = !motion.down.is_empty();
    if presses && before.and_then(Motion::of).as_ref() != Some(&motion) {
        return None;
    }
    match motion.kind {
        "m2" => {
            let ((x, y), (more_x, more_y)) = (distance::<i32>(last)?, distance::<i32>(next)?);
            let (x, y) = (x.saturating_add(more_x), y.saturating_add(more_y));
            Some(format!("m2,{x},{y},{},0", motion.down[0]))
        }
        "sf" => {
            let ((x, y), (more_x, more_y)) = (distance::<f32>(last)?, distance::<f32>(next)?);
            Some(finger_scroll(x + more_x, y + more_y))
        }
        _ => Some(next.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{Receiver, channel};

    use super::*;

    #[test]
    fn motion_takes_the_place_of_motion_and_of_nothing_else() {
        let (one, two) = ("m,1,1,1,0", "m,2,2,1,0");
        assert_eq!(
            merged(Some(one), two, "m,3,3,1,0").as_deref(),
            Some("m,3,3,1,0")
        );
        for (before, last, next, why) in [
            (None, two, "m,3,3,1,0", "it may be the press"),
            (Some("m,1,1,0,0"), two, "m,3,3,1,0", "it is the press"),
            (Some(one), two, "m,3,3,0,0", "a release"),
            (Some(one), two, "m,3,3,1,1", "a notch of the wheel"),
            (Some(one), two, "kd,97", "a key"),
            (Some("kd,97"), "kd,97", "kd,97", "a key that repeats"),
            (Some(one), two, "m2,3,3,1,0", "another way to move"),
            (
                Some("pn,1,1,0.5,0,0,0,1,0"),
                "pn,2,2,0.5,0,0,0,1,0",
                "pn,2,2,0,0,0,0,0,0",
                "the pen lifts",
            ),
            (
                Some("tc,0,4,1,1,1"),
                "tc,0,4,2,2,2",
                "tc,0,5,2,2,3",
                "another finger",
            ),
            (Some("tc,0,4,1,1,1"), "tc,0,4,2,2,2", "tc,1,3", "canceled"),
            (
                Some("sf,1.00,1.00"),
                "sf,1.00,1.00",
                "sfe",
                "the scroll ends",
            ),
        ] {
            assert_eq!(merged(before, last, next), None, "{why}");
        }
        let pen = |x| format!("pn,{x},2,0.5000,0.00,0.00,0.00,1,2");
        assert_eq!(merged(Some(&pen(1)), &pen(2), &pen(3)), Some(pen(3)));
        let fingers = merged(Some("tc,0,4,1,1,1"), "tc,0,4,2,2,2", "tc,0,4,3,3,3");
        assert_eq!(fingers.as_deref(), Some("tc,0,4,3,3,3"));
        let far = merged(Some("m2,1,1,1,0"), "m2,2,-3,1,0", "m2,4,5,1,0");
        assert_eq!(far.as_deref(), Some("m2,6,2,1,0"));
        let scroll = merged(None, "sf,1.50,2.00", "sf,0.25,-3.00");
        assert_eq!(scroll.as_deref(), Some("sf,1.75,-1.00"));
        assert_eq!(
            merged(None, "kh,97", "kh,97,98").as_deref(),
            Some("kh,97,98")
        );
    }

    /// What comes out of the queue of a connection that takes its messages again.
    fn rest(
        backlog: &mut Backlog<String>,
        queue: &Sender<String>,
        end: &mut Receiver<String>,
    ) -> Vec<String> {
        let mut came = Vec::new();
        while let Ok(verb) = end.try_recv() {
            came.push(verb);
            backlog.go(queue);
        }
        came
    }

    /// A pen's stroke, a drag, a chord, fingers, and a long scroll, all of which end while the
    /// connection stands.
    #[test]
    fn all_that_is_let_go_while_the_connection_stands_is_let_go() {
        let (queue, mut end) = channel(4);
        let mut backlog = Backlog::default();
        let mut say = |verb: String| backlog.say(&queue, verb);
        for n in 0..4 {
            say(format!("s,{n}"));
        }
        let pen = |x: usize, down: u8| format!("pn,{x},7,0.5000,0.00,0.00,0.00,{down},0");
        (0..3000).for_each(|x| say(pen(x, 1)));
        say(pen(3000, 0));
        for verb in ["kd,65507", "kd,99", "ku,99", "ku,65507"] {
            say(verb.to_owned());
        }
        (0..3000).for_each(|x| say(format!("m,{x},9,1,0")));
        say("m,3000,9,0,0".to_owned());
        (1..3000).for_each(|n| say(format!("tc,0,4,{n},9,{n}")));
        say("tc,0,3000".to_owned());
        (0..3000).for_each(|_| say("sf,0.00,1.00".to_owned()));
        say("sfe".to_owned());

        let came = rest(&mut backlog, &queue, &mut end);
        let (first, last) = (pen(0, 1), pen(2999, 1));
        let lift = pen(3000, 0);
        let due = [
            "s,0",
            "s,1",
            "s,2",
            "s,3",
            &first,
            &last,
            &lift,
            "kd,65507",
            "kd,99",
            "ku,99",
            "ku,65507",
            "m,0,9,1,0",
            "m,2999,9,1,0",
            "m,3000,9,0,0",
            "tc,0,4,1,9,1",
            "tc,0,4,2999,9,2999",
            "tc,0,3000",
            "sf,0.00,3000.00",
            "sfe",
        ];
        assert_eq!(came, due);
        assert!(backlog.waiting.is_empty());
    }

    #[test]
    fn a_connection_that_takes_its_messages_gets_each_at_once() {
        let (queue, mut end) = channel(8);
        let mut backlog = Backlog::default();
        for x in 0..8 {
            backlog.say(&queue, format!("m,{x},9,1,0"));
        }
        assert_eq!(end.len(), 8);
        end.close();
        backlog.say(&queue, "m,9,9,1,0".to_owned());
        assert!(backlog.waiting.is_empty(), "nobody is there");
    }
}
