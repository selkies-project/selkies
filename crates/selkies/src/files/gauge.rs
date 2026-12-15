/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The uplink gauge's rules as plain structs and functions, fed the time and what the sockets
//! read and answering with verdicts, shares, and windows: the ping cadence ([`PingCadence`]),
//! the verdict across a client's sockets ([`verdict_of`]), a small upload's hold on a verdict
//! its old window explains ([`SmallHold`]), a download's share beside its session's stream
//! ([`BesideShare`]), and an upload's window ([`follow_round_trip`], [`upload_window`],
//! [`window_step`]). The mechanism is [`crate::files::pacing`]'s (its module docblock); the
//! sockets, their pings, and the clock stay with [`UplinkGauge`](crate::files::pacing::UplinkGauge),
//! and this file depends on nothing but `std` and the allowance beside it.

use std::collections::VecDeque;

use super::allowance::TRANSFER_CHUNK_DELAY_BUDGET;

/// The excess over the floor that reads as congestion, in microseconds.
pub const INFLATION_US: u32 = 25_000;
/// Seconds between pings on each gauged socket.
pub const PING_INTERVAL: f64 = 0.2;
/// The share of an even split a download beside its session's stream backs off to at the
/// least: under the whole of it, so that the backoff leaves the queue room to drain.
pub const BESIDE_SHARE: f64 = 0.9;
/// How far back a download reads what it and the stream beside it moved: a few of the
/// steer's ticks and of its own verdicts, and short of the seconds a backoff's hold lasts.
pub const BESIDE_WINDOW: f64 = 1.0;

/// The receive window an upload's socket advertises while the pacer allows `rate_bps`
/// (bytes a second) over a path whose least round trip is `floor_s`, its segments `mss`
/// bytes: what the allowance sends in that round trip, which a sender needs on its way to
/// keep the rate, and in [`TRANSFER_CHUNK_DELAY_BUDGET`] more, the burst a gauged transfer
/// may put on its path, and never under two segments.
///
/// A receiver holds a sender only by its window. Reads paused behind megabytes of receive
/// buffer close nothing for megabytes, and reads at the path's rate or over leave the whole
/// buffer advertised, which the sender fills the client's first hop with: a megabyte of
/// modem buffer at 6 Mbit/s is 1.4 s for everything else the client sends, whatever the
/// pacer does next. With the window at this, what the upload can stand in that hop is the
/// chunk budget's worth of its allowance, before the first verdict and whatever the
/// verdicts say.
pub fn upload_window(rate_bps: f64, floor_s: f64, mss: u32) -> u32 {
    let window = rate_bps * (floor_s.max(0.0) + TRANSFER_CHUNK_DELAY_BUDGET);
    (window.min(f64::from(i32::MAX)) as u32).max(mss.saturating_mul(2))
}

/// The window an upload's socket is asked for when `window` is wanted and `set` was asked for
/// last (0 before any): moved only where the two differ by an eighth of `set` or more, so a
/// rate that wavers does not resize the buffer at every piece.
pub fn window_step(set: u32, window: u32) -> u32 {
    if set > 0 && window.abs_diff(set) < set / 8 {
        set
    } else {
        window
    }
}

/// The round trip an upload's window covers: the least of the gauged sockets' `floors`, or
/// `own`, the least the upload's own connection has measured, where that is longer, and 0
/// with neither.
pub fn follow_round_trip(floors: impl IntoIterator<Item = f64>, own: Option<f64>) -> f64 {
    floors
        .into_iter()
        .reduce(f64::min)
        .into_iter()
        .chain(own)
        .reduce(f64::max)
        .unwrap_or(0.0)
}

/// When the gauged sockets are pinged next: every [`PING_INTERVAL`].
#[derive(Clone, Copy, Debug)]
pub struct PingCadence {
    last: f64,
}

impl Default for PingCadence {
    fn default() -> Self {
        PingCadence {
            last: f64::NEG_INFINITY,
        }
    }
}

impl PingCadence {
    /// Whether a ping is due at `now`, which then counts as sent.
    pub fn due(&mut self, now: f64) -> bool {
        if now - self.last >= PING_INTERVAL {
            self.last = now;
            true
        } else {
            false
        }
    }
}

/// One gauged socket's fresh round trip.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// The round trip, in microseconds.
    pub rtt_us: u32,
    /// The floor it was folded into as it arrived, in microseconds.
    pub floor_us: u32,
    /// What the socket's way back holds, in seconds, where an upload's gauge reads it.
    pub way_back_s: Option<f64>,
}

impl Reading {
    /// The queue the reading stands for, in microseconds: its excess over its floor, or what
    /// the way back holds where that is told and the lesser.
    pub fn excess_us(&self) -> u32 {
        let over = self.rtt_us.saturating_sub(self.floor_us);
        self.way_back_s.map_or(over, |held| {
            let held = (held.max(0.0) * 1e6).min(f64::from(u32::MAX)) as u32;
            held.min(over)
        })
    }
}

/// One verdict across fresh `readings` and the largest excess among them: congested where any
/// stands more than [`INFLATION_US`] over its floor, clear where none does, and `None` with no
/// reading.
pub fn verdict_of(readings: impl IntoIterator<Item = Reading>) -> Option<(bool, u32)> {
    readings.into_iter().fold(None, |verdict, reading| {
        let over = reading.excess_us();
        let (congested, inflation) = verdict.unwrap_or((false, 0));
        Some((congested || over > INFLATION_US, inflation.max(over)))
    })
}

/// A small upload's verdict, congested only where a cut can help
/// ([`UplinkGauge::past_old_window`](crate::files::pacing::UplinkGauge)). While more than twice
/// the held window is still offered, and for up to [`SmallHold::DRAIN_SECONDS`] until a clear
/// verdict follows, the queue is of bytes sent under the old window, which a cut does not call
/// back. And the held window bounds its own queue: an allowance a fifth over the path's rate
/// stands about [`INFLATION_US`] there, so a small upload is cut from twice that.
#[derive(Clone, Copy, Debug, Default)]
pub struct SmallHold {
    /// Until when the queue may be of the window offered before the hold.
    stale: Option<f64>,
}

impl SmallHold {
    /// The longest a small upload's queue is taken for the old window's once that is used up.
    pub const DRAIN_SECONDS: f64 = 2.0;

    /// `verdict` as the hold passes it at `now`, the gauge's last excess `inflation_us`, the
    /// socket last advertising `offered` (where the kernel tells it) with `set` held.
    pub fn verdict(
        &mut self,
        verdict: Option<bool>,
        inflation_us: u32,
        offered: Option<u32>,
        set: u32,
        now: f64,
    ) -> Option<bool> {
        if offered.is_some_and(|o| o > set.saturating_mul(2)) {
            self.stale = Some(now + Self::DRAIN_SECONDS);
        } else if verdict == Some(false) || self.stale.is_some_and(|until| now > until) {
            self.stale = None;
        }
        let mild = inflation_us < 2 * INFLATION_US;
        verdict.filter(|congested| !congested || (self.stale.is_none() && !mild))
    }
}

/// A download's share of the path beside its session's stream
/// ([`UplinkGauge::share_bps`](crate::files::pacing::UplinkGauge::share_bps)): what it and
/// the streams moved, read over the last [`BESIDE_WINDOW`].
#[derive(Clone, Debug, Default)]
pub struct BesideShare {
    /// Where the gauge is a download's: when, with what the download had moved by then and
    /// what the streams had written.
    history: Option<VecDeque<(f64, u64, u64)>>,
    /// What the streams have written while gauged.
    streamed: u64,
    /// The bytes the transfer has moved.
    moved: u64,
    /// Whether the share is yet to be read, its split counted for less than half of
    /// [`BESIDE_WINDOW`].
    unread: bool,
}

impl BesideShare {
    /// A download's share, kept beside its session's stream.
    pub fn beside() -> Self {
        BesideShare {
            history: Some(VecDeque::new()),
            ..Self::default()
        }
    }

    /// Count the `nbytes` the transfer moves next, the streams having written `streamed` more
    /// since the last call (`None` where no gauged socket counts a stream), and return the
    /// least a congested verdict backs the download off to at `now`, in bytes a second:
    /// [`BESIDE_SHARE`] of an even split of what it and the streams moved over the last
    /// [`BESIDE_WINDOW`]. `None` where the gauge is not a download's, where no socket counts a
    /// stream, and until half that window has been read.
    pub fn note(&mut self, nbytes: usize, streamed: Option<u64>, now: f64) -> Option<f64> {
        let stream = streamed.map(|since| {
            self.streamed += since;
            self.streamed
        });
        // What has moved by now: the piece counted here moves after it.
        let so_far = self.moved;
        self.moved += nbytes as u64;
        self.unread = false;
        let history = self.history.as_mut()?;
        let Some(stream) = stream else {
            history.clear();
            return None;
        };
        if history
            .back()
            .is_none_or(|(at, _, _)| now - at >= BESIDE_WINDOW / 10.0)
        {
            history.push_back((now, so_far, stream));
        }
        while history
            .get(1)
            .is_some_and(|(at, _, _)| now - at >= BESIDE_WINDOW)
        {
            history.pop_front();
        }
        let (at, moved, streamed) = *history.front()?;
        let span = now - at;
        if span < BESIDE_WINDOW / 2.0 {
            self.unread = true;
            return None;
        }
        let both = (so_far - moved) + stream.saturating_sub(streamed);
        Some(BESIDE_SHARE * both as f64 / span / 2.0)
    }

    /// Whether the last [`BesideShare::note`] had a stream to split the path with and too
    /// little of the split counted to say the share.
    pub fn unread(&self) -> bool {
        self.unread
    }
}
