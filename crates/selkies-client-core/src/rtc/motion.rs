/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pointer's motion on the channel that keeps no order.
//!
//! A sample of motion that is lost would hold everything behind it on the ordered channel, the keys
//! too, until it was sent again. So motion goes on a channel of its own, and every message of the
//! pointer is numbered as it is said: the server drops a position that arrives after a later one.
//! Buttons and the wheel stay on the ordered channel, behind the motion before them.
//!
//! Motion is gathered: the newest position, or the sum of the steps, goes out every 2 ms, and with
//! each picture at the most while the channel backs up.

use std::time::{Duration, Instant};

/// The time between two samples, and between them on a channel that is backed up.
const APART: Duration = Duration::from_millis(2);
const APART_BACKED_UP: Duration = Duration::from_millis(16);

/// A pointer message as the application says it: `m,x,y,buttons,wheel`, or `m2` for steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    steps: bool,
    x: i32,
    y: i32,
    buttons: i64,
    wheel: i64,
}

impl Sample {
    fn read(verb: &str) -> Option<Self> {
        let mut fields = verb.split(',');
        let steps = match fields.next()? {
            "m" => false,
            "m2" => true,
            _ => return None,
        };
        let sample = Self {
            steps,
            x: fields.next()?.parse().ok()?,
            y: fields.next()?.parse().ok()?,
            buttons: fields.next()?.parse().ok()?,
            wheel: fields.next()?.parse().ok()?,
        };
        fields.next().is_none().then_some(sample)
    }

    /// The motion of `self` and then of `next`, where one sample can say both.
    fn and(self, next: Self) -> Option<Self> {
        match (self.steps, next.steps) {
            (false, false) => Some(next),
            (true, true) => Some(Self {
                x: self.x.checked_add(next.x)?,
                y: self.y.checked_add(next.y)?,
                ..next
            }),
            _ => None,
        }
    }
}

/// What is to be said, and on which channel.
#[derive(Debug, PartialEq, Eq)]
pub enum Say {
    /// Motion, on the channel without order.
    Motion(String),
    /// Everything else, on the ordered one.
    InOrder(String),
}

/// The motion that is gathered, and the count of the pointer's messages.
#[derive(Debug, Default)]
pub struct Motion {
    number: u64,
    /// The buttons that are down by the last message.
    buttons: Option<i64>,
    held: Option<Sample>,
    sent: Option<Instant>,
}

impl Motion {
    fn numbered(&mut self, sample: Sample) -> String {
        self.number += 1;
        let name = if sample.steps { "m2" } else { "m" };
        let Sample {
            x,
            y,
            buttons,
            wheel,
            ..
        } = sample;
        format!("{name},{x},{y},{buttons},{wheel},{}", self.number)
    }

    /// Takes a verb, and returns what is said now.
    pub fn take(&mut self, verb: String, now: Instant, backed_up: bool) -> Vec<Say> {
        let mut out = Vec::new();
        let Some(sample) = Sample::read(&verb) else {
            out.extend(self.flush(now));
            out.push(Say::InOrder(verb));
            return out;
        };
        // Steps of nothing say something else, such as that every button is let go.
        let still = sample.steps && sample.x == 0 && sample.y == 0;
        let moves = !still && sample.wheel == 0 && self.buttons == Some(sample.buttons);
        self.buttons = Some(sample.buttons);
        if !moves {
            out.extend(self.flush(now));
            let said = self.numbered(sample);
            out.push(Say::InOrder(said));
            return out;
        }
        let both = self.held.map_or(Some(sample), |held| held.and(sample));
        if both.is_none() {
            out.extend(self.flush(now));
        }
        self.held = Some(both.unwrap_or(sample));
        let apart = Self::apart(backed_up);
        if self.sent.is_none_or(|sent| now >= sent + apart) {
            out.extend(self.flush(now));
        }
        out
    }

    /// When the motion that is held goes out.
    pub fn due(&self, backed_up: bool) -> Option<Instant> {
        self.held?;
        self.sent.map(|sent| sent + Self::apart(backed_up))
    }

    const fn apart(backed_up: bool) -> Duration {
        if backed_up { APART_BACKED_UP } else { APART }
    }

    /// The motion that is held.
    pub fn flush(&mut self, now: Instant) -> Option<Say> {
        let sample = self.held.take()?;
        self.sent = Some(now);
        Some(Say::Motion(self.numbered(sample)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// What is said to `verbs`, each at its millisecond.
    fn said(motion: &mut Motion, begun: Instant, verbs: &[(u32, &str)]) -> Vec<String> {
        let mut out = Vec::new();
        for (at, verb) in verbs {
            for say in motion.take((*verb).to_owned(), begun + *at * MS, false) {
                out.push(match say {
                    Say::Motion(text) => format!("~{text}"),
                    Say::InOrder(text) => text,
                });
            }
        }
        out
    }

    #[test]
    fn motion_is_gathered_and_everything_else_stays_in_order_behind_it() {
        let (mut motion, begun) = (Motion::default(), Instant::now());
        let verbs = [
            // The first says which buttons are down.
            (0, "m,1,1,0,0"),
            (10, "m,2,2,0,0"),
            (11, "m,3,3,0,0"),
            (11, "m,4,4,0,0"),
            (11, "kd,97"),
            (12, "m,5,5,0,0"),
            (12, "m,5,5,1,0"),
            (20, "m,6,6,1,0"),
            (20, "m,6,6,1,4"),
            (20, "m,6,6,0,0"),
        ];
        let all = [
            "m,1,1,0,0,1",
            "~m,2,2,0,0,2",
            "~m,4,4,0,0,3",
            "kd,97",
            "~m,5,5,0,0,4",
            "m,5,5,1,0,5",
            "~m,6,6,1,0,6",
            "m,6,6,1,4,7",
            "m,6,6,0,0,8",
        ];
        assert_eq!(said(&mut motion, begun, &verbs), all);
        assert_eq!(motion.due(false), None);
    }

    #[test]
    fn steps_are_summed_and_none_is_lost() {
        let (mut motion, begun) = (Motion::default(), Instant::now());
        let verbs = [
            (0, "m2,0,0,0,0"),
            (5, "m2,1,-1,0,0"),
            (6, "m2,2,-2,0,0"),
            (6, "m2,3,-3,0,0"),
            // A position is no step.
            (6, "m,9,9,0,0"),
        ];
        let all = ["m2,0,0,0,0,1", "~m2,1,-1,0,0,2", "~m2,5,-5,0,0,3"];
        assert_eq!(said(&mut motion, begun, &verbs), all);
        assert_eq!(motion.due(false), Some(begun + 8 * MS));
        assert_eq!(motion.due(true), Some(begun + 22 * MS));
        let last = motion.flush(begun + 8 * MS);
        assert_eq!(last, Some(Say::Motion("m,9,9,0,0,4".to_owned())));
        assert_eq!(motion.flush(begun + 9 * MS), None);
    }

    #[test]
    fn what_is_no_pointer_message_goes_as_it_is() {
        let (mut motion, begun) = (Motion::default(), Instant::now());
        for verb in [
            "m,1,2,3",
            "m,1,2,3,4,5",
            "m,a,2,3,4",
            "mk,1",
            "START_VIDEO",
            "",
        ] {
            assert_eq!(said(&mut motion, begun, &[(0, verb)]), [verb]);
        }
    }
}
