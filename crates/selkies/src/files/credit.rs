/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The window of an upload its page sends on credit ([`Credit`]): how many bytes the page may
//! have out, from when each of its messages left and arrived. It is fed the time and does no
//! I/O; the socket is [`crate::files::upload_socket`]'s.
//!
//! A sender keeps a path full by having out what the path carries in one round trip, and every
//! byte past that stands in its slowest hop's queue. The page never has more out than the limit
//! it was last told, so what it has out is held whatever its kernel, this host's, or a proxy
//! between them would buffer. The window is read a round at a time, a round being what was out
//! when the last one ended:
//!
//! - **Steady**, it is the rate the round arrived at times the least round trip plus
//!   [`Credit::STANDING_S`], the queue it means to keep so that the hop never runs dry, and plus
//!   what credit took longer than the least on its way back to the page and out again. The rate
//!   and the least round trip do not depend on the window while the hop is full, so a queue that
//!   stands, or a link that slowed, is out of the next round's window whole rather than cut from
//!   it by a share. A round that found next to no queue may have left room, and the window grows:
//!   by [`Credit::STEP_S`] of the rate, and by twice that every other round that goes on finding
//!   none, since what a round shows is what the window was a round trip before. What credit comes
//!   back later than the window was sized for is added as it is seen, not a round later.
//! - **On a path that jitters** there is a delay the least round trip does not show, and a window
//!   without it carries less, which sizes the next one smaller still, and no round is without a
//!   queue for the window to grow after. So there the window is moved to see ([`Jitter`]): a
//!   delay that follows it is a queue, and one that does not is the path's own and belongs in
//!   the window. It grows as long as the delay stays and the least of a round does not rise,
//!   which a queue raises and jitter does not. Nor is it cut below what carried the fastest
//!   round of late while a round's queue is small enough to be jitter.
//! - **At the start** it doubles a round trip, and no further than the path was seen to carry: a
//!   round's bytes arrive as a train, spaced by the slowest hop, so the rate within the train is
//!   that hop's from the first round on, long before the window fills it. A short train may
//!   arrive in one wakeup of this end, or between two frames of a call that shares the path, so
//!   its rate bounds the window, with an allowance for the wakeup ([`Credit::WAKE_S`]), but the
//!   trains go on being let out close together until one took long enough to be sure
//!   ([`Credit::SURE_S`]) and arrived slower than it was let out. From then on the window goes
//!   out over the whole round trip. The start ends at a queue, or once two rounds leave the
//!   window where it was.
//!
//! Credit is let out at little more than the rate ([`Credit::PACE`]), so a window that opens at
//! once is no burst in the client's first hop, and the page spends it no faster than
//! [`Credit::page_pace`], so neither is credit that a queue on its way out let go at once. At the
//! start the page alone paces it: a new connection may have few packets out, and a credit past
//! those would wait in this host's kernel and seem late ([`Credit::TOLD`]).
//!
//! Files that follow each other on one socket share its credit, which counts the bytes of all of
//! them: the next one starts at the window the last one found ([`Credit::begin`]).
//!
//! **A path that loses packets** by itself is not held ([`Losses`]). What TCP lets out there is
//! ruled by its losses and not by a hop, so no queue stands for credit to keep away, while its
//! window opens after a loss only as long as there is more to send than it takes, which credit
//! sized by the last rounds is not. Such a socket is let go whole ([`Credit::losses`]) and its
//! sender fills its own buffer, as with a body it posts. Credit keeps the hop's queue short of
//! dropping anything, so a loss under it is the path's own.
//!
//! **Behind a proxy** this end's segments are those of the proxy's leg and tell no such thing. What
//! a loss does there is to hold up the messages behind it, and while that is frequent the window is
//! widened a little ([`Waits`]). It is a window still, since other things hold them up as well.
//!
//! The queue of a message is how much longer than the least its way here took, on the page's
//! stamp, or how much longer than the least its credit took to come back as bytes, whichever is
//! less. The first reads the uplink alone but on two clocks, which drift apart; the second is on
//! one clock but carries the downlink, whose queue is the stream's or a download's. A round's
//! queue is the least of its messages', since jitter only ever adds.

use std::collections::VecDeque;

use super::pacing::Segments;
use crate::ws::uplink::FloorHistory;

/// The payload that fills one full-sized segment with the message's framing and stamp, and TLS's.
const UNIT: usize = 1408;

/// What one round has seen so far.
#[derive(Default)]
struct Round {
    /// When its clock started.
    began: Option<f64>,
    /// When its newest message arrived.
    last: f64,
    /// What arrived since its clock started.
    bytes: usize,
    messages: u32,
    /// The start's train under way and the longest before it.
    train: Train,
    longest: Train,
    /// The least queue read, in seconds, and the sum of what each credit read.
    queue: Option<f64>,
    queues: f64,
    /// The credits that came back, the sum of their round trips, and of what those took over
    /// the least and the uplink's queue, and the most of that.
    returned: u32,
    trips: f64,
    late: f64,
    latest: f64,
}

/// Messages that arrived with no long wait between them.
#[derive(Clone, Copy, Default)]
struct Train {
    messages: u32,
    /// What came after its first messages, and since when.
    bytes: usize,
    began: f64,
    took: f64,
}

/// What a steady round read of the path.
struct Reading {
    /// The bytes a second it arrived at, and how many were out on the average.
    rate: f64,
    used: f64,
    /// The least and the average of its messages' queues, in seconds.
    queue: f64,
    mean: f64,
    standing: f64,
}

/// A move of the window to see whether the delay follows it, in seconds of the rate.
#[derive(Clone, Copy)]
struct Trial {
    by: f64,
    /// The average delay before it.
    mean: f64,
    /// Whether what left before it has still to arrive, and the rounds it may take after that
    /// to be out whole.
    waits: bool,
    tries: u32,
}

/// The delay of the path's own that comes and goes: a round's average holds all of it, and even
/// a round's least some, since packets that keep their order wait for the latest before them.
#[derive(Default)]
struct Jitter {
    /// How much of a round's average delay is the path's own.
    delay: f64,
    /// How far the average is over the least, lately.
    spread: f64,
    /// The least, lately, and the least that has been.
    floor: f64,
    lowest: FloorHistory,
    trial: Option<Trial>,
    /// No window that grows is tried before then.
    rests: f64,
}

impl Jitter {
    /// Less of a spread than this is what any path shows, in seconds.
    const SPREAD_S: f64 = 0.0015;
    /// The least and the most a trial moves the window by, in seconds.
    const TRIAL_S: (f64, f64) = (0.004, 0.02);
    /// A delay that follows a trial by this share of it is a queue: by all of it on a link of
    /// this upload's own, and by its share of the link beside others.
    const FOLLOWS: f64 = 0.35;
    /// How long a window that was found full is left alone, in seconds.
    const REST_S: f64 = 1.0;
    /// How many rounds a trial may take to be out whole.
    const TRIES: u32 = 4;
    /// The most of the average that is the path's own, in spreads.
    const DELAY_SPREADS: f64 = 3.0;
    /// A floor that rose by more spreads than this is a queue, or by more than this in seconds
    /// where there is next to no spread. Jitter leaves the floor where it is, but for messages
    /// that come closer together, which wait for each other the more.
    const RISEN: (f64, f64) = (2.0, 0.004);
    /// Credit this much later than the least, in seconds, is held up behind something else, and
    /// what is out then is no reading of the path.
    const LATE_S: f64 = 0.03;

    /// Take in a steady round, and by how much of the rate the window is to move, in seconds:
    /// `None` where the round shows no jitter, and the window is sized as ever.
    fn round(&mut self, read: &Reading, window: f64, late: f64, now: f64) -> Option<f64> {
        let spread = read.mean - read.queue;
        self.spread += 0.3 * (spread - self.spread);
        self.floor += 0.3 * (read.queue - self.floor);
        let allowed = (Self::RISEN.0 * self.spread).max(Self::RISEN.1);
        let risen = self.floor > self.lowest.observe(self.floor, now) + allowed;
        let most = Self::DELAY_SPREADS * self.spread + read.standing;
        self.delay = self.delay.min(read.mean).min(most);
        if let Some(mut trial) = self.trial.take() {
            if trial.waits {
                trial.waits = false;
                self.trial = Some(trial);
                return Some(0.0);
            }
            if trial.by > 0.0 && read.used < 0.85 * window && trial.tries > 0 {
                trial.tries -= 1;
                self.trial = Some(trial);
                return Some(0.0);
            }
            let moved = read.mean - trial.mean;
            let followed = moved / trial.by >= Self::FOLLOWS;
            return Some(match (trial.by > 0.0, followed) {
                (true, false) if !risen => {
                    // There was room, and the delay at the larger window is still the path's.
                    self.delay = self.delay.max(read.mean).min(most);
                    self.try_by((2.0 * trial.by).min(Self::TRIAL_S.1), read.mean)
                }
                (false, false) => {
                    // The delay stayed as the window shrank, so it was no queue.
                    self.delay = self.delay.max(read.mean).min(most);
                    self.rests = now;
                    -trial.by
                }
                (grew, _) => {
                    self.rests = now + Self::REST_S;
                    if grew { -trial.by } else { 0.0 }
                }
            });
        }
        // A queue that stands is most of its average, and jitter is not.
        let perhaps = read.queue < 2.0 * spread + read.standing;
        if !perhaps || spread < Self::SPREAD_S || late >= Self::LATE_S {
            return None;
        }
        let stood = read.mean - self.delay - read.standing;
        Some(if stood > Self::TRIAL_S.0 {
            self.try_by(-stood.min(Self::TRIAL_S.1), read.mean)
        } else if now < self.rests || risen {
            0.0
        } else {
            self.try_by(spread.clamp(Self::TRIAL_S.0, Self::TRIAL_S.1), read.mean)
        })
    }

    fn try_by(&mut self, by: f64, mean: f64) -> f64 {
        self.trial = Some(Trial {
            by,
            mean,
            waits: true,
            tries: Self::TRIES,
        });
        by
    }

    /// Whether a larger window is being tried.
    fn grows(&self) -> bool {
        self.trial.is_some_and(|trial| trial.by > 0.0)
    }
}

/// What a socket's segments tell of the losses of its path. Whatever follows a lost packet comes
/// out of order until that one is sent again, so the share that does is how much of the time
/// something was missing: over a tenth at a loss in 200 packets, and next to none where credit
/// drops nothing, jitter that keeps the packets' order included.
#[derive(Default)]
pub struct Losses {
    last: Segments,
    /// How many losses there were, and whether the last reading may have shown but the beginning
    /// of one.
    seen: u32,
    begun: bool,
}

impl Losses {
    /// The share of segments out of order past which the path loses packets, one in this many.
    const SHARE: u32 = 100;
    /// The fewest losses that say so: a single one puts a whole round trip out of order, which
    /// early on is more than the share on any path, and two come within a second or two at a
    /// loss in 200 packets and 6 Mbit/s.
    const LEAST: u32 = 2;

    /// Take in the `segments` since the connection began, read no more often than once a round
    /// trip: whether they tell of a path that loses packets.
    pub fn read(&mut self, segments: Segments) -> bool {
        let rose = segments.disordered > self.last.disordered;
        // A loss is over within a round trip, and so shows in two readings at the most.
        self.begun = rose && !self.begun;
        self.seen += u32::from(self.begun);
        self.last = segments;
        self.seen >= Self::LEAST && segments.disordered > segments.arrived / Self::SHARE
    }
}

/// How long what an upload has on its way is held up, on a path whose far part a proxy ends. All
/// that follows a lost packet waits in the proxy's kernel for the round trip that one takes to
/// come again, and nothing comes when it could have: a round trip after its credit was given and
/// no sooner than the message before it. Behind a queue or on a slower link each message is late,
/// but none by much more than the last. A busy client goes tens of milliseconds without sending
/// what it may, which looks the same but comes about once a second; at a loss in 200 packets it
/// is ten times that.
///
/// For as long as they come that often the window is widened ([`Waits::bridge`]), so that TCP has
/// more to send than it takes. That is by no more than does it, and far less than a hop's queue
/// holds: one that overflowed would lose packets of its own, and keep itself wide by them. It is
/// not for the busy client's waits, since a queue that lasts through one stands all the time
/// between them.
#[derive(Default)]
struct Waits {
    /// When messages began to come.
    since: Option<f64>,
    /// The last waits: when each ended, and how long it was, in seconds.
    past: VecDeque<(f64, f64)>,
}

impl Waits {
    /// The shortest wait that counts is half a round trip, within these, in seconds: past what an
    /// end takes to wake up, and past jitter.
    const LEAST_S: (f64, f64) = (0.005, 0.01);
    /// How long one counts, in seconds, and how many in a second and what share of it tell of a
    /// path that loses packets, over a second at the least.
    const PAST_S: f64 = 3.0;
    const OFTEN: f64 = 3.0;
    const SHARE: f64 = 0.1;
    /// The window is widened by half a round trip, and at the least by this, in seconds.
    const BRIDGE_LEAST_S: f64 = 0.02;

    /// Take in a message that came at `now`, `wait` seconds later than it could have over a path
    /// of `trip`.
    fn arrive(&mut self, wait: f64, trip: f64, now: f64) {
        self.since.get_or_insert(now);
        if wait >= (trip / 2.0).clamp(Self::LEAST_S.0, Self::LEAST_S.1) {
            self.past.push_back((now, wait));
        }
    }

    /// How much longer than a path of `trip` needs the window is to last at `now`, in seconds.
    fn bridge(&mut self, trip: f64, now: f64) -> f64 {
        self.past.retain(|&(at, _)| now - at <= Self::PAST_S);
        let all: f64 = self.past.iter().map(|&(_, wait)| wait).sum();
        let span = (now - self.since.unwrap_or(now)).clamp(1.0, Self::PAST_S);
        if (self.past.len() as f64) < Self::OFTEN * span || all < Self::SHARE * span {
            return 0.0;
        }
        (trip / 2.0).max(Self::BRIDGE_LEAST_S)
    }
}

/// The credit of one upload socket (module docs). Times are seconds on one monotonic clock.
pub struct Credit {
    window: f64,
    starting: bool,
    arrived: u64,
    limit: u64,
    /// Where each credit not yet back began, when it was given, and whether the page had it to
    /// spend at once, which at the start it has not.
    given: VecDeque<(u64, f64, bool)>,
    /// How many of those there may be: the packets a TCP connection may have out, which it
    /// starts with and which grows by one for each that came back. One more would wait in this
    /// host's kernel, and be read as late.
    told: usize,
    way_here: FloorHistory,
    round_trip: FloorHistory,
    jitter: Jitter,
    round: Round,
    round_end: u64,
    /// Bytes a second: the last round's, or at the start the last train's.
    rate: Option<f64>,
    /// When each steady round of late ended that no later one was faster than, and its rate: the
    /// fastest of the last [`Credit::CARRIED_S`] is the first.
    carried: VecDeque<(f64, f64)>,
    /// The last few steady rounds' rates, or the start's one.
    recent: VecDeque<f64>,
    /// The rate of the start's last train without [`Credit::WAKE_S`].
    brisk: f64,
    /// Whether one took long enough for its rate to be the path's.
    sure: bool,
    /// How late credit the window makes up for, in seconds.
    covered: f64,
    /// The pace of the credit let out in the last round.
    paced: f64,
    /// Steady rounds in a row that found no queue.
    streak: i32,
    /// Rounds in a row of the start that left the window where it was.
    level: u32,
    /// Bytes the pace lets out at once, and when that was counted.
    bucket: (f64, f64),
    losses: Losses,
    /// Behind a proxy, how long messages are held up, and what the window is widened by for it,
    /// in seconds.
    waits: Option<Waits>,
    bridge: f64,
    /// When the losses were last read, and once the page is let go, when it was last told so.
    looked: f64,
    released: bool,
}

impl Credit {
    /// The queue the window keeps, in seconds, or one message where that takes longer.
    pub const STANDING_S: f64 = 0.002;
    /// The window holds at least this long of the rate: a round trip of less is within what the
    /// two ends take to wake up for each other's messages.
    pub const LEAST_S: f64 = 0.006;
    /// What the window first grows by after a round that found next to no queue, in seconds.
    pub const STEP_S: f64 = 0.00125;
    /// The window grows past what the rate it is read at needs by this share of it, twice that
    /// after six rounds in a row that found no queue, and so on.
    pub const GROWTH: f64 = 0.05;
    /// Credit is let out this much faster than the rate the window is for.
    pub const PACE: f64 = 1.05;
    /// The page sends this much faster at most than the fastest of the last rounds, and
    /// [`Credit::RECENT`] is how many those are.
    pub const PAGE_PACE: f64 = 1.1;
    const RECENT: usize = 8;
    /// How soon after a grant the pace is asked for the next.
    pub const ASK_S: f64 = 0.001;
    /// The first window, what a new TCP connection sends unasked after a file's opening
    /// message, and the most credit given past the end of a file, for the start of the next.
    pub const FIRST: usize = 9 * UNIT;
    /// The credits that may be out at first: some of the ten packets a new TCP connection may.
    const TOLD: usize = 8;
    /// A message carries this long of the rate, up to [`Credit::MESSAGE_MAX`].
    const MESSAGE_S: f64 = 0.0015;
    /// Or two units where they take no longer than this, for the overhead of small messages.
    const PAIR_S: f64 = 0.004;
    /// And up to this on a path that loses packets behind a proxy.
    const FULL: usize = 8 * UNIT;
    /// The most a message carries.
    pub const MESSAGE_MAX: usize = 45 * UNIT;
    /// The first messages of a train, which a hop that saves up a burst lets go at once.
    const UNREAD: u32 = 3;
    /// The time a train is read over to be sure of its rate, an eighth of the round trip within
    /// these, in seconds: the longest holds a video call's frame and the wait for the next.
    const SURE_S: (f64, f64) = (0.004, 0.025);
    /// A later train this much faster takes that back, and one this much slower than the last
    /// is gone by only where a queue stood behind it. A call's gaps make less of a difference.
    const MISREAD: f64 = 1.6;
    /// Until then credit is let out this much faster than the last train arrived.
    const BRISK_PACE: f64 = 1.15;
    /// And no further than this past it, in seconds of the rate: what it grew by stands as a
    /// queue for a round trip where there was no room, which on a long one is as long a queue.
    const PROBE_MAX_S: f64 = 0.01;
    /// How long the window goes by the fastest round it carried, in seconds.
    const CARRIED_S: f64 = 4.0;
    /// A queue that stood all through a round for less than this may be jitter, in seconds.
    const JITTER_S: f64 = 0.01;
    /// A rate under this share of the fastest is a link that slowed.
    const SLOWED: f64 = 0.6;
    /// How much of a short train one wakeup of this end may take in at once, in seconds.
    pub const WAKE_S: f64 = 0.001;
    /// The longest wait between the first messages of a train, in seconds.
    const SLOWEST_S: f64 = 0.05;
    /// The least wait that parts two trains, in seconds, where a quarter of a round trip is less.
    const APART_S: f64 = 0.005;
    /// The shortest steady round is four round trips, within these.
    const ROUND_S: (f64, f64) = (0.005, 0.05);
    /// The window holds at least this rate over the least round trip, however late the path is.
    const RATE_FLOOR: f64 = super::pacing::Allowance::RATE_FLOOR;
    /// How much later than the mean the latest credit may be with none of it bunched.
    const LATE_S: f64 = 0.005;
    /// The most the window makes up for credit that comes back late, in seconds, past what one
    /// wakeup explains.
    const LATE_MAX_S: f64 = 0.2;
    const WINDOW_MAX: f64 = 16.0 * 1024.0 * 1024.0;
    /// The least a round trip is taken for, in seconds, and the most a rate is, in bytes a second:
    /// bytes that are here as their credit is given say neither.
    const TRIP_LEAST_S: f64 = 1e-5;
    const RATE_MOST: f64 = 12.5e9;
    /// The limit of a page that is let go: the most bytes its numbers count one by one.
    pub const UNLIMITED: u64 = (1 << 53) - 1;
    /// How often such a page is told what has arrived, in seconds.
    const NEWS_S: f64 = 0.1;

    /// The credit of a socket that opened at `now`.
    pub fn new(now: f64) -> Credit {
        Credit {
            window: Self::FIRST as f64,
            starting: true,
            arrived: 0,
            limit: 0,
            given: VecDeque::new(),
            told: Self::TOLD,
            way_here: FloorHistory::default(),
            round_trip: FloorHistory::default(),
            jitter: Jitter::default(),
            round: Round::default(),
            round_end: 0,
            rate: None,
            carried: VecDeque::new(),
            recent: VecDeque::with_capacity(Self::RECENT),
            brisk: 0.0,
            sure: false,
            covered: 0.0,
            paced: f64::INFINITY,
            streak: 0,
            level: 0,
            bucket: (0.0, now),
            losses: Losses::default(),
            waits: None,
            bridge: 0.0,
            looked: now,
            released: false,
        }
    }

    /// The credit of a socket a proxy passes on, whose own segments say nothing of the page's
    /// path.
    pub fn proxied(now: f64) -> Credit {
        Credit {
            waits: Some(Waits::default()),
            ..Credit::new(now)
        }
    }

    /// A file's opening message, which left at `stamp` on the page's clock, arrived at `now`.
    /// What was still out before it was held back by nothing but the end of the last file, so
    /// it is no reading of the path.
    pub fn begin(&mut self, stamp: f64, now: f64) {
        self.way_here.observe(now - stamp, now);
        if self.arrived > 0 {
            self.given.clear();
            self.round = Round::default();
            self.round_end = self.limit.max(self.arrived + 1);
        }
    }

    /// The bytes each message carries, the last aside: a small part of the window, so that a
    /// round reads enough of them.
    pub fn message(&self) -> usize {
        if self.released {
            return Self::MESSAGE_MAX;
        }
        let rate = self.rate.unwrap_or(0.0);
        let long = (rate * Self::MESSAGE_S).min(self.window / 16.0);
        let pair = (rate * Self::PAIR_S)
            .min(self.window / 10.0)
            .min(2.0 * UNIT as f64);
        // Losses take packets, full or not, and a short message leaves its last one part empty.
        let full = if self.bridge > 0.0 {
            (self.window / 8.0).min(Self::FULL as f64)
        } else {
            0.0
        };
        let units = long.max(pair).max(full) as usize / UNIT;
        (units * UNIT).clamp(UNIT, Self::MESSAGE_MAX)
    }

    /// The queue to keep at `rate`, in seconds; on a path shorter than the ends' wakeups, what
    /// those hold up.
    fn standing(&self, rate: f64) -> f64 {
        let wakeups = Self::LEAST_S - self.round_trip.floor().unwrap_or(Self::LEAST_S);
        Self::STANDING_S
            .max(wakeups)
            .max(self.message() as f64 / rate.max(1.0))
    }

    /// The rate credit is let out at, in bytes a second, once there is one to go by.
    fn pace(&self) -> Option<f64> {
        let rate = self.rate?;
        if self.starting && !self.sure {
            // Close together, so that the train tells the hop's rate and not this one.
            return (self.brisk > 0.0).then_some(Self::BRISK_PACE * self.brisk);
        }
        let filling = match self.round_trip.floor() {
            Some(trip) if trip > 0.0 => (self.window + self.behind()) / trip,
            _ => f64::INFINITY,
        };
        Some(if self.starting {
            // Over the whole round trip, so that no part of the window stands as a queue.
            (filling * Self::PACE).min(rate)
        } else if filling.is_finite() {
            // A window that is still growing is paced by itself: the rate was read under the
            // last one.
            rate.max(filling) * Self::PACE
        } else {
            rate * Self::PACE
        })
    }

    /// Size the window after a steady round, whose rate and delays `needed` bytes out would keep.
    fn steady(&mut self, read: &Reading, needed: f64, floor: f64, late: f64, now: f64) {
        let rate = read.rate;
        if let Some(by) = self.jitter.round(read, self.window, late, now) {
            self.streak = 0;
            self.window += rate * by;
        } else if read.queue < read.standing / 4.0 {
            self.window = self.window.max(needed);
            // A window left unfilled, by the page or its kernel or because credit comes back
            // late, says nothing of the path, and one well past what the rate needs would have
            // raised the rate where there was room.
            let share = Self::GROWTH * 2f64.powi(self.streak / 6) * (floor + read.standing);
            let most = needed + rate * share.min(Self::PROBE_MAX_S);
            if read.used > 0.8 * self.window && self.window < most {
                let step = rate * Self::STEP_S * 2f64.powi(self.streak / 2);
                self.window = (self.window + step).min(most);
            }
            self.streak = (self.streak + 1).min(17);
        } else {
            self.streak = 0;
            self.window = needed;
        }
        let best = self.carry(rate, now);
        let cut = self.jitter.trial.is_some_and(|trial| trial.by < 0.0);
        if read.queue < Self::JITTER_S && rate > Self::SLOWED * best && !cut {
            let own = (read.mean / 2.0).min(read.mean - read.queue);
            self.window = self.window.max(best * (floor + own + late));
        }
    }

    /// Count a steady round's rate; the fastest of late.
    fn carry(&mut self, rate: f64, now: f64) -> f64 {
        self.carried
            .retain(|&(at, carried)| now - at <= Self::CARRIED_S && carried > rate);
        self.carried.push_back((now, rate));
        self.carried[0].1
    }

    /// The fastest of the last rounds, in bytes a second.
    fn fastest(&self) -> f64 {
        self.recent.iter().copied().fold(0.0, f64::max)
    }

    /// What the window lacks for credit that comes back later in this round than it was sized
    /// for, in bytes.
    fn behind(&self) -> f64 {
        self.fastest()
            * (self.round.latest - Self::LATE_S - self.covered).clamp(0.0, Self::LATE_MAX_S)
    }

    /// The rate the page may send at, in bytes a second, once there is one to go by. Credit that
    /// a queue on its way out held up comes to the page all at once, and this is what keeps it
    /// from leaving so. It goes by the fastest of the last rounds, since such credit is what
    /// slows a round too.
    pub fn page_pace(&self) -> Option<f64> {
        if self.released {
            return None;
        }
        if self.starting {
            return self.pace();
        }
        let spare = Self::PAGE_PACE * self.fastest();
        self.rate.map(|_| match self.round_trip.floor() {
            // A trial is a trial once it is out.
            Some(trip) if self.jitter.grows() => spare.max(Self::PACE * self.window / trip),
            _ => spare,
        })
    }

    /// The bytes that have arrived.
    pub fn arrived(&self) -> u64 {
        self.arrived
    }

    /// The bytes the page may have sent.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Whether the path's losses are to be read now, once a round trip.
    pub fn looks(&mut self, now: f64) -> bool {
        let every = self.round_trip.floor().unwrap_or(0.0).max(Self::ROUND_S.0);
        let due = !self.released && now - self.looked >= every;
        if due {
            self.looked = now;
        }
        due
    }

    /// Take in what the path's segments tell. On one that loses packets the page is let go, for
    /// as long as the socket is there; whether that is now.
    pub fn losses(&mut self, segments: Segments) -> bool {
        self.released = self.released || self.losses.read(segments);
        self.released && self.limit < Self::UNLIMITED
    }

    /// Whether the page is held to no credit any more.
    pub fn released(&self) -> bool {
        self.released
    }

    /// The limit to tell the page, where it moves by a message or more; otherwise when to ask
    /// again if nothing arrives first, where the pace is what holds it.
    pub fn grant(&mut self, now: f64) -> Result<u64, Option<f64>> {
        if self.released {
            let news = self.limit < Self::UNLIMITED || now - self.looked >= Self::NEWS_S;
            self.limit = Self::UNLIMITED;
            return if news {
                self.looked = now;
                Ok(self.limit)
            } else {
                Err(None)
            };
        }
        if self.given.len() >= self.told {
            return Err(None);
        }
        let message = self.message() as f64;
        let room = self.arrived as f64 + self.window + self.behind() - self.limit as f64;
        let mut open = room;
        // At the start the page is what paces it.
        let pace = self.pace().filter(|_| !self.starting);
        if let Some(pace) = pace {
            let burst = (pace * 2.0 * Self::MESSAGE_S).max(2.0 * message);
            self.bucket.0 = (self.bucket.0 + (now - self.bucket.1) * pace).min(burst);
            self.bucket.1 = now;
            open = room.min(self.bucket.0);
        }
        let messages = (open / message).floor();
        if messages < 1.0 {
            return Err(pace
                .filter(|_| room >= message)
                .map(|pace| now + ((message - self.bucket.0) / pace).max(0.0005)));
        }
        let bytes = messages * message;
        self.bucket.0 -= bytes;
        self.given.push_back((self.limit, now, !self.starting));
        self.limit += bytes as u64;
        if self.round_end == 0 {
            self.round_end = self.limit;
        }
        Ok(self.limit)
    }

    /// Count a message of `bytes` that left at `stamp` on the page's clock.
    pub fn arrive(&mut self, bytes: usize, stamp: f64, now: f64) {
        self.arrived += bytes as u64;
        if self.released {
            return;
        }
        let own = self.rate.map_or(0.0, |rate| bytes as f64 / rate);
        if let Some(waits) = &mut self.waits
            && let (Some(floor), Some(&(_, given, true))) =
                (self.round_trip.floor(), self.given.front())
        {
            let wait = now - self.round.last.max(given + floor) - own;
            waits.arrive(wait, floor, now);
        }
        let mut trip = None;
        while let Some(&(from, given, whole)) = self.given.front()
            && from < self.arrived
        {
            trip = Some(((now - given).max(Self::TRIP_LEAST_S), whole));
            self.given.pop_front();
            self.told += 1;
        }
        let way = now - stamp;
        let queue = (way - self.way_here.observe(way, now) - own).max(0.0);
        let round = &mut self.round;
        if let Some((trip, whole)) = trip {
            let over = trip - self.round_trip.observe(trip, now);
            round.returned += 1;
            round.trips += trip;
            if whole {
                round.late += (over - queue).max(0.0);
                round.latest = round.latest.max(over - queue);
            }
            let queue = queue.min(over);
            round.queue = Some(round.queue.map_or(queue, |least| least.min(queue)));
            round.queues += queue;
        }
        if round.began.is_none() {
            round.began = Some(now);
        } else {
            round.bytes += bytes;
            round.messages += 1;
        }
        if self.starting {
            // A wait this long is the page's, or its kernel's for an acknowledgment, and what
            // comes after it is another train.
            let apart = self.round_trip.floor().unwrap_or(0.0) / 4.0;
            let spaced = if round.train.bytes > 0 {
                4.0 * round.train.took / f64::from(round.train.messages - Self::UNREAD)
            } else {
                Self::SLOWEST_S
            };
            if now - round.last > apart.max(Self::APART_S).max(spaced) {
                round.train = Train::default();
            }
            let train = &mut round.train;
            train.messages += 1;
            if train.messages <= Self::UNREAD {
                train.began = now;
            } else {
                train.bytes += bytes;
                train.took = now - train.began;
            }
            if round.train.bytes > round.longest.bytes {
                round.longest = round.train;
            }
        }
        round.last = now;
        if self.arrived >= self.round_end {
            self.end_round(now);
        }
    }

    /// Size the window from the round that ends now, or let the round run on where it is too
    /// short to read.
    fn end_round(&mut self, now: f64) {
        let pace = self.pace().unwrap_or(f64::INFINITY);
        let round = &mut self.round;
        let span = now - round.began.unwrap_or(now);
        let floor = self.round_trip.floor();
        let shortest = if self.starting {
            // The window doubles once a round trip, however early the last of a round comes.
            self.rate.map_or(0.0, |_| 0.75 * floor.unwrap_or(0.0))
        } else {
            (4.0 * floor.unwrap_or(0.0)).clamp(Self::ROUND_S.0, Self::ROUND_S.1)
        };
        let (Some(queue), Some(floor), true) =
            (round.queue, floor, round.messages >= 3 && span > shortest)
        else {
            self.round_end = if self.starting && round.messages >= 3 {
                self.arrived + 1
            } else {
                self.limit.max(self.arrived + 1)
            };
            return;
        };
        // What arrived in this round was let out in the one before.
        let paced = std::mem::replace(&mut self.paced, pace);
        let returned = f64::from(round.returned.max(1));
        let mut rate = round.bytes as f64 / span;
        let used = rate * round.trips / returned;
        let mean = round.queues / returned;
        let late = (round.late / returned - Self::WAKE_S).clamp(0.0, Self::LATE_MAX_S);
        // Where the latest is well past the mean, credit comes back in bunches, and a window for
        // the mean would leave the path empty between them.
        let bunched = (round.latest - Self::LATE_S - late).clamp(0.0, Self::LATE_MAX_S);
        let late = late + 0.7 * bunched;
        let was_sure = self.sure;
        let long = (floor / 8.0).clamp(Self::SURE_S.0, Self::SURE_S.1);
        let mut queued = false;
        if self.starting {
            let train = round.longest;
            let last = self.rate.unwrap_or(0.0);
            queued = was_sure && mean > 2.0 * self.standing(last) + 0.002;
            if !queued && last > 0.0 {
                rate = last;
            } else if queued && train.took >= long {
                // The queue kept this train together, so its rate is the hop's whole.
                rate = rate.max(train.bytes as f64 / train.took);
            }
            let read = train.bytes as f64 / (train.took + Self::WAKE_S);
            if train.bytes > 0 && Self::MISREAD * read < last && mean < Self::WAKE_S {
                // A hop this much slower would have queued it: the page, its kernel, or credit
                // that came late held it up.
            } else if was_sure && !queued && read > Self::MISREAD * rate {
                // Something did hold up the one that was read.
                self.sure = false;
                self.level = 0;
                self.brisk = read;
                rate = read;
            } else if !was_sure && train.bytes > 0 {
                let bytes = train.bytes as f64;
                // One that came in a single wakeup took less than that.
                self.brisk = bytes / train.took.max(Self::WAKE_S / 4.0);
                // A train that came as it was let out tells that alone.
                self.sure = train.took >= long && self.brisk < 0.95 * paced;
                rate = if self.sure { self.brisk } else { read };
            } else if self.brisk <= 0.0 {
                // Nothing to read yet: as if the path carried the next window.
                rate = 2.0 * self.window / floor;
            }
        }
        if rate <= 0.0 {
            self.round_end = self.limit.max(self.arrived + 1);
            return;
        }
        let rate = rate.min(Self::RATE_MOST);
        self.rate = Some(rate);
        if self.starting {
            self.recent.clear();
        } else if self.recent.len() == Self::RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(rate);
        self.covered = late;
        let standing = self.standing(rate);
        self.bridge = self
            .waits
            .as_mut()
            .map_or(0.0, |waits| waits.bridge(floor, now));
        let trip = floor + self.jitter.delay + standing + self.bridge;
        let needed = rate * trip + self.fastest() * late;
        if self.starting {
            if queued {
                self.starting = false;
                self.window = self.window.min(needed);
            } else {
                let next = self.window.max(needed.min(self.window * 2.0));
                self.level = if next > self.window * 1.1 {
                    0
                } else {
                    self.level + 1
                };
                self.window = next;
                self.starting = self.level < 2;
            }
        } else {
            let read = Reading {
                rate,
                used,
                queue,
                mean,
                standing,
            };
            self.steady(&read, needed, floor, late, now);
        }
        let least = (3.0 * self.message() as f64).max(Self::RATE_FLOOR * floor);
        self.window = self.window.max(least).min(Self::WINDOW_MAX);
        self.round_end = self.limit.max(self.arrived + 1);
        self.round = Round {
            began: Some(now),
            last: now,
            ..Round::default()
        };
    }
}

#[cfg(test)]
mod tests {
    //! The credit over a link of its own: packets of one queue, a rate, and a delay each way.

    use super::*;
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    /// The uplink of a run.
    #[derive(Clone, Copy)]
    struct Link {
        /// Bytes a second, before and from `step` on.
        rate: (f64, f64),
        step: f64,
        /// Seconds each way.
        delay: f64,
        /// How far the page's clock runs from the server's, in seconds a second.
        drift: f64,
        /// A queue on the downlink, in seconds, there half of each second.
        downlink: f64,
        /// Bytes a second of a call beside it, a frame of them every 20 ms.
        call: f64,
        /// How often the server wakes up for what arrived, in seconds.
        wakes: f64,
        /// When the page sends nothing for [`HICCUP_S`].
        hiccup: f64,
        /// The most each message is early or late by, in seconds, their order kept.
        jitter: f64,
        /// Packets another sender keeps on its way, each sent again as it is answered.
        rival: u32,
        /// One packet in this many is lost, and its message is here a round trip and a quarter
        /// later with all that follows it.
        loss: u64,
    }

    const HICCUP_S: f64 = 0.045;

    const fn link(mbit: f64, delay: f64) -> Link {
        let rate = mbit * 1e6 / 8.0;
        Link {
            rate: (rate, rate),
            step: f64::INFINITY,
            delay,
            drift: 0.0,
            downlink: 0.0,
            call: 0.0,
            wakes: 0.0,
            hiccup: f64::INFINITY,
            jitter: 0.0,
            rival: 0,
            loss: u64::MAX,
        }
    }

    enum Event {
        Told(u64, usize, f64),
        Send,
        Arrived(usize, f64),
        Ask,
        Frame,
        Rival,
    }

    /// Upload `size` bytes: how long it took, and the queue at each message sent.
    fn upload(link: Link, size: u64) -> (f64, Vec<(f64, f64)>) {
        let (took, queues, _) = upload_on(Credit::new(link.delay), link, size);
        (took, queues)
    }

    /// The same on `credit`, and the share of the time its window was widened.
    fn upload_on(mut credit: Credit, link: Link, size: u64) -> (f64, Vec<(f64, f64)>, f64) {
        let clock = |now: f64| 5000.0 + now * (1.0 + link.drift);
        let (mut widened, mut before) = (0.0, 0.0);
        credit.begin(clock(0.0), link.delay);
        let mut events = BinaryHeap::new();
        let mut kept = Vec::new();
        let at = |events: &mut BinaryHeap<_>, kept: &mut Vec<Event>, when: f64, event| {
            events.push(Reverse(((when * 1e9) as u64, kept.len())));
            kept.push(event);
        };
        at(&mut events, &mut kept, link.delay, Event::Ask);
        for n in 0..link.rival {
            at(&mut events, &mut kept, f64::from(n) * 5e-4, Event::Rival);
        }
        if link.call > 0.0 {
            at(&mut events, &mut kept, 0.0, Event::Frame);
        }
        let (mut sent, mut free, mut queues) = (0u64, 0.0f64, Vec::new());
        let (mut dice, mut last) = (1u64, 0.0f64);
        // The page's credit, what a message carries, its pace, and when that lets the next go.
        let (mut limit, mut message, mut pace, mut next) = (0u64, 0usize, 0.0f64, 0.0f64);
        while let Some(Reverse((when, which))) = events.pop() {
            let now = when as f64 / 1e9;
            assert!(now < 300.0, "the upload stopped at {}", credit.arrived());
            match std::mem::replace(&mut kept[which], Event::Ask) {
                Event::Told(to, bytes, rate) => {
                    (limit, message, pace) = (to, bytes, rate);
                    at(&mut events, &mut kept, now, Event::Send);
                    continue;
                }
                Event::Send => {
                    let held = link.hiccup..link.hiccup + HICCUP_S;
                    while sent < limit.min(size) {
                        if held.contains(&now) || next > now + 1e-6 {
                            let when = if held.contains(&now) { held.end } else { next };
                            at(&mut events, &mut kept, when + 1e-6, Event::Send);
                            break;
                        }
                        let bytes = (message as u64).min(limit.min(size) - sent);
                        if pace > 0.0 {
                            next = next.max(now - 0.005) + bytes as f64 / pace;
                        }
                        let rate = if now < link.step {
                            link.rate.0
                        } else {
                            link.rate.1
                        };
                        queues.push((now, (free - now).max(0.0)));
                        free = free.max(now) + bytes as f64 * 1.06 / rate;
                        sent += bytes;
                        let arrived = Event::Arrived(bytes as usize, clock(now));
                        dice = dice.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let shift = (dice >> 33) as f64 / f64::from(1u32 << 30) - 1.0;
                        last = last.max(free + link.delay + link.jitter * shift);
                        let every = link.loss.saturating_mul(UNIT as u64);
                        if sent / every != (sent - bytes) / every {
                            last += 2.5 * link.delay;
                        }
                        let mut when = last;
                        if link.wakes > 0.0 {
                            when = (when / link.wakes).ceil() * link.wakes;
                        }
                        at(&mut events, &mut kept, when, arrived);
                    }
                    continue;
                }
                Event::Arrived(bytes, stamp) => {
                    credit.arrive(bytes, stamp, now);
                    if credit.bridge > 0.0 {
                        widened += now - before;
                    }
                    before = now;
                    if credit.arrived() == size {
                        return (now, queues, widened / now);
                    }
                }
                Event::Frame => {
                    free = free.max(now) + 0.02 * link.call / link.rate.0;
                    at(&mut events, &mut kept, now + 0.02, Event::Frame);
                    continue;
                }
                Event::Rival => {
                    free = free.max(now) + 1514.0 / link.rate.0;
                    let again = free + 2.0 * link.delay;
                    at(&mut events, &mut kept, again, Event::Rival);
                    continue;
                }
                Event::Ask => {}
            }
            match credit.grant(now) {
                Ok(limit) => {
                    let queued = if now % 1.0 < 0.5 { link.downlink } else { 0.0 };
                    let pace = credit.page_pace().unwrap_or(0.0);
                    let told = Event::Told(limit, credit.message(), pace);
                    at(&mut events, &mut kept, now + link.delay + queued, told);
                    at(&mut events, &mut kept, now + Credit::ASK_S, Event::Ask);
                }
                Err(Some(again)) => at(&mut events, &mut kept, again, Event::Ask),
                Err(None) => {}
            }
        }
        panic!("the upload stopped at {}", credit.arrived());
    }

    /// The highest queue before `until`, and the median after it.
    fn queue(queues: &[(f64, f64)], until: f64) -> (f64, f64) {
        let early = queues.iter().filter(|q| q.0 < until).map(|q| q.1);
        let mut late: Vec<f64> = queues
            .iter()
            .filter(|q| q.0 >= until)
            .map(|q| q.1)
            .collect();
        late.sort_by(f64::total_cmp);
        (early.fold(0.0, f64::max), late[late.len() / 2])
    }

    /// Readings of 20 segments each on a path that loses one packet in `loss`, each putting the
    /// 15 behind it out of order.
    fn lossy(loss: u32) -> impl Iterator<Item = Segments> {
        (1..=5000u32).map(move |round| {
            let arrived = 20 * round;
            Segments {
                arrived,
                disordered: 15 * (arrived / loss),
            }
        })
    }

    #[test]
    fn a_path_that_loses_packets_is_told_from_one_that_does_not() {
        for loss in [10, 50, 200] {
            let mut losses = Losses::default();
            let told = lossy(loss).find(|&s| losses.read(s)).expect("told");
            assert!(told.arrived <= 2 * loss + 40, "1 in {loss}: {told:?}");
        }
        // One loss on a fast link puts hundreds out of order, here seen in two readings, and a
        // second much later is still under the share.
        let mut losses = Losses::default();
        for (arrived, disordered) in [
            (400, 0),
            (500, 90),
            (900, 350),
            (1300, 350),
            (39_000, 350),
            (39_400, 380),
        ] {
            let segments = Segments {
                arrived,
                disordered,
            };
            assert!(!losses.read(segments), "{segments:?}");
        }
        // Jitter that keeps the order: 4 of 58 259 in a run at 100 Mbit/s.
        let mut losses = Losses::default();
        for arrived in (400..58_000).step_by(400) {
            let disordered = [0, 2, 4][(arrived / 1400).min(2) as usize];
            let segments = Segments {
                arrived,
                disordered,
            };
            assert!(!losses.read(segments), "{segments:?}");
        }
    }

    #[test]
    fn behind_a_proxy_the_window_is_widened_where_messages_wait() {
        for (mbit, delay) in [(6.0, 0.04), (20.0, 0.025), (100.0, 0.02)] {
            let link = link(mbit, delay);
            let size = (link.rate.0 * 12.0) as u64;
            for loss in [50, 100] {
                let widened = upload_on(Credit::proxied(delay), Link { loss, ..link }, size).2;
                assert!(widened > 0.5, "{mbit} {delay}, 1 in {loss}: {widened}");
                let widened = upload_on(Credit::new(delay), Link { loss, ..link }, size).2;
                assert_eq!(widened, 0.0, "with no proxy its segments tell");
            }
            let slower = Link {
                step: 2.0,
                rate: (link.rate.0, link.rate.0 / 3.0),
                ..link
            };
            let (jitter, hiccup) = (0.008, 1.0);
            for (which, held) in [link, Link { hiccup, ..link }, slower]
                .into_iter()
                .enumerate()
            {
                let widened = upload_on(Credit::proxied(delay), held, size).2;
                assert_eq!(widened, 0.0, "{mbit} {delay}, link {which}");
            }
            let jitters = Link { jitter, ..link };
            let (took, queues, _) = upload_on(Credit::proxied(delay), jitters, size);
            let (plain, standing) = (upload(jitters, size).0, queue(&queues, 3.0).1);
            assert!(
                took < 1.02 * plain,
                "{mbit} {delay}: {took} against {plain}"
            );
            assert!(standing < 0.02, "{mbit} {delay}: {standing}");
        }
    }

    #[test]
    fn the_window_is_widened_by_frequent_waits_and_only_while_they_go_on() {
        let after = |waits: &mut Waits, now: &mut f64, wait: f64| {
            *now += 0.01 + wait;
            waits.arrive(wait, 0.05, *now);
            waits.bridge(0.05, *now)
        };
        // One message in ten waits 40 ms, seven a second.
        let (mut waits, mut now) = (Waits::default(), 0.0);
        let mut bridge = 0.0;
        for n in 0..300 {
            let wait = if n % 10 == 0 { 0.04 } else { 0.0 };
            bridge = after(&mut waits, &mut now, wait);
        }
        assert_eq!(bridge, 0.025);
        assert_eq!(waits.bridge(0.01, now), 0.02, "on a short path");
        let gone = (0..400).find(|_| after(&mut waits, &mut now, 0.0) == 0.0);
        assert!(gone.is_some_and(|gone| gone <= 301), "{gone:?} of 10 ms");
        // A client that is held up for 60 ms twice a second.
        let (mut waits, mut now) = (Waits::default(), 0.0);
        for n in 0..1000 {
            let wait = if n % 44 == 0 { 0.06 } else { 0.0 };
            assert_eq!(after(&mut waits, &mut now, wait), 0.0, "{n}");
        }
    }

    #[test]
    fn a_page_let_go_is_told_so_once_and_then_only_what_arrived() {
        let mut credit = Credit::new(0.0);
        credit.begin(0.0, 0.0);
        let mut readings = lossy(200);
        let (mut now, mut let_go) = (0.0, 0);
        let mut limits = Vec::new();
        for _ in 0..400 {
            now += 0.08;
            if let Ok(limit) = credit.grant(now) {
                limits.push(limit);
            }
            credit.arrive(UNIT, now, now + 0.04);
            if credit.looks(now) {
                let_go += u32::from(credit.losses(readings.next().unwrap()));
            }
        }
        assert!(credit.released() && let_go == 1, "let go {let_go} times");
        let lifted = limits.iter().position(|&l| l == Credit::UNLIMITED).unwrap();
        assert!(lifted < 40, "after {lifted} rounds");
        assert!(limits[lifted..].iter().all(|&l| l == Credit::UNLIMITED));
        assert!(limits.len() - lifted > 100, "it hears what has arrived");
        assert_eq!(
            (credit.message(), credit.page_pace()),
            (Credit::MESSAGE_MAX, None)
        );
        assert_eq!(credit.arrived(), 400 * UNIT as u64);
        // Another file on the socket finds it so.
        credit.begin(now, now);
        assert!(credit.released() && !credit.looks(now + 1.0));
    }

    #[test]
    fn a_path_is_filled_and_no_queue_stands() {
        for (mbit, delay) in [
            (1.0, 0.02),
            (6.0, 0.02),
            (6.0, 0.1),
            (100.0, 0.02),
            (100.0, 0.1),
            (1000.0, 0.000_15),
        ] {
            let link = link(mbit, delay);
            let size = (link.rate.0 * 12.0) as u64;
            let (took, queues) = upload(link, size);
            let (_, standing) = queue(&queues, 3.0);
            assert!(
                took < 12.0 * 1.06 + 1.0 + 15.0 * delay,
                "{mbit} {delay}: {took}"
            );
            assert!(standing < 0.015, "{mbit} {delay}: {standing}");
        }
    }

    #[test]
    fn the_start_stops_short_of_a_round_trip_of_queue() {
        for delay in [0.02, 0.04, 0.1] {
            let (_, queues) = upload(link(6.0, delay), 6_000_000);
            let (peak, _) = queue(&queues, 3.0);
            assert!(peak < 0.05, "{delay}: {peak}");
        }
    }

    #[test]
    fn the_start_beside_a_call_reads_what_the_call_leaves() {
        let call = Link {
            call: 2e6 / 8.0,
            ..link(6.0, 0.1)
        };
        let (took, queues) = upload(call, 6_000_000);
        assert!(queue(&queues, 3.0).0 < 0.075, "{}", queue(&queues, 3.0).0);
        assert!(took < 6.0 * 8.0 / 4.0 * 1.06 + 3.0, "{took}");
    }

    #[test]
    fn a_train_that_arrives_in_one_wakeup_is_a_fast_one() {
        for wakes in [0.0005, 0.001, 0.002] {
            let link = Link {
                wakes,
                ..link(100.0, 0.02)
            };
            let (took, _) = upload(link, 60_000_000);
            assert!(took < 4.8 * 1.06 + 1.5, "{wakes}: {took}");
        }
    }

    #[test]
    fn a_page_that_stops_for_a_moment_is_no_slow_path() {
        for (mbit, delay) in [(6.0, 0.1), (100.0, 0.02), (100.0, 0.1)] {
            let link = link(mbit, delay);
            let size = (link.rate.0 * 6.0) as u64;
            let plain = upload(link, size).0;
            for step in 0..60 {
                let hiccup = delay * f64::from(step) / 4.0;
                let took = upload(Link { hiccup, ..link }, size).0;
                assert!(
                    took < plain + 1.0,
                    "{mbit} {delay} {hiccup}: {took} against {plain}"
                );
            }
        }
    }

    /// Whatever the page says of its clock, however small its messages, whether or not it keeps to
    /// its limit, and on an arrival at the very moment of its credit, the window stays a window
    /// and the next time to ask is one to wait for.
    #[test]
    fn no_page_can_make_the_window_or_the_wait_unbounded() {
        let stamps: [fn(u64) -> f64; 6] = [
            |_| 0.0,
            |_| 1e308,
            |_| -1e308,
            |n| if n % 2 == 0 { 1e308 } else { -1e308 },
            |n| f64::MAX / (n + 1) as f64,
            |n| f64::MIN_POSITIVE * n as f64,
        ];
        for (which, stamp) in stamps.iter().enumerate() {
            for bytes in [1, 1408, Credit::MESSAGE_MAX] {
                for step in [0.0, 1e-9, 1e-3, 0.3] {
                    for heeds in [true, false] {
                        let case = format!("stamp {which}, {bytes} bytes, {step} s, heeds {heeds}");
                        let (mut now, mut sent, mut told) = (0.0, 0u64, 0u64);
                        let mut credit = Credit::new(now);
                        for n in 0..6000u64 {
                            if n % 1500 == 0 {
                                credit.begin(stamp(n), now);
                            }
                            match credit.grant(now) {
                                Err(Some(again)) => {
                                    assert!(again.is_finite() && again > now, "{case}: {again}");
                                }
                                Ok(limit) => {
                                    assert!(limit > told, "{case}: told {limit} twice");
                                    told = limit;
                                    let out = limit.saturating_sub(credit.arrived());
                                    let most = 2.0 * Credit::WINDOW_MAX;
                                    assert!(out as f64 <= most, "{case}: {out} out");
                                }
                                Err(None) => {}
                            }
                            if !heeds || sent < credit.limit() {
                                sent += bytes as u64;
                                credit.arrive(bytes, stamp(n), now);
                            }
                            let rate = credit.rate.unwrap_or(1.0);
                            assert!(rate.is_finite() && rate > 0.0, "{case}: a rate of {rate}");
                            let window = credit.window;
                            assert!(
                                window.is_finite() && (1.0..=Credit::WINDOW_MAX).contains(&window),
                                "{case}: a window of {window}"
                            );
                            let message = credit.message();
                            assert!((UNIT..=Credit::MESSAGE_MAX).contains(&message), "{case}");
                            let pace = credit.page_pace().unwrap_or(0.0);
                            assert!(pace.is_finite() && pace >= 0.0, "{case}: a pace of {pace}");
                            now += step;
                        }
                        // A page that keeps to its limit is never left without any: on its
                        // smallest messages it was let send one each time.
                        assert!(
                            step == 0.0 || sent >= 5000 * bytes.min(1408) as u64,
                            "{case}: stopped at {sent}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_path_that_jitters_is_filled_and_no_queue_stands() {
        for (mbit, jitter, times) in [
            (6.0, 0.002, 1.2),
            (6.0, 0.008, 1.4),
            (6.0, 0.02, 1.8),
            (30.0, 0.002, 1.2),
            (30.0, 0.008, 1.5),
            (30.0, 0.018, 2.5),
            (100.0, 0.002, 1.2),
            (100.0, 0.008, 1.8),
        ] {
            let link = Link {
                jitter,
                ..link(mbit, 0.02)
            };
            let (took, queues) = upload(link, (link.rate.0 * 12.0) as u64);
            assert!(took < 12.0 * times, "{mbit} {jitter}: {took}");
            let standing = queue(&queues, 3.0).1;
            assert!(standing < 0.008, "{mbit} {jitter}: {standing}");
        }
    }

    /// Another sender's 30 ms, there whatever this upload does: a small share of the link moves
    /// it little at each trial, which is no reason to go on.
    #[test]
    fn a_queue_of_anothers_is_not_grown_into_under_jitter() {
        let link = Link {
            jitter: 0.008,
            rival: 173,
            ..link(30.0, 0.02)
        };
        let (_, queues) = upload(link, 15_000_000);
        let mut late: Vec<f64> = queues.iter().filter(|q| q.0 > 3.0).map(|q| q.1).collect();
        late.sort_by(f64::total_cmp);
        let most = late[late.len() * 95 / 100];
        assert!(most < 0.045, "{most}");
    }

    #[test]
    fn a_link_that_slows_or_speeds_up_is_followed() {
        let mut slows = link(15.0, 0.1);
        (slows.rate.1, slows.step) = (6e6 / 8.0, 4.0);
        let (_, queues) = upload(slows, 15_000_000);
        assert!(queue(&queues, 8.0).1 < 0.015);
        let mut speeds = link(6.0, 0.1);
        (speeds.rate.1, speeds.step) = (15e6 / 8.0, 4.0);
        // 3 MB in the first four seconds, and the rest at 15 Mbit/s.
        let (took, _) = upload(speeds, 18_000_000);
        assert!(took < 4.0 + 15.0 * 8.0 / 15.0 * 1.06 + 4.0, "{took}");
    }

    #[test]
    fn neither_a_drifting_clock_nor_a_downlink_queue_slows_it() {
        let plain = upload(link(6.0, 0.02), 40_000_000).0;
        for drift in [-2e-4, 2e-4] {
            let took = upload(
                Link {
                    drift,
                    ..link(6.0, 0.02)
                },
                40_000_000,
            )
            .0;
            assert!(took < plain * 1.03, "{drift}: {took} against {plain}");
        }
        let downlink = Link {
            downlink: 0.03,
            ..link(6.0, 0.02)
        };
        let took = upload(downlink, 40_000_000).0;
        assert!(took < plain * 1.1, "{took} against {plain}");
    }
}
