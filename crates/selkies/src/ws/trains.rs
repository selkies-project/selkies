/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Asking the path of a cut target whether it has widened, by trains of padding, over both
//! transports.
//!
//! A fresh capacity holds a still screen's padding back (`CongestionSteer::holds_padding`), and a
//! probe that met a queue waits out its quiet (`PathProbe`), since padding at the target asks a
//! path that did not change for all it has and stands ahead of the stream. A path that widened
//! meanwhile was left at the cut rate for as long.
//!
//! A train is padding sent at once, read by the time from its first arrival to its last. A hop
//! passes a burst up to its allowance at once whatever its rate, so a short train that crosses
//! fast shows nothing. A run ([`TrainRun`]) therefore sends the next train as one comes in, each
//! longer by [`TrainRun::GROW_S`] of the capacity at most, until the path spreads one: its bytes
//! past the train before came in under [`TrainRun::WIDER`] times the capacity, or a queue it
//! filled dropped some. That train has outrun the allowance by a step or so, which is all the
//! queue a run stands, and the next run, [`PathTrains::EVERY_S`] on, starts at the length that
//! stands [`PathTrains::REST_S`] of it. A train read at the capacity's rate confirms it
//! and limits the climb
//! (`CongestionSteer::read_narrow`).
//!
//! A run that spreads no train up to [`TrainRun::MOST_S`] of the capacity, past the allowances
//! hops are met with, is a path that changed. So is one that ends at the most its transport sends
//! at once ([`TrainTick::most`]), on a path that spread a shorter one before, or whose last runs
//! ended on their first train ([`PathTrains::TOLD`]). On any other such a
//! run says less, and the capacity is only doubted: a probe may ask past it as past an old one.
//!
//! A train stands ahead of what the stream sends next. A screen that has gone still sends nothing
//! more and is asked for at that pace; beside a stream that sends, each run the path spreads
//! doubles the wait for the next, until a cut starts it over, but for a climb the last reading
//! holds back.
//!
//! The rate a queue cut a target from is asked for apart from those runs, once the queue is gone
//! (`ws::owed`): two segments first ([`TrainRun::asks`]), then what a transport sends at
//! once, which a path that carries the rate passes in a few milliseconds. That it carried it a
//! moment ago stands in for the length a run of the others needs.
//!
//! The trains only allow the climb: the target still rises on what the path sustains, and the
//! next run waits [`PathTrains::QUIET_S`], doubling to [`PathProbe::QUIET_MAX_S`] until a target
//! reaches the ceiling.

use log::debug;

use crate::ws::steer::{CongestionSteer, PathProbe};

/// One run of trains over a path holding `capacity` bytes a second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrainRun {
    capacity: f64,
    /// The bytes of the train on its way, and the most a train is sent of.
    pub bytes: usize,
    most: usize,
    /// The bytes and span, in s, of the last train the path did not spread.
    passed: (usize, f64),
    /// Whether it asks for a rate (`asks`), and not for what a burst allowance hides.
    asks: bool,
}

/// What a run does once a train is in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrainStep {
    /// Send the run's next train, of `TrainRun::bytes`.
    Send,
    End(TrainEnd),
}

/// How a run ended: the bytes asked of its last train and the bytes it came in with, the seconds
/// from its first arrival to its last, and whether the path spread it, with the last train it did
/// not; or whether it went to `MOST_S`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrainEnd {
    asked: usize,
    bytes: usize,
    span_s: f64,
    spread: bool,
    passed: (usize, f64),
    whole: bool,
}

impl TrainEnd {
    /// The rate the run's last train crossed at, in kbps, where the path spread none.
    pub fn crossed_kbps(&self) -> Option<f64> {
        (!self.spread).then(|| self.bytes as f64 / 125.0 / self.span_s)
    }
}

impl TrainRun {
    /// The first train that asks a path for a rate (`asks`), two segments; how long the longest
    /// stands at that rate; the share of the rate it has to cross at, and how much later its end
    /// may come for a path that delivers unevenly, or a frame between its two pings.
    pub const ASK_LEAST: usize = 2 * 1448;
    pub const ASK_S: f64 = 0.02;
    pub const ASK_SHARE: f64 = 0.5;
    pub const ASK_SLACK_S: f64 = 0.005;

    /// The run that asks a path whether it carries `kbps`, no train of it over `most` bytes. The
    /// first train ends it on a path that carries far less, which it stands in for as short a time
    /// as tells; behind one that passed goes the longest, whose crossing is the answer.
    pub fn asks(kbps: f64, most: usize) -> TrainRun {
        TrainRun {
            capacity: kbps * 125.0 * Self::ASK_SHARE,
            bytes: Self::ASK_LEAST,
            most: ((kbps * 125.0 * Self::ASK_S) as usize)
                .min(most)
                .max(Self::ASK_LEAST),
            passed: (0, 0.0),
            asks: true,
        }
    }

    /// Whether the run asks for a rate (`asks`).
    pub fn for_a_rate(&self) -> bool {
        self.asks
    }

    pub const GROW_S: f64 = 0.04;
    pub const MOST_S: f64 = 0.3;
    pub const WIDER: f64 = 3.0;

    /// Take a train of `bytes` in, its last arrival `span_s` behind its first.
    pub fn arrived(&mut self, bytes: usize, span_s: f64) -> TrainStep {
        debug!("Path trains: {bytes} B over {:.1} ms", span_s * 1_000.0);
        let (passed, passed_s) = self.passed;
        let spread = if self.asks {
            (bytes as f64) < (span_s - Self::ASK_SLACK_S) * self.capacity
        } else {
            (bytes.saturating_sub(passed) as f64)
                < (span_s - passed_s) * self.capacity * Self::WIDER
        };
        // The transport counts a train without what its packets add, a little under what was
        // asked: the length asked for is what grows.
        if spread || self.bytes >= self.most {
            return TrainStep::End(TrainEnd {
                asked: self.bytes,
                bytes,
                span_s,
                spread,
                whole: self.bytes >= (self.capacity * Self::MOST_S) as usize,
                passed: self.passed,
            });
        }
        if self.asks {
            self.bytes = self.most;
            return TrainStep::Send;
        }
        self.passed = (bytes, span_s);
        let step = self.bytes.min((self.capacity * Self::GROW_S) as usize);
        self.bytes = (self.bytes + step).min(self.most);
        TrainStep::Send
    }
}

/// A display's trains.
#[derive(Clone, Debug)]
pub struct PathTrains {
    /// The bytes the next run starts at, just past what the path passes at once, and the last
    /// train it did not spread, as `TrainRun::passed`: once there is one, its allowance is told.
    rest: usize,
    passed: (usize, f64),
    /// Runs in a row whose first train the path spread, all behind a screen that stood still: a hop
    /// had their gaps to gather its allowance in, and it covers no train of that length.
    spread_first: u32,
    /// The run on its way, where this side of the transport keeps it, and how the last ended.
    pub run: Option<TrainRun>,
    pub ended: Option<TrainEnd>,
    next_at: f64,
    quiet_s: f64,
    /// Until when a run waits beside a stream that sends, and how long the next one will.
    beside_at: f64,
    beside_s: f64,
    /// The least round trip of the pings ahead of trains, in s, whether the last came back late
    /// (`answered`), and how long the next run waits for it if so.
    least_rtt_s: f64,
    late: bool,
    late_s: f64,
}

impl Default for PathTrains {
    fn default() -> Self {
        PathTrains {
            rest: 0,
            passed: (0, 0.0),
            spread_first: 0,
            run: None,
            ended: None,
            next_at: 0.0,
            quiet_s: Self::QUIET_S,
            beside_at: 0.0,
            beside_s: Self::EVERY_S,
            least_rtt_s: f64::INFINITY,
            late: false,
            late_s: Self::EVERY_S,
        }
    }
}

/// What a tick reads of a display for its trains.
#[derive(Clone, Copy, Debug)]
pub struct TrainTick {
    /// The target the steer just set, and the configured one, in kbps.
    pub target_kbps: f64,
    pub ceiling_kbps: f64,
    /// What the stream itself sent over the tick, as [`PathProbe::rate_bps`].
    pub content_bps: Option<f64>,
    /// The queue the tick read, as `SteerTick::queue_s`.
    pub queue_s: f64,
    /// Whether a probe pads the stream now, which asks the path itself.
    pub padded: bool,
    /// How long the way back holds what the page sends, in s, as its acks tell
    /// (`Client::held_back`), where a run is read by what crosses it (`PathTrains::answered`).
    pub back_s: f64,
    /// Whether a train is read by its own packets' arrivals, as a peer's is, and not by two pongs.
    /// Such a reading is told a still screen's path by: it confirms the capacity, and a run waits
    /// `ARRIVALS_EVERY_S`, a train there standing ahead of nothing but audio, for `REST_S`.
    pub arrivals: bool,
    /// The least bytes the transport makes a train of, and the most it sends at once.
    pub least: usize,
    pub most: usize,
    /// The tick's monotonic time.
    pub now: f64,
}

impl PathTrains {
    pub const LEAST_S: f64 = 0.02;
    pub const EVERY_S: f64 = 5.0;
    pub const ARRIVALS_EVERY_S: f64 = 1.0;
    /// The spread a run's first train is cut to: a train stands ahead of whatever comes next.
    pub const REST_S: f64 = 0.015;
    /// How far a ping's pong may be late for the train behind it to be read.
    pub const LATE_S: f64 = 0.01;
    /// How long a run is waited for, a train of it lost.
    pub const LOST_S: f64 = 5.0;
    pub const QUIET_S: f64 = 60.0;
    /// How many first trains a path spreads in a row before one it passes shows it wider.
    pub const TOLD: u32 = 2;
    /// The share of its target a stream leaves unsent for a train to follow it.
    pub const CONTENT_SHARE: f64 = 0.9;
    /// The share of its target a still screen stays under.
    pub const STILL_SHARE: f64 = 0.05;

    /// A train of the run kept here came in: the bytes of the next to send, if any.
    pub fn arrived(&mut self, bytes: usize, span_s: f64) -> Option<usize> {
        let run = self.run.as_mut()?;
        match run.arrived(bytes, span_s) {
            TrainStep::Send => Some(run.bytes),
            TrainStep::End(end) => {
                self.run = None;
                self.ended = Some(end);
                None
            }
        }
    }

    /// A train went between two pings, whose pongs came back `span_s` apart, the first `rtt_s`
    /// after its ping; `opening_s` is the round trip of the socket's opening ping. The bytes of
    /// the next train to send, if any.
    ///
    /// The pongs cross the way back too, and a queue there hands both back together however far
    /// apart the train held them, as does a browser that answers two pings with one pong. It
    /// holds the first back by no less than it takes from the span, so a pong that is late by
    /// `LATE_S` past the least round trip reads nothing and ends the run, and any less counts
    /// toward the span. Each run it ends doubles the wait for the next: while the way back stays
    /// queued a train asks nothing, and only stands in the path.
    pub fn answered(
        &mut self,
        bytes: usize,
        span_s: f64,
        rtt_s: f64,
        opening_s: Option<f64>,
    ) -> Option<usize> {
        self.least_rtt_s = self
            .least_rtt_s
            .min(rtt_s)
            .min(opening_s.unwrap_or(f64::INFINITY));
        let late_s = rtt_s - self.least_rtt_s;
        if late_s > Self::LATE_S {
            debug!(
                "Path trains: no reading, a pong {:.0} ms late",
                late_s * 1_000.0
            );
            self.run = None;
            self.late = true;
            return None;
        }
        self.late_s = Self::EVERY_S;
        self.arrived(bytes, span_s + late_s)
    }

    /// Whether a pong of the last train came back too late to read it, once.
    pub fn take_late(&mut self) -> bool {
        std::mem::take(&mut self.late)
    }

    /// The trains as they start, but for what outlasts a path's queue.
    fn anew(&self) -> PathTrains {
        PathTrains {
            next_at: self.next_at,
            quiet_s: self.quiet_s,
            least_rtt_s: self.least_rtt_s,
            late: self.late,
            late_s: self.late_s,
            ..PathTrains::default()
        }
    }

    /// One tick: the run to start, if any, and where the last one showed the path widened, its
    /// probe free to go, whether its reading was sound. `steer` takes what a sound one read for its
    /// capacity, and has the one it holds doubted by any other.
    pub fn tick(
        &mut self,
        steer: &mut CongestionSteer,
        tick: TrainTick,
    ) -> (Option<TrainRun>, Option<bool>) {
        let TrainTick {
            target_kbps,
            ceiling_kbps,
            content_bps,
            queue_s,
            padded,
            back_s,
            arrivals,
            least,
            most,
            now,
        } = tick;
        if target_kbps >= ceiling_kbps {
            *self = PathTrains {
                least_rtt_s: self.least_rtt_s,
                ..PathTrains::default()
            };
            return (None, None);
        }
        if std::mem::take(&mut self.late) {
            self.late_s = (self.late_s * 2.0).min(PathProbe::QUIET_MAX_S);
            self.next_at = now + self.late_s;
        }
        let ended = self.ended.take();
        if queue_s > 0.0 || steer.holding(now) {
            *self = self.anew();
            return (None, None);
        }
        if padded {
            return (None, None);
        }
        let capacity = steer.capacity_kbps.unwrap_or(0.0).max(target_kbps) * 125.0;
        let share = content_bps.map_or(1.0, |content| content / (target_kbps * 1_000.0));
        let still = share < Self::STILL_SHARE;
        if let Some(end) = ended {
            let every_s = if arrivals && still {
                Self::ARRIVALS_EVERY_S
            } else {
                Self::EVERY_S
            };
            self.next_at = self.next_at.min(now + every_s);
            if end.spread {
                self.spread_first = if arrivals && still && end.passed.0 == 0 {
                    self.spread_first + 1
                } else {
                    0
                };
                if arrivals && end.span_s > 0.0 {
                    let bytes = end.bytes.saturating_sub(end.passed.0) as f64;
                    let span_s = (end.span_s - end.passed.1).max(1e-6);
                    steer.read_narrow(bytes / 125.0 / span_s, target_kbps, now);
                }
                if !still {
                    // A climb this reading holds back waits on the next one.
                    if steer.limited {
                        self.beside_at = now + Self::EVERY_S;
                    } else {
                        self.beside_at = now + self.beside_s;
                        self.beside_s *= 2.0;
                    }
                }
                let rest = end.asked as f64 - (end.span_s - Self::REST_S) * capacity;
                let least = end.passed.0 as f64 + Self::REST_S * capacity;
                self.rest = (rest.max(least) as usize).min(end.asked);
                self.passed = end.passed;
            } else {
                let sound = self.passed.0 > 0 || end.whole || self.spread_first >= Self::TOLD;
                let kbps = end.bytes as f64 / 125.0 / end.span_s;
                debug!(
                    "Path trains: the path widened, {} B crossed it at {kbps:.0} kbps{}",
                    end.bytes,
                    if sound {
                        ""
                    } else {
                        ", or passes that at once"
                    }
                );
                *self = PathTrains {
                    next_at: now + self.quiet_s,
                    quiet_s: (self.quiet_s * 2.0).min(PathProbe::QUIET_MAX_S),
                    ..self.anew()
                };
                if sound {
                    steer.widen(kbps * CongestionSteer::HEADROOM, now);
                } else {
                    steer.doubt_capacity();
                }
                return (None, Some(sound));
            }
        }
        let waits = if still {
            self.next_at
        } else {
            self.next_at.max(self.beside_at)
        };
        // Below that rate the shortest train would stand longer than a run's step.
        let slow = least as f64 > capacity * 1.5 * TrainRun::GROW_S;
        if slow || back_s > Self::LATE_S || share >= Self::CONTENT_SHARE || now < waits {
            return (None, None);
        }
        self.next_at = now + Self::LOST_S;
        let most = most.min((capacity * TrainRun::MOST_S) as usize).max(1);
        let run = TrainRun {
            capacity,
            bytes: self
                .rest
                .max((capacity * Self::LEAST_S) as usize)
                .max(least)
                .min(most),
            most,
            passed: self.passed,
            asks: false,
        };
        (Some(run), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a socket and a peer send at once (`ws::link::TRAIN_MOST`, `webrtc::tunables`).
    const SOCKET: (usize, usize) = (1_200, 11_584);
    const PEER: (usize, usize) = (2_400, 40_000);

    /// A path asked for `until` seconds over a cut target of `held` kbps, by ticks half a second
    /// apart.
    struct Hop<'a> {
        held: f64,
        /// Its rate in kbps, the burst it passes at once, and the queue it holds before it drops,
        /// in bytes.
        kbps: &'a dyn Fn(f64) -> f64,
        allowance: f64,
        buffer: f64,
        /// The share of its target the stream sends. Over half of it, the hop is left no burst to
        /// pass.
        content: &'a dyn Fn(f64) -> f64,
        /// Over a socket, how late the way back hands the first pong over at the moment; what the
        /// train held the second back by is lost in that.
        late_s: Option<&'a dyn Fn(f64) -> f64>,
        /// How late the page's acks say they came.
        back_s: f64,
        least_most: (usize, usize),
    }

    const STEADY: Hop = Hop {
        held: 800.0,
        kbps: &|_| 1000.0,
        allowance: 0.0,
        buffer: 64_000.0,
        content: &|_| 0.0,
        late_s: None,
        back_s: 0.0,
        least_most: PEER,
    };

    /// Every train's time and bytes, and when the path was taken for widened, with
    /// the capacity then in kbps or `None` where it was only doubted.
    #[derive(Debug, Default)]
    struct Asked {
        sent: Vec<(f64, usize)>,
        widened: Vec<(f64, Option<f64>)>,
    }

    impl Asked {
        fn sound(&self) -> Vec<f64> {
            self.widened
                .iter()
                .filter_map(|(at, kbps)| kbps.map(|_| *at))
                .collect()
        }
    }

    impl Hop<'_> {
        fn ask(&self, until: f64) -> Asked {
            let mut trains = PathTrains::default();
            let (mut asked, mut now) = (Asked::default(), 0.0);
            while now < until {
                let mut steer = CongestionSteer::default();
                let (run, read) = trains.tick(
                    &mut steer,
                    TrainTick {
                        target_kbps: self.held,
                        ceiling_kbps: 1_000_000.0,
                        content_bps: Some((self.content)(now) * self.held * 1_000.0),
                        queue_s: 0.0,
                        padded: false,
                        back_s: self.back_s,
                        arrivals: self.least_most == PEER,
                        least: self.least_most.0,
                        most: self.least_most.1,
                        now,
                    },
                );
                if let Some(sound) = read {
                    let kbps = steer.capacity_kbps.filter(|_| steer.widened());
                    assert_eq!(kbps.is_some(), sound);
                    asked.widened.push((now, kbps));
                }
                trains.run = run.or(trains.run);
                let mut next = run.map(|run| run.bytes);
                while let Some(bytes) = next {
                    let burst = if (self.content)(now) > 0.5 {
                        0.0
                    } else {
                        self.allowance
                    };
                    let queue = (bytes as f64 - burst).max(0.0);
                    let queued_s = queue / ((self.kbps)(now) * 125.0);
                    asked.sent.push((now, bytes));
                    let span_s = if queue > self.buffer {
                        f64::INFINITY
                    } else {
                        queued_s.max(0.000_25)
                    };
                    // Counted without its packets' headers.
                    let counted = bytes - bytes / 50;
                    next = match self.late_s {
                        Some(late_s) => {
                            let late_s = late_s(now);
                            let span_s = (span_s - late_s).max(0.001);
                            trains.answered(counted, span_s, 0.1 + late_s, Some(0.1))
                        }
                        None => trains.arrived(counted, span_s),
                    };
                }
                now += 0.5;
            }
            asked
        }
    }

    /// What a run that asks for 8000 kbps sends and ends on, over a path that carries `kbps` and
    /// brings the last byte of a train `uneven_s` late.
    fn asked(kbps: f64, uneven_s: f64) -> (Vec<usize>, Option<f64>) {
        let (mut run, mut sent) = (TrainRun::asks(8000.0, 8 * 1448), Vec::new());
        loop {
            sent.push(run.bytes);
            let span_s = run.bytes as f64 / 125.0 / kbps + uneven_s;
            if let TrainStep::End(end) = run.arrived(run.bytes, span_s) {
                return (sent, end.crossed_kbps());
            }
        }
    }

    #[test]
    fn a_path_is_asked_for_a_rate_with_two_segments_and_answers_with_the_longest_train() {
        for uneven_s in [0.0, 0.006] {
            let (sent, crossed) = asked(50_000.0, uneven_s);
            assert_eq!(sent, [2 * 1448, 8 * 1448], "{uneven_s}");
            assert!(
                crossed.is_some_and(|kbps| kbps > 9_500.0),
                "{uneven_s}: {crossed:?}"
            );
        }
        for kbps in [250.0, 1_000.0, 2_000.0] {
            let (sent, crossed) = asked(kbps, 0.0);
            assert_eq!((sent, crossed), (vec![2 * 1448], None), "{kbps}");
        }
        // One that carries over half of it says how much.
        let (_, crossed) = asked(5_000.0, 0.0);
        assert!(
            crossed.is_some_and(|kbps| (kbps - 5_000.0).abs() < 1.0),
            "{crossed:?}"
        );
    }

    /// A path that stays as the cut left it is never taken for widened, whatever burst up to a
    /// quarter second of its rate its hop passes at once, nor as the stream beside the trains
    /// comes and goes; no train is longer than the allowance by more than half again their step,
    /// and once it is told a run is seldom more than one train.
    #[test]
    fn a_hops_burst_is_not_taken_for_a_wider_path() {
        let ends = |at: f64| if at % 60.0 < 30.0 { 0.8 } else { 0.0 };
        for allowance in [0.0, 1_500.0, 3_000.0, 4_500.0, 10_000.0, 25_000.0] {
            for content in [&|_| 0.4, &ends] as [&dyn Fn(f64) -> f64; 2] {
                let asked = Hop {
                    allowance,
                    content,
                    ..STEADY
                }
                .ask(600.0);
                assert_eq!(asked.widened, vec![], "{allowance} B at once");
                if content(0.0) > 0.0 && content(30.0) > 0.0 {
                    assert!(asked.sent.len() <= 14, "a busy stream's runs thin out");
                }
                let most = asked.sent.iter().map(|s| s.1).max().unwrap() as f64;
                assert!(
                    most - allowance <= 1.5 * TrainRun::GROW_S * STEADY.held * 125.0,
                    "{most} B over {allowance}"
                );
                let settled = asked.sent.iter().filter(|s| s.0 >= 60.0).count();
                // Half the time behind a screen that stands still, by ticks half a second apart.
                let runs = 540.0 / 2.0 / (PathTrains::ARRIVALS_EVERY_S + 0.5);
                assert!(settled as f64 <= 1.1 * runs, "{settled} in {runs} runs");
            }
        }
    }

    /// A path that widened is found by the next run, at ten and fifty megabits a second as at
    /// one, through a buffer of 64 kB that no train overflows; a stream that fills its target
    /// asks itself.
    #[test]
    fn a_widened_path_is_found_by_the_next_run() {
        for (held, wide) in [(800.0, 20.0), (9_000.0, 10.0), (45_000.0, 5.0)] {
            let kbps = |at: f64| held / 0.9 * if at < 60.0 { 1.0 } else { wide };
            for allowance in [0.0, 3_000.0, 25_000.0] {
                let asked = Hop {
                    held,
                    kbps: &kbps,
                    allowance,
                    ..STEADY
                }
                .ask(70.0);
                assert!(
                    matches!(asked.widened[..], [(at, _)] if (60.0..=66.0).contains(&at)),
                    "{held} kbps, {allowance} B at once: {:?}",
                    asked.widened
                );
                assert!(asked.sent.iter().all(|s| s.1 <= PEER.1));
            }
            let content = &|_| 0.95;
            let asked = Hop {
                held,
                kbps: &kbps,
                content,
                ..STEADY
            }
            .ask(70.0);
            assert!(asked.sent.is_empty());
        }
    }

    /// A train its hop dropped part of is a path that carries no more, and a rate the shortest
    /// train would stand on for longer than a run's step is not asked at all.
    #[test]
    fn a_train_that_overflows_or_stands_long_shows_no_wider_path() {
        let asked = Hop {
            held: 9_000.0,
            kbps: &|_| 10_000.0,
            buffer: 8_000.0,
            ..STEADY
        }
        .ask(120.0);
        assert!(!asked.sent.is_empty() && asked.widened.is_empty());
        let asked = Hop {
            held: 200.0,
            kbps: &|_| 220.0,
            ..STEADY
        }
        .ask(120.0);
        assert!(asked.sent.is_empty());
    }

    /// Where the transport sends no train a hop's allowance could not cover, one the path spread
    /// before is sound, and any other only has the capacity doubted, once a quiet, longer each
    /// time: at a high rate as over a socket.
    #[test]
    fn a_train_an_allowance_may_cover_tells_no_rate() {
        let kbps = |at: f64| if at < 60.0 { 1000.0 } else { 20_000.0 };
        let asked = Hop {
            kbps: &kbps,
            allowance: 3_000.0,
            least_most: SOCKET,
            ..STEADY
        }
        .ask(70.0);
        assert_eq!(asked.sound().len(), 1, "{:?}", asked.widened);
        let covered = [
            Hop {
                allowance: 25_000.0,
                least_most: SOCKET,
                ..STEADY
            },
            Hop {
                held: 45_000.0,
                kbps: &|_| 50_000.0,
                allowance: 60_000.0,
                ..STEADY
            },
        ];
        for hop in covered {
            let asked = hop.ask(700.0);
            assert!(asked.sound().is_empty(), "{:?}", asked.widened);
            let at: Vec<f64> = asked.widened.iter().map(|w| w.0).collect();
            let gaps: Vec<f64> = at.windows(2).map(|w| w[1] - w[0]).collect();
            assert!(
                gaps.len() >= 2 && gaps[0] >= PathTrains::QUIET_S && gaps[1] >= 1.8 * gaps[0],
                "{at:?}"
            );
        }
    }

    /// A still screen's trains, read by their arrivals: at the capacity's rate they keep it fresh,
    /// so that no padding climbs past it, and one passed at once where the path spread two of its
    /// length shows it wider. One spread behind a stream that sent tells no allowance.
    #[test]
    fn a_path_read_as_narrow_stays_read_and_is_found_wide() {
        let end = |bytes: usize, span_s: f64, spread: bool| TrainEnd {
            asked: bytes,
            bytes,
            span_s,
            spread,
            passed: (0, 0.0),
            whole: false,
        };
        let tick = |now: f64, content: f64| TrainTick {
            target_kbps: 14_700.0,
            ceiling_kbps: 40_000.0,
            content_bps: Some(content),
            queue_s: 0.0,
            padded: false,
            back_s: 0.0,
            arrivals: true,
            least: PEER.0,
            most: PEER.1,
            now,
        };
        for (content, sound) in [(0.0, true), (7_000_000.0, false)] {
            let (mut trains, mut steer) = (PathTrains::default(), CongestionSteer::default());
            steer.widen(17_300.0, 0.0);
            for i in 1..=40 {
                let now = 2.0 * f64::from(i);
                trains.ended = Some(end(35_689, 0.0142, true));
                assert_eq!(trains.tick(&mut steer, tick(now, content)).1, None);
                assert!(steer.holds_padding(16_000.0, now), "at {now} s");
            }
            trains.ended = Some(end(38_766, 0.003, false));
            assert_eq!(trains.tick(&mut steer, tick(82.0, content)).1, Some(sound));
            assert!(!steer.holds_padding(16_000.0, 82.0));
        }
        // A path half again as wide is left to the probe.
        let mut steer = CongestionSteer::default();
        steer.widen(17_300.0, 0.0);
        steer.read_narrow(26_000.0, 16_000.0, 61.0);
        assert!(!steer.holds_padding(16_000.0, 61.0));
    }

    /// A run that only has the capacity doubted is told from a sound one before it, on whose word
    /// the steer goes on climbing.
    #[test]
    fn a_doubt_behind_a_sound_reading_is_not_another() {
        let (mut trains, mut steer) = (PathTrains::default(), CongestionSteer::default());
        for (now, whole) in [(1.0, true), (2.0, false)] {
            trains.ended = Some(TrainEnd {
                asked: 30_000,
                bytes: 30_000,
                span_s: 0.01,
                spread: false,
                passed: (0, 0.0),
                whole,
            });
            let tick = TrainTick {
                target_kbps: 800.0,
                ceiling_kbps: 8_000.0,
                content_bps: Some(0.0),
                queue_s: 0.0,
                padded: false,
                back_s: 0.0,
                arrivals: false,
                least: PEER.0,
                most: PEER.1,
                now,
            };
            assert_eq!(trains.tick(&mut steer, tick), (None, Some(whole)));
            assert!(steer.widened());
        }
    }

    /// A way back that queues holds the pongs of a train's pings until both come back together,
    /// however far apart the train held them: a path that stays narrow is never taken for
    /// widened by it, however long the queue there and whether it stands or comes and goes.
    #[test]
    fn a_queued_way_back_does_not_widen_the_path() {
        let ways: [&dyn Fn(f64) -> f64; 5] = [
            &|_| 0.3,
            &|_| 0.012,
            &|_| 0.008,
            &|at| if at % 20.0 < 10.0 { 0.2 } else { 0.0 },
            &|at| (at * 0.37).fract() * 0.05,
        ];
        for (nth, late_s) in ways.into_iter().enumerate() {
            for allowance in [0.0, 3_000.0] {
                let asked = Hop {
                    allowance,
                    late_s: Some(late_s),
                    least_most: SOCKET,
                    ..STEADY
                }
                .ask(600.0);
                assert!(!asked.sent.is_empty());
                assert_eq!(asked.widened, vec![], "way {nth}, {allowance} B at once");
                if nth == 0 {
                    assert!(asked.sent.len() <= 7, "it asks ever less: {:?}", asked.sent);
                }
            }
        }
        // Where the page's acks tell of the queue, no train goes at all.
        let told = Hop {
            back_s: 0.3,
            least_most: SOCKET,
            ..STEADY
        }
        .ask(600.0);
        assert!(told.sent.is_empty());
        // A queue there that comes and goes hides a path that did widen for a while only.
        let asked = Hop {
            kbps: &|at| if at < 60.0 { 1000.0 } else { 20_000.0 },
            late_s: Some(&|at| if at < 90.0 { 0.2 } else { 0.0 }),
            allowance: 3_000.0,
            least_most: SOCKET,
            ..STEADY
        }
        .ask(200.0);
        assert!(!asked.widened.is_empty(), "{:?}", asked.sent);
    }
}
