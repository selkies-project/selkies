/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How much of the camera the way to the server has room for.
//!
//! What is typed and pointed goes the same way as the camera. On a link narrower than its bitrate a
//! queue builds, in this device or in a router, and all of it waits there. Each transport measures
//! that queue its own way, and [`Room`] makes a bitrate of it. It begins low and grows while nothing
//! waits; where something does it goes below what arrives, and a queue that empties is left to.
//!
//! A loss alone tells little: a wireless link loses a few packets in a hundred however little is
//! sent, and at a low bitrate a look holds a dozen of them. So losses are gathered over many packets
//! and several looks, and even then cut the bitrate by no more than their own part of it. That holds
//! where a link drops what is too much without a queue, and leaves one that has room alone.

use std::time::Duration;

/// What a camera begins with, in bits a second.
pub const START: u32 = 800_000;
/// How often the way is looked at.
pub(crate) const EVERY: Duration = Duration::from_millis(500);
/// The queue that tells that the link is too narrow, in milliseconds.
pub(crate) const QUEUE_MS: f64 = 40.0;
/// Below this in bits a second no camera is sent.
const CAMERA: f64 = 100_000.0;
/// What is left of what arrived, or of the bitrate where that is not known, so that the queue
/// empties; and of the bitrate for each look at which it still stands. An encoder goes over what it
/// is given by as much as half for a moment, and a key frame by more.
const LESS: f64 = 0.6;
const STILL_LESS: f64 = 0.85;
/// The same where nobody tells what arrives.
const STILL_LESS_UNTOLD: f64 = 0.7;
/// A queue this long in milliseconds is no router's, but lies in the buffers of this device: it is
/// the camera's own, and nothing is left to wait for.
pub(crate) const DEEP: f64 = 500.0;
const DEEP_LESS: f64 = 0.9;
/// By how much more arrives than the bitrate while a queue empties.
const EMPTYING: f64 = 1.2;
/// The looks in a row at which a queue is answered, and those it is then given to empty before the
/// next answer. It may be another's, so there is an end to it at [`LEAST`].
const ANSWERS: u32 = 4;
const WAITS: u32 = 6;
/// The packets and the looks with a loss that a loss is told from, and the part lost that counts.
const PACKETS: u32 = 50;
const LOOKS: u32 = 3;
const LOSS: f64 = 0.1;
/// By how much it grows in half a second, and from near where the link was last found narrow.
const MORE: f64 = 1.1;
const NEAR_MORE: f64 = 1.01;
const NEAR: f64 = 0.6;
/// How far past that place it has to come before the link counts as another.
const PAST: f64 = 1.2;
/// How long nothing waits before it grows.
const CALM: Duration = Duration::from_secs(1);
/// It does not grow past this many times what is sent, which nothing has tried.
const UNTRIED: f64 = 1.5;
/// No picture is worth less.
const LEAST: f64 = 200_000.0;

/// What one look at the way measured.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Look {
    /// The time it covers.
    pub time: Duration,
    /// The bits a second sent, and those that arrived where the transport learns of them.
    pub sent: f64,
    pub came: Option<f64>,
    /// How long what was sent waited on the way, in milliseconds.
    pub queue: f64,
    pub packets: u32,
    pub lost: u32,
}

/// What one connection has room for.
#[derive(Debug)]
pub(crate) struct Room {
    bitrate: f64,
    /// Where the link was last found narrow.
    narrow: Option<f64>,
    calm: Duration,
    /// The queue at the last look, and the looks in a row at which it was answered.
    queue: f64,
    answers: u32,
    /// What arrives was told since the queue began.
    told: bool,
    packets: u32,
    lost: u32,
    with_loss: u32,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            bitrate: f64::from(START),
            narrow: None,
            calm: Duration::ZERO,
            queue: 0.0,
            answers: 0,
            told: false,
            packets: 0,
            lost: 0,
            with_loss: 0,
        }
    }
}

impl Room {
    /// Whether the last look found a queue.
    pub const fn answers(&self) -> bool {
        self.answers > 0
    }

    /// Takes in a look; the bitrate for the camera, where it is another now.
    pub fn look(&mut self, look: Look) -> Option<u32> {
        let before = std::mem::replace(&mut self.queue, look.queue);
        if look.sent < CAMERA {
            return None;
        }
        let next = if look.queue >= QUEUE_MS {
            (self.packets, self.lost, self.with_loss) = (0, 0, 0);
            self.calm = Duration::ZERO;
            self.below(look, before)?
        } else {
            (self.answers, self.told) = (0, false);
            match self.lossy(look) {
                Some(part) => {
                    self.calm = Duration::ZERO;
                    self.narrow = Some(self.bitrate);
                    self.bitrate * (1.0 - part / 2.0)
                }
                None => self.above(look)?,
            }
        };
        self.bitrate = next.max(LEAST);
        Some(self.bitrate as u32)
    }

    /// The bitrate for a way on which a queue stands.
    fn below(&mut self, look: Look, before: f64) -> Option<f64> {
        let now = self.bitrate;
        // What arrives may be known only some looks after the queue began.
        let first = self.answers == 0 || !self.told;
        if let Some(came) = look.came
            && (first || look.queue >= DEEP)
            && now * STILL_LESS > came * LESS
        {
            (self.narrow, self.told) = (Some(came), true);
            self.answers = self.answers.max(1);
            return Some(came * LESS);
        }
        // More arrives than is sent now, and the queue gets shorter: it is emptying. A deep one has to
        // do so quickly.
        let deep = look.queue >= DEEP;
        let shorter = look.queue < before * if deep { DEEP_LESS } else { 1.0 };
        let empties = look.came.is_none_or(|came| came > now * EMPTYING);
        if self.answers > 0 && empties && shorter {
            return None;
        }
        self.answers += 1;
        if deep || self.answers > ANSWERS + WAITS {
            self.answers = self.answers.min(ANSWERS);
        } else if self.answers > ANSWERS {
            return None;
        }
        if look.came.is_some() {
            return Some(now * STILL_LESS);
        }
        if self.answers > 1 {
            return Some(now * STILL_LESS_UNTOLD);
        }
        self.narrow = Some(now);
        Some(now * LESS)
    }

    /// The part of the packets that was lost, once that is known to be much.
    fn lossy(&mut self, look: Look) -> Option<f64> {
        self.packets += look.packets;
        self.lost += look.lost;
        self.with_loss += u32::from(look.lost > 0);
        if self.packets < PACKETS || self.with_loss < LOOKS {
            // What was lost long ago says nothing of now.
            if self.packets > 10 * PACKETS {
                (self.packets, self.lost, self.with_loss) = (0, 0, 0);
            }
            return None;
        }
        let part = f64::from(self.lost) / f64::from(self.packets);
        (self.packets, self.lost, self.with_loss) = (0, 0, 0);
        (part > LOSS).then_some(part)
    }

    /// The bitrate for a way on which nothing waits.
    fn above(&mut self, look: Look) -> Option<f64> {
        self.calm += look.time;
        if self.calm <= CALM || self.bitrate > look.sent * UNTRIED {
            return None;
        }
        let near = self
            .narrow
            .is_some_and(|at| (at * NEAR..=at * PAST).contains(&self.bitrate));
        let more = if near { NEAR_MORE } else { MORE };
        let times = look.time.as_secs_f64() / EVERY.as_secs_f64();
        Some(self.bitrate * more.powf(times.min(4.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most an encoder is given, as by the server's setting.
    const MOST: f64 = 2_500_000.0;

    /// A link, and a camera that takes all the bitrate it is given.
    struct Link {
        /// Bits a second, and how long its queue may get before the rest is lost, in milliseconds.
        rate: f64,
        room_for: f64,
        /// Of a thousand packets, those after which it loses this many, however little is sent.
        loses: (u32, u32),
        seed: u32,
        queue: f64,
    }

    impl Link {
        fn new(rate: f64, loses: (u32, u32)) -> Self {
            Link {
                rate,
                room_for: 300.0,
                loses,
                seed: 1,
                queue: 0.0,
            }
        }

        fn chance(&mut self) -> u32 {
            self.seed = self
                .seed
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            (self.seed >> 12) % 1000
        }

        /// Half a second of a camera at `sent`, beside 50 packets a second of a microphone.
        fn carries(&mut self, sent: f64) -> Look {
            let all = (sent / 9_600.0 / 2.0) as u32 + 25;
            let (mut lost, mut run) = (0, 0);
            for _ in 0..all {
                if run == 0 && self.chance() < self.loses.0 {
                    run = self.loses.1;
                }
                lost += u32::from(run > 0);
                run = run.saturating_sub(1);
            }
            let over = self.queue + (sent - self.rate) / self.rate * 500.0;
            let dropped = (over - self.room_for).max(0.0) / 500.0 * self.rate / sent.max(1.0);
            let came = sent.min(self.rate + self.queue / 500.0 * self.rate);
            self.queue = over.clamp(0.0, self.room_for);
            Look {
                time: EVERY,
                sent,
                came: Some(came.min(self.rate)),
                queue: self.queue,
                packets: all,
                lost: lost + (f64::from(all) * dropped) as u32,
            }
        }

        /// What is sent, and the queue behind it, at each look of `seconds`.
        fn over(&mut self, room: &mut Room, seconds: u32, told: bool) -> Vec<(f64, f64)> {
            let looks = (0..seconds * 2).map(|_| {
                let given = room.bitrate.min(MOST);
                // An encoder is under its bitrate or over it, and has a key frame now and then.
                let goes = match self.chance() {
                    0..50 => 1.8,
                    chance => 0.7 + f64::from(chance) * 0.0006,
                };
                let mut look = self.carries(given * goes);
                look.came = look.came.filter(|_| told);
                let _ = room.look(look);
                (given, look.queue)
            });
            looks.collect()
        }
    }

    #[test]
    fn a_link_with_room_is_given_the_whole_camera_whatever_it_loses() {
        for loses in [(0, 0), (10, 1), (10, 3), (50, 1)] {
            for seed in 1..20 {
                let mut link = Link::new(50_000_000.0, loses);
                link.seed = seed;
                let looks = link.over(&mut Room::default(), 120, true);
                let full = looks.iter().position(|(sent, _)| *sent >= MOST);
                assert!(full.is_some_and(|at| at <= 40), "{loses:?}: {full:?}");
                let after = &looks[40..];
                let mean = after.iter().map(|(sent, _)| sent).sum::<f64>() / after.len() as f64;
                assert!(mean > MOST * 0.9, "{loses:?}, seed {seed}: {mean}");
            }
        }
    }

    #[test]
    fn on_a_narrow_link_little_waits_and_most_of_it_is_used() {
        for loses in [(0, 0), (30, 1), (10, 3)] {
            for told in [true, false] {
                let mut link = Link::new(1_500_000.0, loses);
                let looks = link.over(&mut Room::default(), 120, told);
                let mut queues: Vec<f64> = looks.iter().map(|(_, queue)| *queue).collect();
                queues.sort_by(f64::total_cmp);
                let at = |part: usize| queues[queues.len() * part / 100];
                assert!(
                    at(50) < 40.0 && at(95) < 100.0,
                    "{loses:?}, {told}: {queues:?}"
                );
                let late = &looks[40..];
                let mean = late.iter().map(|(sent, _)| sent).sum::<f64>() / late.len() as f64;
                assert!(mean > 750_000.0, "{loses:?}, {told}: {mean}");
            }
        }
    }

    #[test]
    fn a_link_that_gets_narrow_is_followed_and_forgotten_as_it_widens() {
        let mut room = Room::default();
        let mut link = Link::new(50_000_000.0, (0, 0));
        assert_eq!(link.over(&mut room, 30, true)[59].0, MOST);
        link.rate = 1_000_000.0;
        let looks = link.over(&mut room, 20, true);
        let waits = looks[8..].iter().filter(|(_, queue)| *queue > 100.0);
        assert!(waits.count() <= 2, "{looks:?}");
        link.rate = 50_000_000.0;
        assert_eq!(link.over(&mut room, 60, true)[119].0, MOST);
    }

    #[test]
    fn a_queue_in_deep_buffers_is_emptied() {
        for told in [true, false] {
            let mut room = Room::default();
            let mut link = Link::new(50_000_000.0, (0, 0));
            let _ = link.over(&mut room, 30, told);
            (link.rate, link.room_for) = (1_500_000.0, 10_000.0);
            let looks = link.over(&mut room, 60, told);
            let waits = looks[16..].iter().filter(|(_, queue)| *queue > 100.0);
            assert!(waits.count() <= 6, "{told}: {looks:?}");
        }
    }

    #[test]
    fn a_link_that_drops_without_a_queue_is_found_out_by_what_it_drops() {
        let mut link = Link::new(1_500_000.0, (0, 0));
        link.room_for = 0.0;
        let looks = link.over(&mut Room::default(), 120, true);
        let late = &looks[60..];
        let mean = late.iter().map(|(sent, _)| sent).sum::<f64>() / late.len() as f64;
        assert!((1_000_000.0..1_900_000.0).contains(&mean), "{mean}");
    }

    #[test]
    fn a_queue_that_is_not_the_cameras_does_not_take_all_of_it() {
        let mut room = Room::default();
        let stands = |sent| Look {
            time: EVERY,
            sent,
            came: Some(sent),
            queue: 150.0,
            packets: 100,
            lost: 0,
        };
        for _ in 0..10 {
            let _ = room.look(stands(room.bitrate));
        }
        assert!(room.bitrate > f64::from(START) * 0.3, "{}", room.bitrate);
        for _ in 0..200 {
            let _ = room.look(stands(room.bitrate));
        }
        assert_eq!(room.bitrate, LEAST);
    }

    #[test]
    fn nothing_is_read_from_a_way_without_a_camera() {
        let mut room = Room::default();
        let sound = Look {
            time: EVERY,
            sent: 40_000.0,
            queue: 300.0,
            ..Look::default()
        };
        assert_eq!(room.look(sound), None);
        assert_eq!(room.bitrate, f64::from(START));
    }
}
