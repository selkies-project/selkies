/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What of the camera the server has not read yet, and for how long.
//!
//! The server echoes a ping (`_sent,<n>`) in its turn, so one put ahead of a frame says as it comes
//! back how long what was sent before it still waited, and on a link that keeps the order that all of
//! that was read. Behind the frame it would count the time the frame itself takes on a narrow link.
//! What lies in this device's buffers counts as what lies in a router does, on every system alike. The
//! time over the least of the last [`FLOOR`] is the queue [`Room`] is told of.
//!
//! One packet that is lost and sent again makes an echo late as well, on a link with all the room
//! there is. So a queue is one that two pings in a row have met, or one too deep for that.
//!
//! The way back is in that time too. The server holds the queue of its picture short by itself, and
//! where one stands there all the same it is not answered for ever ([`Room`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::room::{DEEP, EVERY, Look, QUEUE_MS, Room};

/// The first number of these pings; the others of a session stay below it.
const PINGS: u64 = 1 << 52;
/// How far back the least time is looked for.
const FLOOR: Duration = Duration::from_secs(30);
/// How far past the least an answer may be before the queue is told without it.
const LATE: Duration = Duration::from_millis(200);
/// Without a frame for so long the camera was off, and the measure begins anew.
const PAUSE: Duration = Duration::from_secs(1);

/// A ping that is on its way.
#[derive(Clone, Copy)]
struct Asked {
    number: u64,
    at: Instant,
    /// The bytes of the camera written before it.
    written: u64,
}

/// What a frame that is to be written calls for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Calls {
    /// The number of a ping to send right ahead of it.
    pub ping: Option<u64>,
    /// The bitrate the camera is to have from here on.
    pub bitrate: Option<u32>,
}

/// What one connection knows of the camera's way to the server.
pub struct Unread {
    /// Whether the echo says that the frames before the ping were read.
    in_order: bool,
    room: Room,
    written: u64,
    asked: Option<Asked>,
    /// When the last ping was sent, and when the last look was, each with the bytes written by then.
    before: (Instant, u64),
    looked: Instant,
    /// The bytes known to be read, and since when.
    read: (Instant, u64),
    times: VecDeque<(Instant, Duration)>,
    /// How long the last answer took, and when the last frame was written.
    took: Duration,
    wrote: Instant,
    /// The last ping, where it was late and no queue was made of it yet.
    late: Option<u64>,
    next: u64,
}

impl Unread {
    pub fn new(in_order: bool, now: Instant) -> Self {
        Self {
            in_order,
            room: Room::default(),
            written: 0,
            asked: None,
            before: (now, 0),
            looked: now,
            read: (now, 0),
            times: VecDeque::new(),
            took: Duration::ZERO,
            wrote: now,
            late: None,
            next: PINGS,
        }
    }

    /// Notes that a frame of `bytes` is written now, behind the ping this may call for.
    pub fn writes(&mut self, bytes: usize, now: Instant) -> Calls {
        // Where an answer is still to come, it is the way that took no frame.
        if now - std::mem::replace(&mut self.wrote, now) > PAUSE && self.asked.is_none() {
            self.took = Duration::ZERO;
            self.looked = now;
            (self.read, self.before) = ((now, self.written), (now, self.written));
        }
        let mut calls = Calls::default();
        if let Some(asked) = self.asked {
            let age = now - asked.at;
            let floor = self.floor().unwrap_or(age);
            // An answer that is no later yet than the last says nothing new.
            if age > self.took.max(floor + LATE) && now - self.looked >= EVERY {
                calls.bitrate = self.look(asked.number, age - floor, None, now);
            }
        } else if now - self.before.0 >= EVERY {
            self.asked = Some(Asked {
                number: self.next,
                at: now,
                written: self.written,
            });
            calls.ping = Some(self.next);
            self.next += 1;
        }
        self.written += bytes as u64;
        calls
    }

    /// Takes in an echo; whether it was one of these pings', and the bitrate the camera is to have.
    pub fn echoed(&mut self, number: u64, now: Instant) -> (bool, Option<u32>) {
        if number < PINGS {
            return (false, None);
        }
        let Some(asked) = self.asked.take_if(|asked| asked.number == number) else {
            return (true, None);
        };
        let took = now - asked.at;
        self.took = took;
        self.times.push_back((now, took));
        while self.times.len() > 1 && now - self.times[0].0 > FLOOR {
            self.times.pop_front();
        }
        let floor = self.floor().unwrap_or(took);
        let (since, read) = std::mem::replace(&mut self.read, (now, asked.written));
        let came = rate(asked.written - read, now - since);
        let bitrate = self.look(number, took - floor, came.filter(|_| self.in_order), now);
        self.before = (asked.at, asked.written);
        (true, bitrate)
    }

    fn floor(&self) -> Option<Duration> {
        self.times.iter().map(|(_, took)| *took).min()
    }

    /// Has the room look at the queue that the ping `number` met.
    fn look(
        &mut self,
        number: u64,
        queue: Duration,
        came: Option<f64>,
        now: Instant,
    ) -> Option<u32> {
        let sent = rate(self.written - self.before.1, now - self.before.0);
        let time = now - std::mem::replace(&mut self.looked, now);
        let look = Look {
            time,
            sent: sent.unwrap_or(0.0),
            came,
            queue: queue.as_secs_f64() * 1000.0,
            ..Look::default()
        };
        log::debug!("the way of the camera: {look:?}");
        if (QUEUE_MS..DEEP).contains(&look.queue)
            && !self.room.answers()
            && self.late.is_none_or(|late| late == number)
        {
            self.late = Some(number);
            return None;
        }
        self.late = None;
        self.room.look(look)
    }
}

/// Bits a second.
fn rate(bytes: u64, time: Duration) -> Option<f64> {
    (!time.is_zero()).then(|| bytes as f64 * 8.0 / time.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::START;

    /// A camera at 30 pictures a second on a link of `rate` bits a second and 20 ms, for `seconds`:
    /// how long what is written then waits, and the bitrate, by the picture. Of a thousand echoes
    /// `late` come 60 to 400 ms later than that, as after a loss.
    fn over(in_order: bool, link: f64, seconds: u32, late: u32) -> (Vec<Duration>, Vec<f64>) {
        let mut seed = 1_u32;
        let mut chance = |of: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 12) % of
        };
        let begun = Instant::now();
        let mut unread = Unread::new(in_order, begun);
        let mut bitrate = f64::from(START);
        let mut free = begun;
        let mut echo: Option<(u64, Instant)> = None;
        let (mut waits, mut rates) = (Vec::new(), Vec::new());
        for picture in 0..seconds * 30 {
            let now = begun + Duration::from_secs(1) * picture / 30;
            if let Some((number, _)) = echo.take_if(|(_, at)| *at <= now) {
                let (ours, named) = unread.echoed(number, now);
                assert!(ours);
                bitrate = named.map_or(bitrate, f64::from);
            }
            // Few and large, as an encoder has them that leaves pictures out.
            let bytes = (bitrate.min(2_500_000.0) / 30.0 / 8.0) as usize;
            let bytes = if picture % 4 == 0 { bytes * 4 } else { 0 };
            if bytes == 0 {
                continue;
            }
            let calls = unread.writes(bytes, now);
            bitrate = calls.bitrate.map_or(bitrate, f64::from);
            free = free.max(now);
            waits.push(free - now);
            rates.push(bitrate.min(2_500_000.0));
            if let Some(number) = calls.ping {
                let more = if chance(1000) < late {
                    60 + chance(340)
                } else {
                    0
                };
                echo = Some((number, free + Duration::from_millis(u64::from(20 + more))));
            }
            free += Duration::from_secs_f64(bytes as f64 * 8.0 / link);
        }
        (waits, rates)
    }

    #[test]
    fn a_wide_link_carries_the_whole_camera() {
        for in_order in [true, false] {
            let (_, rates) = over(in_order, 100_000_000.0, 20, 0);
            assert_eq!(rates.last(), Some(&2_500_000.0));
        }
    }

    #[test]
    fn echoes_that_a_loss_made_late_wear_nothing_down() {
        for (late, least) in [(30, 2_300_000.0), (100, 2_000_000.0)] {
            for in_order in [true, false] {
                let (_, rates) = over(in_order, 100_000_000.0, 900, late);
                let full = rates.iter().position(|rate| *rate >= 2_500_000.0);
                assert!(full.is_some_and(|at| at < 40 * 8), "{late}: {full:?}");
                let mean = rates.iter().sum::<f64>() / rates.len() as f64;
                assert!(mean > least, "{late}, {in_order}: {mean}");
            }
        }
    }

    #[test]
    fn little_waits_on_a_narrow_one() {
        for in_order in [true, false] {
            let (mut waits, rates) = over(in_order, 1_500_000.0, 120, 0);
            waits.sort();
            let [half, most] = [waits.len() / 2, waits.len() * 95 / 100].map(|at| waits[at]);
            assert!(half < Duration::from_millis(60), "{half:?}");
            assert!(most < Duration::from_millis(150), "{most:?}");
            let mean = rates.iter().sum::<f64>() / rates.len() as f64;
            assert!(mean > 800_000.0, "{mean}");
        }
    }

    #[test]
    fn an_echo_of_another_ping_is_left_to_its_owner() {
        let now = Instant::now();
        let mut unread = Unread::new(true, now);
        assert_eq!(unread.echoed(7, now), (false, None));
        let ping = unread.writes(1000, now + EVERY).ping.expect("a ping");
        assert_eq!(
            unread.writes(1000, now + EVERY * 2).ping,
            None,
            "one at a time"
        );
        assert_eq!(unread.echoed(ping + 1, now + EVERY * 2), (true, None));
    }
}
