/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a WebTransport connection may have in flight, and what its path tells the data plane.
//!
//! The rate of the stream is the display's steer's (`ws::steer`), which reads the page's frame
//! acks; the window here only keeps the path from being filled past what it holds. That makes it
//! unlike the controllers quinn brings. A stream limited by its content shows little of its path,
//! so a window derived from the delivery rate alone would shrink to the stream and spread each
//! frame over a round trip; and a radio's stray loss is no congestion, where halving on it
//! leaves a few percent of the path. So the window:
//!
//! - grows while the stream fills it: doubling each round trip until the first sign of a full
//!   path, by an eighth after, and by [`PROBE`] for [`CALM`] after each;
//! - comes down when a queue stands: when the least round trip of a whole round is
//!   [`QUEUE`] over the path's own, to what the path delivered in its own round trip and
//!   [`ALLOWED`];
//! - comes down to the same when a round lost more than [`LITTLE`] and even its least round trip
//!   was [`LATE`]: a hop with little room drops before much of a queue can stand. Stray loss comes
//!   with round trips as short as ever, and leaves the window growing;
//! - comes down by [`LOSS_CUT`] when two rounds in a row lost more than [`LOSS`] of what they
//!   sent, WebRTC's line between a lossy path and a full one, since a hop that drops rather than
//!   queues shows no delay;
//! - gives up an eighth in a round whose packets a hop marked (ECN), which says full with no loss;
//! - stays where it is while the stream does not fill it and nothing stands.
//!
//! A stream that fills its path for long never lets the queue go, and the path's round trip would
//! be taken for longer and longer, so now and then a cut goes further ([`DRAIN`]). One that does
//! not fill it, as a still screen, shows a round trip or two of a few packets: neither their loss
//! ([`FEW`]) nor their number brings the window down to what they were.
//!
//! A download beside the stream keeps a queue of its own, and a window that yields to every queue
//! would leave it all of the path. A queue of the stream's own is gone a round trip after the
//! window came down; one that still stands after [`STANDS`] of them is another flow's, and the
//! window then takes a share as TCP's CUBIC does ([`Share`]), from what one loss would have left of
//! it before it yielded: up to the first loss, and from then on along CUBIC's curve. On a hop that
//! never drops, each step up has to bring more across, which it does until the stream has most of
//! the path. A step that brings nothing, and the time ([`LOOK_AGAIN`]), have the window yield again:
//! it goes on from where it was if the queue is still another's; the share is over once the queue is
//! gone.
//!
//! A delay that stood on while the window came down, and then is gone at once, was no queue: a
//! radio's comes and goes so, and what was yielded to it comes back.
//!
//! The path's own round trip is the least of the last [`FLOOR_SPAN`] to twice that, so a longer
//! route becomes the path's own within that time.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory};
use tokio::sync::Notify;

/// How far over the path's own round trip a round's least one stands before it is a queue: over
/// the 25 ms a peer may hold an acknowledgment back.
const QUEUE: Duration = Duration::from_millis(30);
/// How far over it stands where the round also lost more than a [`LITTLE`] before the path is
/// full.
const LATE: Duration = Duration::from_millis(5);
const LITTLE: f64 = 0.02;
/// The packets a round may lose and count as one that lost little: of a few, one is a large share.
const FEW: u64 = 2;
/// The queue a full path is left with, or an eighth of a round trip where that is more.
const ALLOWED: Duration = Duration::from_millis(10);
/// What a cut leaves instead of the path's round trip once in a [`DRAIN_EVERY`], so that the queue
/// empties and the path's own round trip shows again.
const DRAIN: f64 = 0.75;
const DRAIN_EVERY: Duration = Duration::from_secs(5);
/// The least a cut leaves of a window the stream did not fill: what came across then tells of the
/// stream and not of the path.
const UNFILLED_CUT: f64 = 0.7;
/// The share the window grows by in a round trip, and for [`CALM`] after the path was full.
const GROWTH: f64 = 1.0 / 8.0;
const PROBE: f64 = 1.0 / 32.0;
const CALM: Duration = Duration::from_secs(2);
/// The round trips a queue outlasts a cut by before it is another flow's.
const STANDS: u32 = 2;
/// What a window that shares its path grows by in a round trip until the first loss, and how much
/// larger it is each time what it brings is looked at until then.
const RAMP: f64 = 0.5;
const RAMP_STEP: f64 = 2.0;
/// How long a share goes on before the window yields once more, to see whose the queue is by then,
/// and how long its window is remembered, to go on from where the queue is another's still.
const LOOK_AGAIN: Duration = Duration::from_secs(10);
/// The least of a step that has to show in what comes across, and how long a window whose step did
/// not grows no more and yields to a queue that shrinks with it.
const SHOWS: f64 = 0.4;
const REST: Duration = Duration::from_secs(2);
/// The rest doubles each time in a row a step brought nothing, up to this.
const REST_MOST: Duration = Duration::from_secs(16);
/// The queue past which a window that shares its path grows no more: a hop that holds more only
/// makes the picture older.
const SHARED_QUEUE: Duration = Duration::from_millis(500);
/// What a loss leaves of a window on a shared path, and the pace of its curve back: CUBIC's own.
const SHARE_CUT: f64 = 0.7;
const SHARE_PACE: f64 = 0.4;
/// What a round marked by the path leaves of the window.
const MARK_CUT: f64 = 0.875;
/// The share of a round lost past which it counts as congestion.
const LOSS: f64 = 0.10;
/// What two such rounds leave of the window.
const LOSS_CUT: f64 = 0.7;
/// How long the loss a path showed is told of ([`Path::loss`]).
const LOSS_MEMORY: Duration = Duration::from_secs(3);
/// The least a round is watched for: shorter, a path of a millisecond would be judged by a packet.
const ROUND_MIN: Duration = Duration::from_millis(50);
/// How long a least round trip is kept, at least.
const FLOOR_SPAN: Duration = Duration::from_secs(10);
/// The packets the window opens at and never goes under.
const START_PACKETS: u64 = 32;
const LEAST_PACKETS: u64 = 8;
/// What may go past the window where the page asked for a sign of life ([`Path::speak`]): the
/// shards queued ahead of it, and QUIC's probes before it, two at each doubling of the silence.
const SPOKEN_PACKETS: u64 = 24;
/// The most in flight, far over what any stream fills.
const MOST: u64 = 16 * 1024 * 1024;

/// What a connection's controller tells the rest of its link.
#[derive(Debug, Default)]
pub struct Path {
    window: AtomicU64,
    /// The share of what was sent that was lost of late, as an `f64`'s bits.
    loss: AtomicU64,
    /// Whether the page asked for a sign of life ([`Path::speak`]).
    asked: AtomicBool,
    /// Woken when acknowledgments made room.
    pub room: Notify,
}

impl Path {
    /// The share of what was sent that was lost over the last few seconds.
    pub fn loss(&self) -> f64 {
        f64::from_bits(self.loss.load(Ordering::Relaxed))
    }

    /// Let a few packets go though the window is full, until the next acknowledgment: the page
    /// heard nothing for a while. After an outage all that is in flight is lost, and what would
    /// show it, a probe of QUIC's own, may be seconds off.
    pub fn speak(&self) {
        self.asked.store(true, Ordering::Relaxed);
    }

    /// The bytes that may be in flight.
    pub fn window(&self) -> u64 {
        self.window.load(Ordering::Relaxed)
    }
}

/// Makes the controller of one connection, which reports to its [`Path`].
pub struct WindowFactory(pub Arc<Path>);

impl ControllerFactory for WindowFactory {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Window::new(self.0.clone(), now, mtu))
    }
}

/// The least of a span of samples, forgotten in two halves.
#[derive(Clone, Debug)]
struct Floor {
    since: Instant,
    now: Option<Duration>,
    before: Option<Duration>,
}

impl Floor {
    fn take(&mut self, sample: Duration, at: Instant) -> Duration {
        if at.saturating_duration_since(self.since) >= FLOOR_SPAN {
            self.since = at;
            self.before = self.now.take();
        }
        let least = self.now.map_or(sample, |least| least.min(sample));
        self.now = Some(least);
        self.before.map_or(least, |before| before.min(least))
    }
}

/// A queue that stands.
#[derive(Clone, Copy, Debug)]
struct Stands {
    since: Instant,
    /// The longest least round trip of a round meanwhile, and the last one.
    longest: Duration,
    last: Duration,
    /// The window before the first cut for it.
    before: u64,
}

impl Stands {
    /// Whether it stood on while the window came down, for longer than what was in flight by then
    /// tells of. One of the stream's own is as much smaller as the window is.
    fn held_up(&self, now: Instant, window: u64) -> bool {
        2 * window <= self.before
            && 5 * self.last >= 4 * self.longest
            && 2 * now.saturating_duration_since(self.since) > 3 * self.longest
    }
}

/// What a window on a path it shares goes by.
#[derive(Clone, Debug)]
struct Share {
    since: Instant,
    /// Since the last loss, when it was and the packets of the window that lost: it is back at
    /// those along CUBIC's curve. `None` before the first.
    lost: Option<(Instant, f64)>,
    /// The window the last step began at, and the bytes a second it brought across.
    from: u64,
    brought: f64,
    step: Step,
}

/// Where a step up on a shared path stands.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Counting what a window brings across for a round trip: once it had one to show, since
    /// when, how many bytes, and whether the stream ran out meanwhile.
    Count {
        after: Instant,
        bytes: u64,
        short: bool,
    },
    Grow,
}

/// The controller of one connection.
#[derive(Clone, Debug)]
pub struct Window {
    path: Arc<Path>,
    bytes: u64,
    mtu: u64,
    /// Until the first queue or loss the window doubles each round trip it is filled.
    starting: bool,
    floor: Floor,
    round_from: Instant,
    /// Of the round so far: its least round trip, the bytes acknowledged and lost, and whether
    /// the stream filled the window, and ran out of what to send.
    least: Option<Duration>,
    acked: u64,
    lost: u64,
    filled: bool,
    ran_out: bool,
    /// Whether the round before lost too much.
    lossy: bool,
    /// When a round last lost anything, and when one last found the path full.
    lost_at: Option<Instant>,
    full_at: Option<Instant>,
    /// Whether a hop marked a packet of the round.
    marked: bool,
    stands: Option<Stands>,
    share: Option<Share>,
    /// When a step up last brought nothing, and how long none is tried again.
    alone_at: Option<Instant>,
    rest: Duration,
    /// When a share last ended, the window it goes on from, and what it went by.
    shared: Option<(Instant, u64, Share)>,
    /// When a cut last let the queue go.
    drained_at: Option<Instant>,
}

impl Window {
    fn new(path: Arc<Path>, now: Instant, mtu: u16) -> Window {
        let mtu = u64::from(mtu);
        let window = Window {
            path,
            bytes: START_PACKETS * mtu,
            mtu,
            starting: true,
            floor: Floor {
                since: now,
                now: None,
                before: None,
            },
            round_from: now,
            least: None,
            acked: 0,
            lost: 0,
            filled: false,
            ran_out: false,
            lossy: false,
            lost_at: None,
            full_at: None,
            marked: false,
            stands: None,
            share: None,
            alone_at: None,
            rest: REST,
            shared: None,
            drained_at: None,
        };
        window.tell();
        window
    }

    fn tell(&self) {
        self.path.window.store(self.bytes, Ordering::Relaxed);
    }

    fn set(&mut self, bytes: u64) {
        self.bytes = bytes.clamp(LEAST_PACKETS * self.mtu, MOST);
        self.tell();
    }

    /// Judge the round that ends at `now`, on a path whose own round trip is `floor`.
    fn judge(&mut self, now: Instant, floor: Duration) {
        let took = now.saturating_duration_since(self.round_from);
        let sent = self.acked + self.lost;
        let few = self.lost <= FEW * self.mtu;
        let lossy = !few && self.lost as f64 > LOSS * sent as f64;
        if sent > 0 {
            // A round that waited for its packets says no more than any other.
            let weighs = took.min(2 * floor.max(ROUND_MIN));
            let kept = (-weighs.as_secs_f64() / LOSS_MEMORY.as_secs_f64()).exp();
            let share = self.lost as f64 / sent as f64;
            let loss = self.path.loss() * kept + share * (1.0 - kept);
            if self.lost > 0 {
                self.lost_at = Some(now);
            }
            // A path that lost nothing for as long has nothing to insure against.
            let told = self
                .lost_at
                .is_some_and(|at| now.saturating_duration_since(at) < LOSS_MEMORY);
            let loss = if told { loss } else { 0.0 };
            self.path.loss.store(loss.to_bits(), Ordering::Relaxed);
        }
        let least = self.least.unwrap_or(floor);
        let over = least.saturating_sub(floor);
        let little = few || self.lost as f64 <= LITTLE * sent as f64;
        let brought = self.acked as f64 / took.as_secs_f64().max(0.001);
        if over <= QUEUE {
            // One that held up, and is gone at once, was a delay of the path's: a radio's comes and
            // goes so. What was yielded to it comes back.
            if let Some(stood) = self.stands.take()
                && self.share.is_none()
                && stood.held_up(now, self.bytes)
                && self.lost_at.is_none_or(|at| at < stood.since)
            {
                self.set(stood.before);
            }
            if let Some(share) = self.share.take() {
                self.full_at = Some(now);
                self.shared = Some((now, self.bytes, share));
            }
        } else if self.share.is_none() && self.is_shared(now, least, over) {
            self.share = Some(self.share_again(now, least));
        }
        if let Some(share) = self.share.take() {
            let gives_way = !little || self.marked;
            self.share = self.shared(now, share, least, over, gives_way);
        } else if over > QUEUE || !little && over > LATE || self.marked {
            self.starting = false;
            self.full_at = Some(now);
            let drained = self
                .drained_at
                .is_some_and(|at| now.saturating_duration_since(at) < DRAIN_EVERY);
            let held = if drained {
                floor + ALLOWED.max(floor / 8)
            } else {
                self.drained_at = Some(now);
                floor.mul_f64(DRAIN)
            };
            let mut most = brought * held.as_secs_f64();
            if !self.filled {
                most = most.max(self.bytes as f64 * UNFILLED_CUT);
            }
            if self.marked {
                most = most.min(self.bytes as f64 * MARK_CUT);
            }
            self.set(self.bytes.min(most as u64));
        } else if lossy && self.lossy {
            self.starting = false;
            self.set((self.bytes as f64 * LOSS_CUT) as u64);
        } else if self.filled && !lossy && !self.starting {
            let calm = self
                .full_at
                .is_some_and(|at| now.saturating_duration_since(at) < CALM);
            let growth = if calm { PROBE } else { GROWTH };
            let rounds = took.as_secs_f64() / floor.as_secs_f64().max(0.001);
            let step = self.bytes as f64 * growth * rounds.min(4.0);
            self.set(self.bytes + step as u64);
        }
        self.lossy = lossy;
        self.round_from = now;
        self.least = None;
        self.acked = 0;
        self.lost = 0;
        self.filled = false;
        self.ran_out = false;
        self.marked = false;
    }

    /// Whether the queue that stands, `least` the round's least round trip, is another flow's: it
    /// outlasted the cuts for it, though the stream fills what they left.
    fn is_shared(&mut self, now: Instant, least: Duration, over: Duration) -> bool {
        let stands = self.stands.get_or_insert(Stands {
            since: now,
            longest: least,
            last: least,
            before: self.bytes,
        });
        stands.longest = stands.longest.max(least);
        stands.last = least;
        let stands = *stands;
        // A share told what the hop carries at least: a queue this window could not have made
        // there is another's, whatever a step brought.
        let others = self.shared.as_ref().is_some_and(|(at, _, last)| {
            now.saturating_duration_since(*at) < LOOK_AGAIN
                && over.as_secs_f64() * last.brought > 2.0 * self.bytes as f64
        });
        self.filled
            && (others || !self.rests(now))
            && now.saturating_duration_since(stands.since) > STANDS * stands.longest
    }

    /// Whether a step up brought nothing a short while ago.
    fn rests(&self, now: Instant) -> bool {
        self.alone_at
            .is_some_and(|at| now.saturating_duration_since(at) < self.rest)
    }

    /// A share from where the last one was not long ago, else from what one cut would have left of
    /// the window the queue was met with: those made since were for a queue of the stream's own,
    /// which would have shrunk with the window, and the round's least round trip `least` with it.
    fn share_again(&mut self, now: Instant, least: Duration) -> Share {
        let last = self
            .shared
            .take()
            .filter(|(at, ..)| now.saturating_duration_since(*at) < LOOK_AGAIN);
        if let Some((_, bytes, last)) = last {
            self.set(self.bytes.max(bytes));
            let most = self.bytes as f64 / self.mtu as f64;
            // On the flat of the curve.
            let flat = Duration::from_secs_f64((most * (1.0 - SHARE_CUT) / SHARE_PACE).cbrt());
            let lost = last.lost.and(now.checked_sub(flat)).map(|at| (at, most));
            // What it brought is still what a step has to better: counted anew, it would be what
            // the window brought that had just yielded.
            let step = if last.brought > 0.0 {
                Step::Grow
            } else {
                counts(now + least)
            };
            return Share {
                since: now,
                lost,
                step,
                ..last
            };
        }
        if let Some(stands) = self.stands
            && 2 * least > stands.longest
        {
            let one_cut = stands.before as f64 * SHARE_CUT;
            self.set(self.bytes.max(one_cut as u64));
        }
        Share {
            since: now,
            lost: None,
            from: self.bytes,
            brought: 0.0,
            // What comes across tells of the window a round trip ago.
            step: counts(now + least),
        }
    }

    /// Move the window of a shared path at the end of a round whose least round trip was `trip`,
    /// `over` of it queue: `None` where the queue turned out to be the stream's own.
    fn shared(
        &mut self,
        now: Instant,
        mut share: Share,
        trip: Duration,
        over: Duration,
        gives_way: bool,
    ) -> Option<Share> {
        let mtu = self.mtu as f64;
        let bytes = self.bytes as f64;
        if now.saturating_duration_since(share.since) >= LOOK_AGAIN {
            self.stands = None;
            self.shared = Some((now, self.bytes, share));
            return None;
        }
        // One cut for the losses of one round trip.
        let cut = share
            .lost
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < trip);
        if gives_way && !cut {
            self.set((bytes * SHARE_CUT) as u64);
            // From now on it is loss that ends its growth.
            share.lost = Some((now, bytes / mtu));
            share.step = Step::Grow;
            return Some(share);
        }
        if let Step::Count {
            after,
            bytes: had,
            short,
        } = share.step
        {
            // What comes across tells of the window a round trip ago.
            let counted = now.saturating_duration_since(after);
            if counted.is_zero() {
                return Some(share);
            }
            let had = had + self.acked;
            let short = short || self.ran_out;
            if counted < trip {
                share.step = Step::Count {
                    after,
                    bytes: had,
                    short,
                };
                return Some(share);
            }
            let brought = had as f64 / counted.as_secs_f64();
            let step = bytes / share.from as f64;
            // A stream that needs no more brings no more, whoever's the queue is.
            if !short && brought < share.brought * (1.0 + SHOWS * (step - 1.0)) {
                self.set(share.from);
                self.stands = None;
                self.shared = Some((now, share.from, share));
                if self.alone_at.replace(now).is_some() {
                    self.rest = (2 * self.rest).min(REST_MOST);
                }
                return None;
            }
            if !short && share.brought > 0.0 {
                (self.alone_at, self.rest) = (None, REST);
            }
            share.from = self.bytes;
            share.brought = brought;
            share.step = Step::Grow;
        }
        if !self.filled || self.ran_out || over > SHARED_QUEUE {
            return Some(share);
        }
        if share.lost.is_none() && self.rests(now) {
            return Some(share);
        }
        let trips = now.saturating_duration_since(self.round_from).as_secs_f64()
            / trip.as_secs_f64().max(0.001);
        if let Some((at, most)) = share.lost {
            let back = (most * (1.0 - SHARE_CUT) / SHARE_PACE).cbrt();
            let since = (now.saturating_duration_since(at) + trip).as_secs_f64();
            let curve = (SHARE_PACE * (since - back).powi(3) + most) * mtu;
            // No slower than a TCP of old would (RFC 9438, 4.3).
            let reno = bytes + 3.0 * 0.3 / 1.7 * mtu * trips;
            self.set(curve.max(reno).min(bytes * 1.5) as u64);
            return Some(share);
        }
        self.set((bytes * (1.0 + RAMP * trips.min(2.0))) as u64);
        if self.bytes as f64 >= share.from as f64 * RAMP_STEP {
            share.step = counts(now + trip);
        }
        Some(share)
    }
}

/// A count of what comes across from `after` on.
fn counts(after: Instant) -> Step {
    Step::Count {
        after,
        bytes: 0,
        short: false,
    }
}

impl Window {
    /// A packet sent at `sent` was acknowledged.
    fn acknowledged(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool) {
        self.path.asked.store(false, Ordering::Relaxed);
        self.acked += bytes;
        let trip = now.saturating_duration_since(sent);
        self.least = Some(self.least.map_or(trip, |least| least.min(trip)));
        self.ran_out |= app_limited;
        if !app_limited {
            self.filled = true;
            if self.starting {
                self.set(self.bytes + bytes);
            }
        }
    }
}

impl Controller for Window {
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        _rtt: &quinn_proto::RttEstimator,
    ) {
        self.acknowledged(now, sent, bytes, app_limited);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        _in_flight: u64,
        _app_limited: bool,
        _largest: Option<u64>,
    ) {
        if let Some(least) = self.least {
            let floor = self.floor.take(least, now);
            if now.saturating_duration_since(self.round_from) >= floor.max(ROUND_MIN) {
                self.judge(now, floor);
            }
        }
        self.path.room.notify_waiters();
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.lost += lost_bytes;
        // quinn tells of a packet marked on its way (ECN) as a loss of nothing.
        self.marked |= lost_bytes == 0;
        if is_persistent_congestion {
            self.starting = true;
            self.lossy = false;
            self.least = None;
            (self.acked, self.lost) = (0, 0);
            self.share = None;
            self.stands = None;
            self.set(0);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu);
        self.set(self.bytes);
    }

    fn window(&self) -> u64 {
        if self.path.asked.load(Ordering::Relaxed) {
            self.bytes + SPOKEN_PACKETS * self.mtu
        } else {
            self.bytes
        }
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        START_PACKETS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    const MTU: u64 = 1200;

    /// A path of `rate` bytes a second and `delay` round trip under a window, its sender writing
    /// `offered` bytes a second in frames of a sixtieth, every `lose`th packet lost.
    struct Sim {
        window: Window,
        now: Instant,
        rate: f64,
        delay: f64,
        /// The most an answer is late by, one more than the next.
        late: f64,
        offered: f64,
        lose: u64,
        free: Instant,
        out: VecDeque<(Instant, Instant, bool)>,
        waiting: f64,
        packets: u64,
        queue: f64,
        /// The queue in seconds past which the hop drops what comes, and how much it dropped.
        holds: f64,
        dropped: u64,
        /// The queue in seconds past which the hop marks what comes.
        marks: f64,
        rival: Option<Cubic>,
    }

    /// A download on the same hop: TCP's CUBIC (RFC 9438), or a window that never moves.
    struct Cubic {
        fixed: bool,
        bytes: f64,
        slow_start: bool,
        most: f64,
        since: Option<Instant>,
        cut_at: Option<Instant>,
        out: VecDeque<(Instant, Instant, bool)>,
        delivered: u64,
    }

    impl Cubic {
        fn new() -> Cubic {
            Cubic {
                fixed: false,
                bytes: 10.0 * MTU as f64,
                slow_start: true,
                most: 0.0,
                since: None,
                cut_at: None,
                out: VecDeque::new(),
                delivered: 0,
            }
        }

        fn settle(&mut self, now: Instant) {
            let mtu = MTU as f64;
            while self.out.front().is_some_and(|(_, back, _)| *back <= now) {
                let (sent, _, lost) = self.out.pop_front().unwrap();
                let trip = now - sent;
                if lost {
                    if self.cut_at.is_none_or(|at| now - at > trip) {
                        self.cut_at = Some(now);
                        self.slow_start = false;
                        self.most = self.bytes / mtu;
                        self.bytes *= 0.7;
                        self.since = None;
                    }
                    continue;
                }
                self.delivered += MTU;
                if self.fixed {
                    continue;
                }
                if self.slow_start {
                    self.bytes += mtu;
                    continue;
                }
                let since = *self.since.get_or_insert(now);
                let back = (self.most * 0.3 / 0.4).cbrt();
                let at = (now - since + trip).as_secs_f64();
                let curve = (0.4 * (at - back).powi(3) + self.most) * mtu;
                let share = mtu / self.bytes;
                self.bytes += ((curve - self.bytes) * share).clamp(0.53 * mtu * share, mtu / 2.0);
            }
        }
    }

    impl Sim {
        fn new(rate: f64, delay_ms: f64, offered: f64, lose: u64) -> Sim {
            let now = Instant::now();
            Sim {
                window: Window::new(Arc::new(Path::default()), now, MTU as u16),
                now,
                rate,
                delay: delay_ms / 1000.0,
                late: 0.0,
                offered,
                lose,
                free: now,
                out: VecDeque::new(),
                waiting: 0.0,
                packets: 0,
                queue: 0.0,
                holds: f64::INFINITY,
                dropped: 0,
                marks: f64::INFINITY,
                rival: None,
            }
        }

        /// Run for `seconds`, a millisecond a step; the most that stood unsent, in seconds of
        /// the offer, and the bytes delivered a second.
        fn run(&mut self, seconds: f64) -> (f64, f64) {
            let (mut most, mut delivered) = (0f64, 0u64);
            for step in 0..(seconds * 1000.0) as u64 {
                self.now += Duration::from_millis(1);
                if step % 16 == 0 {
                    self.waiting += self.offered / 62.5;
                }
                let limited = self.waiting < MTU as f64;
                while self.waiting >= MTU as f64
                    && (self.out.len() as u64 + 1) * MTU <= self.window.window()
                {
                    self.waiting -= MTU as f64;
                    self.packets += 1;
                    let full =
                        self.free.saturating_duration_since(self.now).as_secs_f64() > self.holds;
                    let lost = full || self.lose > 0 && self.packets.is_multiple_of(self.lose);
                    let queued = self.free.saturating_duration_since(self.now);
                    if queued.as_secs_f64() > self.marks {
                        self.window
                            .on_congestion_event(self.now, self.now, false, 0);
                    }
                    if full {
                        self.dropped += 1;
                    } else {
                        self.free = self.free.max(self.now)
                            + Duration::from_secs_f64(MTU as f64 / self.rate);
                    }
                    self.queue = self.free.duration_since(self.now).as_secs_f64();
                    let late = self.late * (self.packets % 7) as f64 / 6.0;
                    let back = self.free + Duration::from_secs_f64(self.delay + late);
                    let last = self.out.back().map_or(back, |(_, last, _)| *last);
                    self.out.push_back((self.now, back.max(last), lost));
                }
                if let Some(rival) = &mut self.rival {
                    let mut burst = 0;
                    while (rival.out.len() as f64 + 1.0) * MTU as f64 <= rival.bytes && burst < 64 {
                        burst += 1;
                        let queued = self.free.saturating_duration_since(self.now).as_secs_f64();
                        let full = queued > self.holds;
                        if !full {
                            self.free = self.free.max(self.now)
                                + Duration::from_secs_f64(MTU as f64 / self.rate);
                        }
                        let back = self.free.max(self.now) + Duration::from_secs_f64(self.delay);
                        rival.out.push_back((self.now, back, full));
                    }
                    rival.settle(self.now);
                }
                let mut any = false;
                while self
                    .out
                    .front()
                    .is_some_and(|(_, back, _)| *back <= self.now)
                {
                    let (sent, _, lost) = self.out.pop_front().unwrap();
                    if lost {
                        self.window.on_congestion_event(self.now, sent, false, MTU);
                        self.waiting += MTU as f64;
                    } else {
                        self.window.acknowledged(self.now, sent, MTU, limited);
                        delivered += MTU;
                        any = true;
                    }
                }
                if any {
                    self.window.on_end_acks(self.now, 0, limited, None);
                }
                if step > 500 {
                    most = most.max(self.waiting / self.offered);
                }
            }
            (most, delivered as f64 / seconds)
        }
    }

    #[test]
    fn a_stream_its_path_carries_never_waits_for_the_window() {
        for delay in [1.0, 40.0, 100.0, 250.0] {
            let mut sim = Sim::new(12.5e6, delay, 1e6, 0);
            sim.run(2.0);
            let (waited, delivered) = sim.run(5.0);
            assert!(waited < 0.040, "{delay} ms: {waited:.3} s stood unsent");
            assert!(delivered > 0.97e6, "{delay} ms: {delivered:.0} B/s");
        }
    }

    #[test]
    fn stray_loss_leaves_the_window_alone() {
        for (lose, delay) in [(100, 100.0), (33, 100.0), (12, 100.0), (33, 250.0)] {
            let mut sim = Sim::new(12.5e6, delay, 1e6, lose);
            sim.run(3.0);
            let before = sim.window.window();
            let (_, delivered) = sim.run(10.0);
            assert!(sim.window.window() >= before, "one in {lose} lost");
            assert!(delivered > 0.95e6, "one in {lose} lost: {delivered:.0} B/s");
        }
    }

    /// A little loss is told of from the first packet on, through the rounds that lose none, until
    /// the path has lost nothing for a while.
    #[test]
    fn a_little_loss_is_told_of_until_it_ends() {
        for (lose, delay) in [(200, 100.0), (200, 40.0), (500, 100.0)] {
            let mut sim = Sim::new(12.5e6, delay, 1e6, lose);
            sim.run(1.5);
            let told: Vec<f64> = (0..200)
                .map(|_| {
                    sim.run(0.05);
                    sim.window.path.loss()
                })
                .collect();
            let none = told.iter().filter(|loss| **loss <= 0.0).count();
            assert_eq!(none, 0, "one in {lose} at {delay} ms, of {}", told.len());
            let last = told[told.len() - 1] * lose as f64;
            assert!((0.5..2.0).contains(&last), "one in {lose}: {last:.2} of it");
            sim.lose = 0;
            sim.run(4.0);
            assert!(sim.window.path.loss() <= 0.0, "none is lost any more");
        }
    }

    #[test]
    fn a_path_under_the_stream_holds_a_short_queue_and_is_filled() {
        for (rate, delay) in [(0.25e6, 40.0), (0.25e6, 100.0), (1e6, 20.0)] {
            let mut sim = Sim::new(rate, delay, 4e6, 0);
            sim.run(8.0);
            let mut queues = Vec::new();
            let mut delivered = 0.0;
            for _ in 0..50 {
                delivered += sim.run(0.1).1 / 50.0;
                queues.push(sim.queue);
            }
            queues.sort_by(f64::total_cmp);
            assert!(
                delivered > 0.85 * rate,
                "{rate} at {delay} ms: {delivered:.0} B/s"
            );
            assert!(
                queues[45] < 0.12,
                "{rate} at {delay} ms: {:.3} s",
                queues[45]
            );
        }
    }

    /// A hop with little room shows no queue to speak of, and drops: the window has to stop where
    /// more of it brings nothing more across.
    #[test]
    fn a_path_under_the_stream_that_holds_little_is_not_overrun() {
        for (rate, delay, holds) in [
            (0.625e6, 40.0, 0.032),
            (0.625e6, 100.0, 0.032),
            (2.5e6, 40.0, 0.03),
            (2.5e6, 40.0, 0.008),
        ] {
            let mut sim = Sim::new(rate, delay, 4e6, 0);
            sim.holds = holds;
            sim.run(5.0);
            let (packets, dropped) = (sim.packets, sim.dropped);
            let (_, delivered) = sim.run(10.0);
            let share = (sim.dropped - dropped) as f64 / (sim.packets - packets) as f64;
            assert!(
                share < 0.04 && delivered > 0.85 * rate,
                "{rate} at {delay} ms: {:.1} % dropped, {delivered:.0} B/s",
                share * 100.0
            );
        }
    }

    #[test]
    fn a_narrowed_path_drains_and_a_widened_one_is_taken_up() {
        let mut sim = Sim::new(2.5e6, 40.0, 1e6, 0);
        sim.run(3.0);
        sim.rate = 0.125e6;
        sim.run(3.0);
        let mut queues: Vec<f64> = (0..100)
            .map(|_| {
                sim.run(0.01);
                sim.queue
            })
            .collect();
        queues.sort_by(f64::total_cmp);
        assert!(queues[50] < 0.05, "{:.3} s still queued", queues[50]);
        sim.rate = 2.5e6;
        sim.waiting = 0.0;
        sim.run(3.0);
        assert!(sim.run(2.0).1 > 0.97e6);
    }

    /// Beside a download the stream keeps a share of the path worth having, and never most of it.
    #[test]
    fn a_path_shared_with_a_download_is_shared() {
        for (rate, delay, bytes) in [
            (0.75e6, 40.0, 250e3),
            (0.75e6, 100.0, 250e3),
            (0.75e6, 40.0, 60e3),
            (0.75e6, 40.0, 30e3),
            (2.5e6, 40.0, 250e3),
        ] {
            let mut sim = Sim::new(rate, delay, 4e6, 0);
            sim.holds = bytes / rate;
            sim.run(5.0);
            sim.rival = Some(Cubic::new());
            sim.run(10.0);
            sim.rival.as_mut().unwrap().delivered = 0;
            let (_, ours) = sim.run(45.0);
            let theirs = sim.rival.as_ref().unwrap().delivered as f64 / 45.0;
            let share = ours / (ours + theirs);
            let hop = format!("{rate} at {delay} ms, {bytes} bytes deep");
            assert!((0.08..0.62).contains(&share), "{hop}: {share:.2} of it");
            // It is given back once the download ends.
            sim.rival = None;
            sim.run(3.0);
            assert!(sim.run(5.0).1 > 0.85 * rate, "{hop}: alone again");
        }
    }

    /// A stream that a download joins is through the start of it in a second: what its window
    /// yielded until the queue showed itself another's comes back at once.
    #[test]
    fn a_download_that_starts_does_not_stop_the_stream() {
        for (rate, bytes) in [(2.5e6, 250e3), (0.75e6, 250e3)] {
            let offered = 0.6 * rate;
            let mut sim = Sim::new(rate, 40.0, offered, 0);
            sim.holds = bytes / rate;
            sim.run(5.0);
            sim.rival = Some(Cubic::new());
            sim.run(1.0);
            let got = sim.run(2.0).1 / offered;
            assert!(got > 0.4, "{rate}: {got:.2} of the stream");
        }
    }

    /// A step up that brings nothing says the window is large enough, not that it is alone: the
    /// share is kept through it.
    #[test]
    fn a_step_that_brings_nothing_does_not_end_the_share() {
        for (rate, theirs) in [(2.5e6, 250e3), (0.75e6, 120e3)] {
            let mut sim = Sim::new(rate, 40.0, 4e6, 0);
            sim.rival = Some(Cubic {
                fixed: true,
                bytes: theirs,
                ..Cubic::new()
            });
            sim.run(15.0);
            let least = (0..60).map(|_| sim.run(1.0).1 / rate).fold(1.0, f64::min);
            assert!(least > 0.12, "{rate}: {least:.2} of it in its worst second");
        }
    }

    /// A stream that fills its path keeps no queue for long once its route grows longer, though its
    /// own round trip looks like another's queue until it is learnt.
    #[test]
    fn a_longer_route_that_is_filled_keeps_no_long_queue() {
        for (rate, before, after) in [(1e6, 10.0, 50.0), (1e6, 40.0, 100.0), (2.5e6, 40.0, 140.0)] {
            let mut sim = Sim::new(rate, before, 1.2 * rate, 0);
            sim.run(5.0);
            sim.delay = after / 1000.0;
            let mut full = 0.0;
            let mut most = 0f64;
            for _ in 0..400 {
                // What stands unsent is let go, as the relay does with frames.
                sim.waiting = sim.waiting.min(0.1 * sim.offered);
                sim.run(0.1);
                most = most.max(sim.queue);
                full += if sim.queue > 0.2 { 0.1 } else { 0.0 };
            }
            let route = format!("{rate}, {before} ms to {after}");
            assert!(
                full < 1.0 && most < 0.5,
                "{route}: {full:.1} s, at most {most:.2}"
            );
        }
    }

    /// A radio's delay comes and goes. It is no queue, and leaves the stream what it needs.
    #[test]
    fn a_path_whose_delay_swings_carries_the_stream() {
        for (swing, each) in [(60.0, 0.4), (40.0, 0.5), (100.0, 1.0)] {
            let mut sim = Sim::new(2.5e6, 100.0, 1.5e6, 0);
            sim.run(3.0);
            let mut got = 0.0;
            for i in 0..100 {
                sim.delay = (100.0 + swing * f64::from(i % 2)) / 1000.0;
                sim.waiting = sim.waiting.min(0.1 * sim.offered);
                got += sim.run(each).1 / 100.0;
            }
            let got = got / 1.5e6;
            assert!(got > 0.8, "{swing} ms, {each} s at a time: {got:.2} of it");
        }
    }

    /// Behind a queue of more than half a second there is still some of the path for the stream.
    #[test]
    fn a_deep_queue_of_anothers_leaves_the_stream_some() {
        let mut sim = Sim::new(0.75e6, 40.0, 1e6, 0);
        sim.run(5.0);
        sim.rival = Some(Cubic {
            fixed: true,
            bytes: 500e3,
            ..Cubic::new()
        });
        sim.run(5.0);
        let share = sim.run(40.0).1 / 0.75e6;
        assert!(share > 0.2, "{share:.2} of it");
    }

    /// A path kept full for minutes is still known by its own round trip, not by the queue on it.
    #[test]
    fn a_path_kept_full_keeps_its_own_round_trip() {
        for (rate, delay) in [(1e6, 40.0), (0.25e6, 100.0), (1e6, 200.0)] {
            let mut sim = Sim::new(rate, delay, 4e6, 0);
            sim.run(60.0);
            let mut queues = Vec::new();
            let mut delivered = 0.0;
            for _ in 0..600 {
                delivered += sim.run(0.1).1 / 600.0;
                queues.push(sim.queue);
            }
            queues.sort_by(f64::total_cmp);
            let hop = format!("{rate} at {delay} ms");
            assert!(queues[300] < 0.06, "{hop}: {:.3} s queued", queues[300]);
            assert!(delivered > 0.85 * rate, "{hop}: {delivered:.0} B/s");
        }
    }

    /// A still screen sends a packet now and then, whose answers come at the peer's leisure. The
    /// picture that moves again finds the window it had.
    #[test]
    fn a_picture_that_moves_after_a_rest_is_not_held_back() {
        let mut sim = Sim::new(12.5e6, 100.0, 1e6, 0);
        sim.run(5.0);
        let (now, floor) = (sim.now, sim.window.floor.now.unwrap());
        sim.offered = 1.0;
        sim.run(1.0);
        for i in 1..=10 {
            let at = now + Duration::from_secs(1 + 2 * i);
            let late = Duration::from_millis(if i % 2 == 0 { 35 } else { 5 });
            sim.window
                .acknowledged(at, at.checked_sub(floor + late).unwrap(), 60, true);
            sim.window.on_end_acks(at, 0, true, None);
        }
        let skipped = Duration::from_secs(22);
        (sim.now, sim.free) = (now + skipped, now + skipped);
        (sim.offered, sim.waiting) = (1e6, 0.0);
        let (_, delivered) = sim.run(1.0);
        assert!(delivered > 0.8e6, "{delivered:.0} B/s in the first second");
    }

    /// One packet lost of a round of twenty says no more than one of two hundred.
    #[test]
    fn stray_loss_leaves_a_small_streams_window_alone() {
        for lose in [33, 20] {
            let mut sim = Sim::new(12.5e6, 40.0, 60e3, lose);
            sim.run(3.0);
            let before = sim.window.window();
            sim.late = 0.012;
            sim.run(60.0);
            let after = sim.window.window();
            assert!(
                after * 2 > before,
                "one in {lose} lost: {before} to {after}"
            );
        }
    }

    /// A route that became longer is no queue of another's, nor one of its own.
    #[test]
    fn a_longer_route_does_not_starve_the_stream() {
        for longer in [80.0, 150.0] {
            let mut sim = Sim::new(2.5e6, 40.0, 0.5e6, 0);
            sim.run(15.0);
            sim.delay = longer / 1000.0;
            let mut bad = 0;
            for _ in 0..30 {
                bad += usize::from(sim.run(1.0).1 < 0.35e6);
            }
            assert!(bad <= 4, "{longer} ms: {bad} seconds of 30 held back");
        }
    }

    /// A hop that never drops shows no loss to stop at: the stream takes no more than brings more,
    /// and leaves no queue of its own once the download beside it has ended.
    #[test]
    fn a_share_without_loss_has_an_end() {
        for (offered, window) in [(4e6, 300e3), (0.9e6, 300e3), (4e6, 1e6)] {
            let mut sim = Sim::new(0.75e6, 40.0, offered, 0);
            sim.run(5.0);
            sim.rival = Some(Cubic {
                fixed: true,
                bytes: window,
                ..Cubic::new()
            });
            let mut most = 0f64;
            for _ in 0..600 {
                sim.run(0.1);
                most = most.max(sim.queue);
            }
            let theirs = window / 0.75e6;
            assert!(most < 1.5 + theirs, "{most:.2} s, {theirs:.2} of it theirs");
            sim.rival = None;
            // The display's steer takes the stream under what the path carries by then, and what
            // it leaves drains the rest.
            (sim.offered, sim.waiting) = (0.6e6, 0.0);
            sim.run(20.0);
            assert!(sim.queue < 0.1, "{:.2} s left behind", sim.queue);
        }
    }

    /// A hop so narrow that the smallest window keeps a queue is no shared one.
    #[test]
    fn a_queue_of_its_own_is_not_taken_for_anothers() {
        for narrow in [20e3, 50e3, 150e3] {
            let mut sim = Sim::new(2.5e6, 40.0, 1e6, 0);
            sim.holds = 250e3 / narrow;
            sim.run(5.0);
            sim.rate = narrow;
            sim.run(4.0);
            let mut queues: Vec<f64> = (0..200)
                .map(|_| {
                    sim.run(0.1);
                    sim.queue
                })
                .collect();
            queues.sort_by(f64::total_cmp);
            let own = LEAST_PACKETS as f64 * MTU as f64 / narrow;
            assert!(
                queues[180] < 0.1 + 2.5 * own,
                "{narrow}: {:.2} s",
                queues[180]
            );
        }
    }

    /// A hop that marks rather than drops is heard: its queue stays by where it marks.
    #[test]
    fn a_hop_that_marks_what_queues_is_not_filled_further() {
        let mut sim = Sim::new(1e6, 40.0, 4e6, 0);
        sim.marks = 0.010;
        sim.run(5.0);
        let mut queues = Vec::new();
        let mut delivered = 0.0;
        for _ in 0..100 {
            delivered += sim.run(0.1).1 / 100.0;
            queues.push(sim.queue);
        }
        queues.sort_by(f64::total_cmp);
        assert!(queues[50] < 0.020, "{:.3} s queued", queues[50]);
        assert!(delivered > 0.8e6, "{delivered:.0} B/s");
    }

    #[test]
    fn a_hop_that_drops_what_is_over_its_rate_brings_the_window_down() {
        let mut sim = Sim::new(12.5e6, 40.0, 8e6, 0);
        sim.run(3.0);
        let before = sim.window.window();
        sim.lose = 4;
        sim.run(3.0);
        assert!(sim.window.window() < before / 2);
    }
}
