/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An adaptive transfer pacer's allowance as a plain struct: its token bucket and congestion
//! state, fed the time and the gauge's verdicts and answering with the wait a transfer owes.
//! The rules are [`crate::files::pacing`]'s (its module docblock); this file holds them apart
//! from the sockets and the clock that feed them, and depends on nothing but `std`.

use std::collections::VecDeque;

/// A gauged transfer moves in chunks sized to what its current rate drains in this fraction
/// of a second, so each chunk's burst onto the link stays under the gauge's own inflation
/// threshold at any rate ([`gauged_chunk_size`](crate::files::pacing::gauged_chunk_size)).
pub const TRANSFER_CHUNK_DELAY_BUDGET: f64 = 0.0125;

/// What one gauge verdict tells an [`Allowance`] ([`Allowance::verdict`]).
#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    /// The queue stood past what congests.
    pub congested: bool,
    /// The path read clear; neither flag is a verdict that holds the allowance.
    pub clear: bool,
    /// What a full cut multiplies the allowance by.
    pub cut: f64,
    /// What a clear verdict past slow start adds, in bytes a second.
    pub step: f64,
    /// The queue the gauge read over its floor, in microseconds.
    pub inflation_us: Option<u32>,
    /// What a congested verdict takes the allowance to beside its session's stream.
    pub share_bps: Option<f64>,
}

/// An adaptive pacer's allowance: its token bucket and congestion state, and the decisions
/// [`TransferPacer`](crate::files::pacing::TransferPacer) takes on them. It keeps no clock and
/// does no I/O: every call takes `now` in seconds on one monotonic clock
/// ([`monotonic`](crate::files::pacing::monotonic)), and a wait it asks for is the caller's to
/// sleep.
pub struct Allowance {
    static_bps: u64,
    adaptive: bool,
    pub(super) rate_bps: f64,
    tokens: f64,
    pub(super) ts: f64,
    congested: bool,
    pub(super) probe_ceiling: Option<f64>,
    pub(super) slow_start: bool,
    pub(super) hold_until: f64,
    last_inflation_us: Option<u32>,
    /// Whether the hold in force has brought the allowance down to what the transfers moved.
    aligned: bool,
    /// What the transfers have drained in all, when and how much of it they had within the
    /// last [`Self::USED_SECONDS`] (oldest first), and the rate that shows.
    drained: f64,
    drains: VecDeque<(f64, f64)>,
    pub(super) used_bps: Option<f64>,
    /// `used_bps` at the verdict before.
    last_used_bps: Option<f64>,
    /// A queue was read behind the transfers since their last restart.
    queued: bool,
    /// Whether the transfers paused for longer than that window since the last reading: they
    /// have not shown the allowance filled, whatever they showed before the pause.
    pub(super) paused: bool,
}

impl Allowance {
    /// The rate no cut goes under.
    pub const RATE_FLOOR: f64 = 48.0 * 1024.0;
    /// The seconds a cut holds growth and further cuts while the queue it cut for drains.
    pub const HOLD_SECONDS: f64 = 1.5;
    /// The seconds back the transfers' own rate is read over, and the share of the allowance
    /// they must have moved in them for a clear verdict to raise it: an allowance the
    /// transfers leave unfilled was not what the path carried, and a clear verdict says
    /// nothing of it. The seconds are a verdict's and a quarter more, read up to the verdict
    /// itself: an allowance just doubled is found nine tenths filled by the next verdict
    /// where the sender keeps up, so the ramp toward an unknown link is as steep as it was,
    /// and one the path already holds under is not doubled again. An allowance over the
    /// path's rate is a queue in the path, the longer the further over: four fifths keeps
    /// it within a quarter of that rate.
    pub const USED_SECONDS: f64 = 0.25;
    pub const FILLED: f64 = 0.8;
    pub const CLIMBING: f64 = 1.1;
    /// The rate a path is slow under, in bytes a second: a small transfer fills it for
    /// seconds, and everything else sent over it waits meanwhile.
    pub const SLOW_BPS: f64 = 2_500_000.0;
    /// The least a watched transfer moves, and the least it takes, for its rate to count.
    pub const WATCHED_BYTES: u64 = 512 * 1024;
    pub const WATCHED_SECONDS: f64 = 0.5;
    /// The queue an allowance at the path's rate stands, in microseconds: the chunk budget
    /// its window and its bursts carry over the round trip ([`TRANSFER_CHUNK_DELAY_BUDGET`]).
    /// An unfilled allowance with a deeper one behind a clear verdict is over the path's rate,
    /// and comes down to its transfers' use ([`Allowance::verdict`]).
    pub const STANDING_US: u32 = (TRANSFER_CHUNK_DELAY_BUDGET * 1e6) as u32;
    /// The idle seconds after which the allowance is stale and the multiplicative ramp is
    /// re-entered (TCP's restart after idle), and the transfers' rate is read afresh.
    pub const RESTART_SECONDS: f64 = 10.0;

    /// A new allowance at `now`: `static_bps` caps it (0 for none) and `adaptive` lets verdicts
    /// steer it.
    pub fn new(static_bps: u64, adaptive: bool, now: f64) -> Self {
        let rate = if static_bps > 0 {
            static_bps as f64
        } else {
            256.0 * 1024.0
        };
        Allowance {
            static_bps,
            adaptive,
            rate_bps: rate,
            tokens: rate * 0.5,
            ts: now,
            congested: false,
            probe_ceiling: None,
            slow_start: true,
            hold_until: 0.0,
            last_inflation_us: None,
            aligned: false,
            drained: 0.0,
            drains: VecDeque::new(),
            used_bps: None,
            last_used_bps: None,
            queued: false,
            paused: false,
        }
    }

    /// The allowance in force, in bytes per second.
    pub fn rate_bps(&self) -> f64 {
        self.rate_bps
    }

    /// The static cap, or effectively unbounded when purely adaptive.
    fn ceiling(&self) -> f64 {
        if self.static_bps > 0 {
            self.static_bps as f64
        } else {
            64.0 * 1024.0 * 1024.0 * 1024.0
        }
    }

    /// Fold the transfers' pause since the last piece, if they took one, into the reading at
    /// `now`: one longer than [`Self::USED_SECONDS`] is no rate of theirs, and the
    /// reading starts over, the allowance not shown filled until it is read again where the
    /// transfers had shown it a rate before; one as long as
    /// [`Self::RESTART_SECONDS`] ends the transfers, and the next start afresh, as
    /// the allowance's ramp does. A pacer that never read a rate starts as a new transfer
    /// does: held there, the first transfer's ramp ends a doubling short of the overshoot
    /// whose cuts find the path's rate, at an allowance over it whose window keeps a queue
    /// just under what a verdict cuts for. Called before a verdict and again as the piece
    /// drains, so the second call finds nothing left to discard.
    pub fn note_pause(&mut self, now: f64) {
        let idle = now - self.ts;
        if idle > Self::RESTART_SECONDS {
            self.slow_start = true;
            self.queued = false;
        }
        if idle > Self::USED_SECONDS && (self.used_bps.is_some() || !self.drains.is_empty()) {
            self.paused = idle < Self::RESTART_SECONDS && self.used_bps.is_some();
            self.drains.clear();
            self.used_bps = None;
        }
    }

    /// Whether a transfer too small to find the path's rate is paced at the allowance in
    /// force: the transfers of the last [`Self::RESTART_SECONDS`] read a queue on a
    /// slow path, so the allowance is near its rate and needs no ramp.
    pub fn paces_small(&self, now: f64) -> bool {
        self.queued && self.rate_bps < Self::SLOW_BPS && now - self.ts < Self::RESTART_SECONDS
    }

    /// Hold the allowance as a cut does, for a small transfer about to be paced. What its
    /// sender has out before its first piece is held is a queue from before the pacing, over
    /// in the hold; cut for it, the transfer would end before its allowance was back.
    pub fn settle(&mut self, now: f64) {
        if !self.congested {
            self.congested = true;
            self.probe_ceiling = Some(self.rate_bps.max(2.0 * Self::RATE_FLOOR));
        }
        self.hold_until = now + Self::HOLD_SECONDS;
        self.aligned = true;
    }

    /// Take the path's rate from a transfer nothing paced, `moved` bytes in `seconds`, where
    /// it read a queue (`queued`). Without one the sender may be what was slow, and a paced
    /// transfer of the last [`Self::RESTART_SECONDS`] knows the path better.
    pub fn learn(&mut self, moved: u64, seconds: f64, queued: bool, now: f64) {
        if !queued || moved < Self::WATCHED_BYTES || seconds < Self::WATCHED_SECONDS {
            return;
        }
        let rate = moved as f64 / seconds;
        if rate >= Self::SLOW_BPS * Self::FILLED
            || (self.drained > 0.0 && now - self.ts < Self::RESTART_SECONDS)
        {
            return;
        }
        self.note_pause(now);
        self.rate_bps = (rate / Self::FILLED).max(Self::RATE_FLOOR);
        self.slow_start = false;
        self.queued = true;
        self.congested = false;
        self.probe_ceiling = None;
        self.tokens = 0.0;
        self.ts = now;
    }

    /// Drain `nbytes` from the token bucket at `now`; the seconds of overdraw to sleep off, if
    /// any.
    pub fn drain(&mut self, nbytes: usize, now: f64) -> Option<f64> {
        // What the transfers moved up to now, the piece drained here moving after it.
        if self.adaptive {
            self.note_pause(now);
        }
        if self
            .drains
            .back()
            .is_none_or(|(at, _)| now - at >= Self::USED_SECONDS / 10.0)
        {
            let so_far = self.drained;
            self.drains.push_back((now, so_far));
        }
        while self
            .drains
            .get(1)
            .is_some_and(|(at, _)| now - at >= Self::USED_SECONDS)
        {
            self.drains.pop_front();
        }
        if let Some(&(at, before)) = self.drains.front()
            && now - at >= Self::USED_SECONDS / 2.0
        {
            self.used_bps = Some((self.drained - before) / (now - at));
            self.paused = false;
        }
        self.drained += nbytes as f64;
        let limit = self.rate_bps.min(self.ceiling());
        self.tokens = (limit * 0.5).min(self.tokens + (now - self.ts) * limit);
        self.ts = now;
        self.tokens -= nbytes as f64;
        if self.tokens < 0.0 {
            Some(-self.tokens / limit)
        } else {
            None
        }
    }

    /// One congestion-control step on the shared allowance: a congested sample multiplies
    /// the rate down; a clear one probes upward, multiplicatively while no congestion has
    /// ever been seen (the initial ramp toward an unknown link rate), additively by `step`
    /// after (fine-grained probing near the working point, TCP's post-ssthresh split; the
    /// caller sizes the step to its sample cadence).
    ///
    /// The recovery ceiling arms once per congestion epoch, from the rate at the epoch's
    /// first congested sample (ssthresh semantics): arming it per chunk lets a sustained
    /// spike ratchet the ceiling toward the floor, and computing it from the post-backoff
    /// rate pins recovery below the rate itself. Reaching the ceiling releases it so clear
    /// stretches keep probing past the last congested rate; that sawtooth is what keeps a
    /// link that gets faster later reachable.
    ///
    /// A cut also pauses growth and further cuts for a drain window: a sample inside it,
    /// clear or congested, still reflects the queue that cut is draining. Resuming on a clear
    /// would keep the bottleneck queue standing, and the cut never relieves the stream
    /// sharing the link; cutting again on each congested sample would take a fat buffer's
    /// worth of samples to the floor before it empties, and the recovery from there is
    /// additive. Past the window a queue still standing draws another full cut, but one the
    /// gauge measures as shrinking is already draining at the rate in force and gets a
    /// quarter of it: the full cut would only trade the drain's last seconds for a recovery
    /// that takes many times longer. The epoch closes only on a clear sample past that
    /// window: ending it on one inside would let an oscillating gauge re-arm the ceiling from
    /// each freshly cut rate, the same ratchet one flap at a time.
    ///
    /// An allowance its transfers left a fifth or more of unfilled was over what the path
    /// carried, and a cut takes it down to what they moved where that is the lower, no
    /// further than a second cut would; the hold after brings it down to that once more. A
    /// slow start ends a doubling or two past the path's rate, and that excess stands in the
    /// path for as long as the allowance keeps it: on a round trip of 80 ms the cuts alone
    /// took six seconds to bring it under 6 Mbit/s from 16.8, with 110 ms of queue standing
    /// meanwhile. A clear verdict brings such an allowance down to what they moved over four
    /// fifths where the round trip stands more than [`Self::STANDING_US`] over its
    /// floor, and ends slow start: the path holds them under the allowance, and the excess
    /// stands in it under what a verdict cuts for, 22.6 kB behind a 6 Mbit/s uplink where slow
    /// start left 16.8 Mbit/s. A reading more than [`Self::CLIMBING`] times the
    /// verdict before's is of transfers still filling the last doubling, not of what the path
    /// carries, and the allowance holds until it levels off: brought down on one, the first
    /// cut after starts that much lower. With less standing it is the sender that fell short, as in a
    /// transfer's first moments, and the allowance holds.
    ///
    /// `share_bps` is what a congested verdict takes the allowance to, where there is one
    /// ([`UplinkGauge::share_bps`]): toward it a step a verdict from under it, and down to it
    /// from over it.
    ///
    /// [`UplinkGauge::share_bps`]: crate::files::pacing::UplinkGauge::share_bps
    pub fn verdict(&mut self, verdict: Verdict, now: f64) {
        let Verdict {
            congested,
            clear,
            cut,
            step,
            inflation_us,
            share_bps,
        } = verdict;
        let used = self.used_bps;
        let last_used = std::mem::replace(&mut self.last_used_bps, used);
        if congested {
            self.slow_start = false;
            self.queued = true;
            let draining =
                matches!((inflation_us, self.last_inflation_us), (Some(i), Some(l)) if i < l);
            self.last_inflation_us = inflation_us;
            // Under its share beside its session's stream, the queue is the steer's, which
            // keeps one standing as it works: the verdict on it holds the download nowhere,
            // and it takes its share a step at a time, as on a clear path.
            if let Some(share) = share_bps.filter(|share| self.rate_bps < *share) {
                if self
                    .used_bps
                    .is_none_or(|used| used >= Self::FILLED * self.rate_bps)
                {
                    self.rate_bps = (self.rate_bps + step).min(share).min(self.ceiling());
                }
                return;
            }
            // Over its share, the same verdict takes it down to the share: what a slow start
            // or a clear stretch added over it is the stream's again once the steer's queue
            // stands. The share is the split the two are measured at, not a cut for a queue,
            // and is followed down through a hold too.
            if let Some(share) = share_bps.filter(|share| self.rate_bps > *share) {
                if !self.congested {
                    self.congested = true;
                    self.probe_ceiling = Some(self.rate_bps.max(2.0 * Self::RATE_FLOOR));
                }
                self.rate_bps = share.max(Self::RATE_FLOOR);
                if now >= self.hold_until {
                    self.hold_until = now + Self::HOLD_SECONDS;
                    self.aligned = false;
                }
                return;
            }
            // What the transfers moved, where they left a fifth of the allowance or more
            // unfilled: the path did not carry the allowance, and the excess stands in it
            // as a queue until the allowance comes down.
            let moved = self
                .used_bps
                .filter(|used| *used < Self::FILLED * self.rate_bps);
            let least = share_bps.map_or(Self::RATE_FLOOR, |share| share.min(self.rate_bps));
            let mut eased = cut;
            if !self.congested {
                self.congested = true;
                self.probe_ceiling = Some(self.rate_bps.max(2.0 * Self::RATE_FLOOR));
            } else if now < self.hold_until {
                if let Some(moved) = moved.filter(|_| !self.aligned) {
                    self.rate_bps = moved
                        .max(self.rate_bps * cut)
                        .max(Self::RATE_FLOOR)
                        .max(least);
                    self.aligned = true;
                }
                return;
            } else if draining {
                eased = 1.0 - (1.0 - cut) / 4.0;
            }
            let to = self.rate_bps * eased;
            let to = moved.map_or(to, |moved| to.min(moved.max(to * cut)));
            self.rate_bps = to.max(Self::RATE_FLOOR).max(least);
            self.hold_until = now + Self::HOLD_SECONDS;
            self.aligned = false;
            return;
        }
        self.last_inflation_us = None;
        if !clear || now < self.hold_until {
            return;
        }
        self.congested = false;
        let mut ceiling = self.probe_ceiling;
        if matches!(ceiling, Some(c) if self.rate_bps >= c) {
            self.probe_ceiling = None;
            ceiling = None;
        }
        let bound = ceiling.unwrap_or(self.rate_bps * 4.0).min(self.ceiling());
        if self.paused {
            return;
        }
        if let Some(used) = self
            .used_bps
            .filter(|used| *used < Self::FILLED * self.rate_bps)
        {
            let level = last_used.is_some_and(|last| used <= last * Self::CLIMBING);
            if level && inflation_us.is_some_and(|i| i > Self::STANDING_US) {
                self.rate_bps = (used / Self::FILLED).max(Self::RATE_FLOOR);
                self.slow_start = false;
            }
            return;
        }
        self.rate_bps = if self.slow_start {
            (self.rate_bps * 2.0).min(bound)
        } else {
            (self.rate_bps + step).min(bound)
        };
    }
}
