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
//!   was [`LATE`]: a hop with little room drops before much of a queue can stand. Loss that stays
//!   over [`LOSS`] for seconds does not come of that. Stray loss comes with round trips as short as
//!   ever, and leaves the window growing;
//! - gives way to a rate ([`Even`]) when two rounds in a row lost more than [`LOSS`] of what they
//!   sent, WebRTC's line between a lossy path and a full one, on a path that showed no queue for
//!   [`LOOK_AGAIN`]: a hop that drops rather than queues shows no delay;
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
//! A stream that has less in flight than a cut would leave its share made none of the queue with
//! the rest: the share is kept through a little loss, and not looked at again. More than [`LOSS`]
//! has any share give way, from what was in flight. The display's steer is told how long the
//! other's queue stands ([`Path::others`]), or it would cut the rate for a queue that no cut of it
//! shortens.
//!
//! A delay may come and go with no queue, as a radio's does, in less time than tells whose it is.
//! So where a round of the last [`SWING_SPAN`] found the path with nothing queued, a delay of up to
//! [`SWING`] leaves the window what that round brought across, and not what the delayed one did: a
//! queue of the stream's own is as short after it. One that is gone though the window stayed was no
//! queue. While such delays follow one another within twice that time, the window allows for them,
//! and a packet on the longer way is late and not lost ([`Window::late`]). What was yielded to a
//! longer one, which stood on while the window came down and then was gone at once, comes back.
//!
//! A hop that polices drops what comes faster than its rate, and so most of a frame whose packets
//! come at once. A window does not hold them apart, so there the shards leave evenly
//! ([`Path::pace`]), at a little under what came across. The rate goes up again after a rest, which
//! doubles as long as that only finds the same hop. A burst of stray loss fills two rounds as well,
//! so the loss of the last seconds has to be over [`LOSS`] too, or over half of it where two thirds
//! of the window went for it. And it is a trial: loss that is not well down by two cuts, or
//! stays for long, does not come of the rate. The path is a lossy one then, and has its window
//! back. What it lost through the trial is its own from then on ([`Window::own`]), and only a loss
//! over that takes [`LOSS_CUT`] of the window for each two rounds in a row that show it. The next
//! trial waits, twice as long each time, or comes with a loss that stands well over it. A delayed
//! round where the path was seen clear a moment ago is no queue, and ends no such rate.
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
/// What two such rounds leave of the window where the rate is not what loses.
const LOSS_CUT: f64 = 0.7;
/// The share of what came across that a path which drops is sent, and the packets sent at a new
/// rate that tell whether the loss went with it.
const EVEN_SHARE: f64 = 0.9;
const TELLS: u64 = 60;
/// The longest a path found to lose at any rate is taken for one.
const STRAY_MOST: Duration = Duration::from_secs(80);
/// The longest delay that may be a swing of the path's own, and half the time for which a path that
/// had nothing queued is remembered to.
const SWING: Duration = Duration::from_millis(100);
const SWING_SPAN: Duration = Duration::from_millis(500);
/// How long the loss a path showed is told of ([`Path::loss`]).
const LOSS_MEMORY: Duration = Duration::from_secs(3);
/// The memory that notes a path which begins to lose much: once it holds most of a [`LOSS`] more than
/// the longer one, it is what is told.
const LOSS_SOON: Duration = Duration::from_millis(500);
/// The packets a round has to have for that memory to take it whole.
const SOON_PACKETS: u64 = 20;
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
    /// The bytes a second the shards leave evenly at, 0 where the window alone holds them, and
    /// whether any waits for that ([`Path::hold`]).
    pace: AtomicU64,
    held: AtomicBool,
    /// [`Path::carries`], 0 where it is not known.
    carries: AtomicU64,
    /// In microseconds, [`Path::others`].
    others: AtomicU64,
    /// Woken when acknowledgments made room.
    pub room: Notify,
    /// Woken as QUIC takes what waited into packets.
    pub sent: Notify,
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

    /// The bytes a second the shards have to leave evenly at, on a path that drops what comes
    /// faster.
    pub fn pace(&self) -> Option<u64> {
        Some(self.pace.load(Ordering::Relaxed)).filter(|pace| *pace > 0)
    }

    /// The pace once it was found to end the loss: what the path carries.
    pub fn carries(&self) -> Option<u64> {
        Some(self.carries.load(Ordering::Relaxed)).filter(|rate| *rate > 0)
    }

    /// Whether shards wait for [`Path::pace`]: QUIC has nothing to send then, though the stream
    /// has.
    pub fn hold(&self, held: bool) {
        self.held.store(held, Ordering::Relaxed);
    }

    /// How long a queue of another flow's stands on the path.
    pub fn others(&self) -> Duration {
        Duration::from_micros(self.others.load(Ordering::Relaxed))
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

/// The most of [`SWING_SPAN`] to twice that, forgotten in two halves.
#[derive(Clone, Copy, Debug)]
struct Best {
    since: Instant,
    now: f64,
    before: f64,
}

impl Best {
    fn take(&mut self, sample: Option<f64>, at: Instant) -> Option<f64> {
        if at.saturating_duration_since(self.since) >= SWING_SPAN {
            self.since = at;
            self.before = std::mem::take(&mut self.now);
        }
        self.now = self.now.max(sample.unwrap_or(0.0));
        Some(self.now.max(self.before)).filter(|best| *best > 0.0)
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

    /// Whether the window, `window` by then, stayed about where it was.
    fn left_alone(&self, window: u64) -> bool {
        10 * window >= 9 * self.before
    }
}

/// A path sent to evenly, at a rate and not by a window: a hop on it drops what comes faster.
#[derive(Clone, Copy, Debug)]
struct Even {
    /// The bytes a second, and what the window let through before.
    rate: f64,
    before: f64,
    began: Instant,
    /// When the rate last came down.
    since: Instant,
    /// The share lost over the seconds before.
    usual: f64,
    /// What was sent at that rate until it tells, and what of it was lost: the path's own loss,
    /// which no rate cures.
    sent: u64,
    lost: u64,
    /// Whether the loss stayed through the cut before, and whether there was one.
    stayed: bool,
    found: bool,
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
    /// The most a round brought a second of late with nothing queued.
    best: Best,
    /// How far the path's delay swings with no queue on it.
    swing: Duration,
    /// When a delay last went as it came, and how long it was.
    swung: Option<(Instant, Duration)>,
    even: Option<Even>,
    /// When a round last found a queue, and when loss last did not go with the rate.
    queued_at: Option<Instant>,
    stray_at: Option<Instant>,
    stray_for: Duration,
    /// The share lost over [`LOSS_SOON`].
    soon: f64,
    /// The share the path loses at any rate, as the trial found it and never more than it loses of
    /// late: only what is over it may come of the rate.
    own: f64,
    /// When loss first cut the window of late, and what it was before.
    whole: Option<(Instant, u64)>,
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
            best: Best {
                since: now,
                now: 0.0,
                before: 0.0,
            },
            swing: Duration::ZERO,
            swung: None,
            even: None,
            queued_at: None,
            stray_at: None,
            stray_for: LOOK_AGAIN,
            soon: 0.0,
            own: 0.0,
            whole: None,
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

    /// Tell the rest of the link what a round found, `over` how far its least round trip stood over
    /// the path's own.
    fn tell_round(&self, over: Duration) {
        let pace = self.even.map_or(0, |even| even.rate as u64);
        let others = self.share.as_ref().map_or(0, |_| over.as_micros());
        let others = u64::try_from(others).unwrap_or(u64::MAX);
        let tested = (self.even).is_some_and(|even| even.sent >= TELLS * self.mtu && !even.stayed);
        self.path.pace.store(pace, Ordering::Relaxed);
        (self.path.carries).store(if tested { pace } else { 0 }, Ordering::Relaxed);
        self.path.others.store(others, Ordering::Relaxed);
    }

    /// How long after it was sent a packet may be on its way still, behind a delay that swings, and
    /// is not lost; zero on any other path.
    fn late(&self) -> Duration {
        if self.swing.is_zero() {
            return Duration::ZERO;
        }
        self.floor.now.unwrap_or_default() + self.swing + ALLOWED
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
        let lossy = !few && self.lost as f64 > self.over_own(LOSS, sent) * sent as f64;
        if sent > 0 {
            // A round that waited for its packets says no more than any other.
            let weighs = took.min(2 * floor.max(ROUND_MIN));
            let share = self.lost as f64 / sent as f64;
            let blend = |loss: f64, part: f64, memory: Duration| {
                let kept = (-part * weighs.as_secs_f64() / memory.as_secs_f64()).exp();
                loss * kept + share * (1.0 - kept)
            };
            // Of a still screen's few packets one is a large share, and tells little so soon.
            let part = (sent as f64 / (SOON_PACKETS * self.mtu) as f64).min(1.0);
            self.soon = blend(self.soon, part, LOSS_SOON);
            let loss = blend(self.path.loss(), 1.0, LOSS_MEMORY);
            // What a full hop drops is no loss of the path's, and parity would only fill it more.
            let queued = self.least.is_some_and(|least| least > floor + QUEUE)
                || (self.full_at).is_some_and(|at| now.saturating_duration_since(at) < CALM);
            let begins = !queued && self.soon > loss + 0.75 * LOSS;
            let loss = if begins { self.soon } else { loss };
            if self.lost > 0 {
                self.lost_at = Some(now);
            }
            // A path that lost nothing for as long has nothing to insure against.
            let told = self
                .lost_at
                .is_some_and(|at| now.saturating_duration_since(at) < LOSS_MEMORY);
            let loss = if told { loss } else { 0.0 };
            self.path.loss.store(loss.to_bits(), Ordering::Relaxed);
            self.own = self.own.min(loss);
        }
        let least = self.least.unwrap_or(floor);
        let over = least.saturating_sub(floor);
        let little = few || self.lost as f64 <= self.over_own(LITTLE, sent) * sent as f64;
        let brought = self.acked as f64 / took.as_secs_f64().max(0.001);
        let swings =
            |(at, _): &(Instant, Duration)| now.saturating_duration_since(*at) <= 2 * SWING_SPAN;
        self.swung = self.swung.filter(swings);
        // Behind delays known to swing, a round whose acknowledgments were held back is enough to
        // see the path between them.
        let clear = if self.swing.is_zero() {
            over <= LATE
        } else {
            over <= QUEUE
        };
        if self.swung.is_none() {
            if !std::mem::take(&mut self.swing).is_zero() {
                // Nor was the path seen clear for as long.
                (self.best.now, self.best.before) = (0.0, 0.0);
            }
        } else if !self.swing.is_zero() {
            self.best.since = now;
        }
        let best = self
            .best
            .take(
                (over <= ALLOWED && self.ran_out || clear).then_some(brought),
                now,
            )
            .filter(|_| over <= SWING);
        if over <= QUEUE {
            if let Some(stood) = self.stands.take()
                && self.share.is_none()
            {
                if stood.held_up(now, self.bytes) && self.lost_at.is_none_or(|at| at < stood.since)
                {
                    self.set(stood.before);
                } else if over <= QUEUE
                    && (!self.swing.is_zero() || !self.filled || stood.left_alone(self.bytes))
                {
                    let swung = stood.longest.saturating_sub(floor).min(SWING);
                    // A lone one may be a key frame's queue.
                    if let Some((_, last)) = self.swung.replace((now, swung)) {
                        self.swing = swung.max(last);
                    }
                }
            }
            if let Some(share) = self.share.take() {
                self.full_at = Some(now);
                self.shared = Some((now, self.bytes, share));
            }
        } else {
            if !little && best.is_none() {
                self.queued_at = Some(now);
            }
            if self.share.is_none() && self.is_shared(now, least, over) {
                self.share = Some(self.share_again(now, least));
            }
        }
        if let Some(mut share) = self.share.take() {
            // A stream that has less in flight than a cut would leave made no queue with the rest.
            let in_flight = sent as f64 / took.as_secs_f64().max(0.001) * least.as_secs_f64();
            if lossy && self.lossy {
                self.set(self.bytes.min(in_flight as u64));
            }
            let uses = self.filled && !self.ran_out || in_flight > SHARE_CUT * self.bytes as f64;
            if !uses {
                share.since = now;
            }
            let gives_way = !little && uses || self.marked;
            self.share = self.shared(now, share, least, over, gives_way, uses);
        } else if self.marked
            || !(self.even.is_some() && best.is_some())
                && (over > QUEUE && (self.filled || sent > FEW * self.mtu)
                    || !little && over > LATE && self.path.loss() <= LOSS)
        {
            self.starting = false;
            self.full_at = Some(now);
            self.even = None;
            // A path that showed its own round trip of late has nothing to let go for it.
            let drained = best.is_some()
                || self
                    .drained_at
                    .is_some_and(|at| now.saturating_duration_since(at) < DRAIN_EVERY);
            let held = if drained {
                floor + ALLOWED.max(floor / 8)
            } else {
                self.drained_at = Some(now);
                floor.mul_f64(DRAIN)
            };
            let carries = best.map_or(brought, |best| best.max(brought));
            let mut most = carries * (held + self.swing).as_secs_f64();
            if !self.filled {
                most = most.max(self.bytes as f64 * UNFILLED_CUT);
            }
            if self.marked {
                most = most.min(self.bytes as f64 * MARK_CUT);
            }
            self.set(self.bytes.min(most as u64));
        } else if let Some(even) = self.even.take() {
            self.even = self.evenly(now, even, floor, little, brought);
        } else if lossy && self.lossy || self.risen(now) {
            self.starting = false;
            let lately = |at: Option<Instant>| {
                at.is_some_and(|at| now.saturating_duration_since(at) <= LOOK_AGAIN)
            };
            let whole = self.whole.filter(|(at, _)| lately(Some(*at)));
            let (_, whole) = *self.whole.insert(whole.unwrap_or((now, self.bytes)));
            // One that loses less at random leaves more of the window.
            let loss = self.path.loss() - self.own;
            let steady =
                self.risen(now) || loss > LOSS || loss > LOSS / 2.0 && 3 * self.bytes < whole;
            // As much more than the trial found is another loss, and tried anew.
            let known = self.strays(now) && !(self.own > 0.0 && loss > LOSS / 2.0);
            if !steady || known || lately(self.queued_at) {
                self.set((self.bytes as f64 * LOSS_CUT) as u64);
            } else {
                let let_through = whole as f64 / floor.as_secs_f64().max(0.001);
                let even = Even {
                    rate: let_through,
                    before: let_through,
                    began: now,
                    since: now,
                    usual: self.path.loss(),
                    sent: TELLS * self.mtu,
                    lost: 0,
                    stayed: false,
                    found: false,
                };
                self.even = self.evenly(now, even, floor, little, brought);
            }
        } else if self.filled && !lossy && !self.starting {
            let calm = self
                .full_at
                .is_some_and(|at| now.saturating_duration_since(at) < CALM);
            let growth = if calm { PROBE } else { GROWTH };
            let rounds = took.as_secs_f64() / floor.as_secs_f64().max(0.001);
            let step = self.bytes as f64 * growth * rounds.min(4.0);
            self.set(self.bytes + step as u64);
        }
        self.tell_round(over);
        self.lossy = lossy;
        self.round_from = now;
        self.least = None;
        self.acked = 0;
        self.lost = 0;
        self.filled = false;
        self.ran_out = false;
        self.marked = false;
    }

    /// The share of a round of `sent` bytes past which it lost `share` more than the path does at
    /// any rate. The fewer packets, the further a round strays from that share by chance.
    fn over_own(&self, share: f64, sent: u64) -> f64 {
        if self.own <= 0.0 {
            return share;
        }
        let packets = (sent as f64 / self.mtu as f64).max(1.0);
        let chance = 2.0 * (self.own * (1.0 - self.own) / packets).sqrt();
        self.own + share.max(chance)
    }

    /// Whether the seconds before lost more than the trial found the path to at any rate, by less
    /// than two rounds in a row show: the stream may have outgrown a hop since, or the trial erred.
    fn risen(&self, now: Instant) -> bool {
        self.own > 0.0 && self.path.loss() - self.own > LOSS / 2.0 && !self.strays(now)
    }

    /// Whether loss was lately found not to come of the rate.
    fn strays(&self, now: Instant) -> bool {
        (self.stray_at).is_some_and(|at| now.saturating_duration_since(at) <= self.stray_for)
    }

    /// Go back to the window: loss does not go with the rate, which is not tried again for a time
    /// that doubles.
    fn stray(&mut self, now: Instant, even: Even, floor: Duration) -> Option<Even> {
        if self.stray_at.replace(now).is_some() {
            self.stray_for = (2 * self.stray_for).min(STRAY_MOST);
        }
        (self.alone_at, self.rest) = (None, REST);
        // The loss of late may be of before the path began to lose, or lost as much.
        let trial = even.lost as f64 / even.sent.max(TELLS * self.mtu) as f64;
        self.own = self.path.loss().max(trial);
        self.path.loss.store(self.own.to_bits(), Ordering::Relaxed);
        self.set((even.before * floor.as_secs_f64()) as u64);
        None
    }

    /// Move the rate of a path sent to evenly at the end of a round that brought `brought` bytes a
    /// second: `None` once it is back at what the window let through, and where the loss does not
    /// go with the rate.
    fn evenly(
        &mut self,
        now: Instant,
        mut even: Even,
        floor: Duration,
        little: bool,
        brought: f64,
    ) -> Option<Even> {
        let sent = self.acked + self.lost;
        let took = now.saturating_duration_since(self.round_from);
        let enough = TELLS * self.mtu;
        let own = even.lost as f64 / even.sent.max(1) as f64;
        // On a path that loses besides, a round may lose more than the mean and mean nothing by it.
        let by_chance = 3.0 * (own * self.mtu as f64 * sent as f64).sqrt();
        let mut cuts = !little
            && self.lost as f64 > (LITTLE + own) * sent as f64 + by_chance.max(own * sent as f64);
        if even.sent < enough {
            // What was sent before the cut says nothing of it, and is told of as lost later.
            if now.saturating_duration_since(even.since) > 2 * floor + took {
                even.sent += sent;
                even.lost += self.lost;
            }
            // Half of what was lost before, or most of a LOSS less where that is more: a hop's drops may
            // be a part of it alone. That many are lost before all of them were sent.
            let stays = (even.usual / 2.0).max(even.usual - 0.75 * LOSS);
            cuts = even.lost as f64 > stays * even.sent.max(enough) as f64;
            if even.sent < enough && !cuts {
                return Some(even);
            }
            if cuts && even.stayed {
                return self.stray(now, even, floor);
            }
            even.stayed = cuts;
            if !cuts {
                // What went with the rate is over, and no parity is due for it.
                let rest = even.lost as f64 / even.sent as f64;
                self.soon = self.soon.min(rest);
                let loss = self.path.loss().min(rest);
                self.path.loss.store(loss.to_bits(), Ordering::Relaxed);
            }
        }
        let long = now.saturating_duration_since(even.began) > 2 * LOSS_MEMORY;
        let loss = self.path.loss();
        if long && loss - self.own > LOSS / 2.0 {
            if even.usual - loss <= LOSS / 2.0 {
                return self.stray(now, even, floor);
            }
            // The rate ended a part of the loss, and the rest is the path's at any.
            (self.own, even.usual, even.began) = (loss, loss, now);
        }
        if cuts {
            // A round the stream did not fill tells of the stream.
            let least = if self.filled { 0.0 } else { UNFILLED_CUT };
            let floor_rate = (LEAST_PACKETS * self.mtu) as f64 / (floor + ALLOWED).as_secs_f64();
            even.rate = even
                .rate
                .min((EVEN_SHARE * brought).max(least * even.rate))
                .max(floor_rate);
            even.since = now;
            (even.sent, even.lost) = (0, 0);
            if !even.found {
                even.found = true;
            } else if self.alone_at.replace(now).is_some() {
                self.rest = (2 * self.rest).min(REST_MOST);
            }
        } else if self.filled && !self.rests(now) {
            // What came across under the losses it was found by may be far less than it carries.
            let growth = if self.alone_at.is_none() {
                GROWTH
            } else {
                PROBE
            };
            let rounds = took.as_secs_f64() / floor.as_secs_f64().max(0.001);
            even.rate *= 1.0 + growth * rounds;
            if even.rate >= even.before {
                (self.alone_at, self.rest) = (None, REST);
                // What came across, and not what a stream that needs less never tried.
                let used = brought.max(self.best.now).max(self.best.before);
                self.set((even.rate.min(1.25 * used) * floor.as_secs_f64()) as u64);
                return None;
            }
        }
        // The rate holds the stream, and the window only what an outage leaves in flight.
        self.set((2.0 * even.rate * (floor + ALLOWED).as_secs_f64()) as u64);
        Some(even)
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
        // The window allows for as much as the delay swings: a queue of that may be its own.
        if over <= self.swing + ALLOWED {
            stands.since = now;
        }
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
        uses: bool,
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
        if !uses || over > SHARED_QUEUE {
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
        let app_limited = app_limited && !self.path.held.load(Ordering::Relaxed);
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
    fn on_sent(&mut self, _now: Instant, _bytes: u64, _last: u64) {
        self.path.sent.notify_waiters();
    }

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
            // Another's queue is no part of the path's own round trip however long it stands, but
            // for one that ends the growth of a share.
            if self.share.is_some() && self.path.others() <= SHARED_QUEUE {
                self.floor.since = now;
            }
            let floor = self.floor.take(least, now);
            if now.saturating_duration_since(self.round_from) >= floor.max(ROUND_MIN) {
                self.judge(now, floor);
            }
        }
        self.path.room.notify_waiters();
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        if lost_bytes > 0
            && !is_persistent_congestion
            && now.saturating_duration_since(sent) < self.late()
        {
            return;
        }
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
            self.even = None;
            self.path.pace.store(0, Ordering::Relaxed);
            self.path.carries.store(0, Ordering::Relaxed);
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

    /// The next of a row of numbers that look like dice.
    fn roll(dice: u64) -> u64 {
        dice.wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407)
    }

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
        /// The share lost at random and how many in a row, whether it loses now, and the dice.
        strays: Option<(f64, f64, bool, u64)>,
        free: Instant,
        out: VecDeque<(Instant, Instant, bool)>,
        /// How many round trips after an answer would have come a loss is told, and those not told
        /// yet: when they were sent, and when they are.
        told: f64,
        missed: VecDeque<(Instant, Instant)>,
        waiting: f64,
        packets: u64,
        queue: f64,
        /// The queue in seconds past which the hop drops what comes, and how much it dropped.
        holds: f64,
        dropped: u64,
        /// The queue in seconds past which the hop marks what comes.
        marks: f64,
        rival: Option<Cubic>,
        /// Whether QUIC's pacing lets ten packets at most go at once, and what it has to go.
        paced: Option<f64>,
        /// The bytes a second a policer lets through, the most of them at once, and what it has.
        police: Option<(f64, f64, f64)>,
        /// What may go now of a stream sent evenly.
        even: f64,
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
                strays: None,
                free: now,
                out: VecDeque::new(),
                told: 0.0,
                missed: VecDeque::new(),
                waiting: 0.0,
                packets: 0,
                queue: 0.0,
                holds: f64::INFINITY,
                dropped: 0,
                marks: f64::INFINITY,
                rival: None,
                paced: None,
                police: None,
                even: 0.0,
            }
        }

        /// Let a millisecond pass for what paces and polices.
        fn fill(&mut self) {
            if let Some(has) = &mut self.paced {
                let trip = self.delay + self.queue;
                let window = self.window.window() as f64;
                let most = (window * 0.002 / trip).max(10.0 * MTU as f64);
                *has = (*has + 1.25 * window * 0.001 / trip).min(most);
            }
            if let Some((rate, most, has)) = &mut self.police {
                *has = (*has + *rate * 0.001).min(*most);
            }
            self.even = match self.window.path.pace() {
                Some(pace) => (self.even + pace as f64 * 0.001).min(2.0 * MTU as f64),
                None => f64::INFINITY,
            };
        }

        /// Run for `seconds`, a millisecond a step; the most that stood unsent, in seconds of
        /// the offer, and the bytes delivered a second.
        /// Whether a packet is lost at random.
        fn strays(&mut self) -> bool {
            let Some((share, row, loses, dice)) = &mut self.strays else {
                return false;
            };
            *dice = roll(*dice);
            let odds = (*dice >> 33) as f64 / f64::from(1u32 << 31);
            let turns = if *loses {
                1.0 / *row
            } else {
                *share / (*row * (1.0 - *share))
            };
            if odds < turns {
                *loses = !*loses;
            }
            *loses
        }

        fn run(&mut self, seconds: f64) -> (f64, f64) {
            let (mut most, mut delivered) = (0f64, 0u64);
            for step in 0..(seconds * 1000.0) as u64 {
                self.now += Duration::from_millis(1);
                self.fill();
                if step % 16 == 0 {
                    self.waiting += self.offered / 62.5;
                }
                let limited = self.waiting < MTU as f64;
                while self.waiting >= MTU as f64
                    && self.paced.is_none_or(|has| has >= MTU as f64)
                    && self.even >= MTU as f64
                    && (self.out.len() + self.missed.len() + 1) as u64 * MTU <= self.window.window()
                {
                    self.waiting -= MTU as f64;
                    self.packets += 1;
                    self.even -= MTU as f64;
                    if let Some(has) = &mut self.paced {
                        *has -= MTU as f64;
                    }
                    let over = self.police.as_mut().is_some_and(|(.., has)| {
                        let over = *has < MTU as f64;
                        *has -= if over { 0.0 } else { MTU as f64 };
                        over
                    });
                    let full = over
                        || self.free.saturating_duration_since(self.now).as_secs_f64() > self.holds;
                    let lost = full
                        || self.strays()
                        || self.lose > 0 && self.packets.is_multiple_of(self.lose);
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
                        let later = Duration::from_secs_f64(self.told * self.delay);
                        self.missed.push_back((sent, self.now + later));
                    } else {
                        self.window.acknowledged(self.now, sent, MTU, limited);
                        delivered += MTU;
                        any = true;
                    }
                }
                while self.missed.front().is_some_and(|(_, at)| *at <= self.now) {
                    let (sent, _) = self.missed.pop_front().unwrap();
                    self.window.on_congestion_event(self.now, sent, false, MTU);
                    self.waiting += MTU as f64;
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

    /// One that comes and goes within a tenth of a second is gone before it tells whose it is, and
    /// leaves the stream what it needs too, from the start on.
    #[test]
    fn a_path_whose_delay_jumps_carries_the_stream() {
        for (delay, up, down) in [
            (50.0, 80, 80),
            (50.0, 120, 80),
            (20.0, 80, 80),
            (100.0, 80, 80),
        ] {
            let mut sim = Sim::new(12.5e6, delay, 1e6, 0);
            sim.paced = Some(0.0);
            let (mut got, mut waited) = (0.0, 0f64);
            let each = f64::from(up + down) / 1000.0;
            for i in 0..100 {
                for (longer, ms) in [(60.0, up), (0.0, down)] {
                    sim.delay = (delay + longer) / 1000.0;
                    sim.waiting = sim.waiting.min(0.2 * sim.offered);
                    let share = sim.run(f64::from(ms) / 1000.0).1 * f64::from(ms) / 1000.0;
                    if i >= 20 {
                        got += share;
                        waited = waited.max(sim.waiting / sim.offered);
                    }
                }
            }
            let got = got / (80.0 * each * 1e6);
            let jumps = format!("{delay} ms, {up} of {} ms longer", up + down);
            assert!(got > 0.95, "{jumps}: {got:.2} of it");
            assert!(waited < 0.1, "{jumps}: {waited:.2} s stood unsent");
        }
    }

    /// Packets a longer way delivers after those sent later were not lost.
    #[test]
    fn a_packet_on_the_longer_way_is_late_and_not_lost() {
        let mut sim = Sim::new(12.5e6, 50.0, 1e6, 0);
        for i in 0..40 {
            sim.delay = if i % 2 == 0 { 0.11 } else { 0.05 };
            sim.run(0.08);
        }
        assert!(sim.window.late() > Duration::from_millis(110));
        for (ago, lost) in [(70, false), (200, true)] {
            let sent = sim.now.checked_sub(Duration::from_millis(ago)).unwrap();
            sim.window.on_congestion_event(sim.now, sent, false, MTU);
            assert_eq!(sim.window.lost > 0, lost, "{ago} ms after it was sent");
        }
        // The path keeps to one way again, and is filled: what is over it is a queue.
        (sim.delay, sim.rate, sim.offered) = (0.05, 0.5e6, 2e6);
        sim.run(5.0);
        assert_eq!(sim.window.late(), Duration::ZERO);
    }

    /// Behind a queue of more than half a second there is still some of the path for the stream.
    #[test]
    fn a_deep_queue_of_anothers_leaves_the_stream_some() {
        // What one size leaves is a matter of phase, from a twentieth to a third.
        let sizes = (400_000..=600_000).step_by(5000);
        let mut carried = 0.0;
        for bytes in sizes.clone() {
            let mut sim = Sim::new(0.75e6, 40.0, 1e6, 0);
            sim.run(5.0);
            sim.rival = Some(Cubic {
                fixed: true,
                bytes: f64::from(bytes),
                ..Cubic::new()
            });
            sim.run(5.0);
            carried += sim.run(40.0).1 / 0.75e6;
        }
        let share = carried / sizes.count() as f64;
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
        let path = &sim.window.path;
        let may = path.pace().map_or(path.window(), |pace| pace / 25);
        assert!(may < before / 2);
    }

    /// A hop that polices is sent to evenly at what it lets through, however little of it at once,
    /// so that next to nothing is lost.
    #[test]
    fn a_hop_that_polices_is_sent_what_it_lets_through() {
        for (rate, delay, burst) in [
            (0.75e6, 50.0, 3e3),
            (0.75e6, 50.0, 16e3),
            (0.75e6, 50.0, 64e3),
            (0.375e6, 50.0, 3e3),
            (0.75e6, 20.0, 16e3),
            (0.75e6, 100.0, 16e3),
        ] {
            let mut sim = Sim::new(12.5e6, delay, 1.2e6, 0);
            (sim.paced, sim.police) = (Some(0.0), Some((rate, burst, burst)));
            sim.run(5.0);
            let (packets, dropped) = (sim.packets, sim.dropped);
            let mut got = 0.0;
            for _ in 0..200 {
                got += sim.run(0.1).1 / 200.0;
                sim.waiting = sim.waiting.min(0.1 * sim.offered);
            }
            let lost = (sim.dropped - dropped) as f64 / (sim.packets - packets) as f64;
            let hop = format!("{rate} at {delay} ms, {burst} at once");
            assert!(got > 0.8 * rate, "{hop}: {:.2} of it", got / rate);
            assert!(lost < 0.03, "{hop}: {:.1} % lost", 100.0 * lost);
            assert!(sim.window.path.carries().is_some(), "{hop}: told");
            // It is left as the hop lets everything through again.
            sim.police = None;
            sim.run(30.0);
            assert!(
                sim.run(3.0).1 > 0.95 * sim.offered,
                "{hop}: let through again"
            );
            assert_eq!(sim.window.path.carries(), None, "{hop}: no ceiling left");
        }
    }

    /// A delay that swings a little unevenly, under a stream whose own frames queue as well, keeps
    /// it fed, and leaves no queue where the path narrows after.
    #[test]
    fn a_path_whose_delay_swings_unevenly_feeds_the_stream() {
        for (rate, offered, up, down, late) in [
            (2.5e6, 0.6e6, 80, 80, 0.03),
            (2e6, 1.4e6, 80, 80, 0.03),
            (1.75e6, 1e6, 80, 80, 0.03),
            (1.5e6, 1e6, 70, 90, 0.02),
        ] {
            let mut sim = Sim::new(rate, 50.0, 20.0, 0);
            (sim.holds, sim.late) = (0.2, late);
            sim.run(3.0);
            (sim.offered, sim.waiting) = (offered, 0.0);
            let (mut starved, turns) = (0, 30_000 / (up + down));
            for turn in 0..turns {
                let mut across = 0.0;
                for (over, time) in [(0.06, up), (0.0, down)] {
                    sim.delay = 0.05 + over;
                    let time = f64::from(time) / 1000.0;
                    across += sim.run(time).1 * time;
                }
                sim.waiting = sim.waiting.min(0.1 * offered);
                let due = offered * f64::from(up + down) / 1000.0;
                starved += u32::from(turn > turns / 6 && across < due / 2.0);
            }
            assert!(
                starved < 3,
                "{rate} {up}/{down}: {starved} of {turns} turns"
            );
            sim.rate = 0.25e6;
            sim.run(4.0);
            assert!(
                sim.queue < 0.1,
                "{rate} {up}/{down}: {:.2} s stay",
                sim.queue
            );
        }
    }

    /// A round delayed by a machine that is busy says of no queue on a hop that polices, and QUIC
    /// tells of a loss a quarter of a round trip late, which the trial has to allow for.
    #[test]
    fn a_hop_that_polices_is_found_behind_stalls() {
        for (rate, burst) in [(0.75e6, 3e3), (0.375e6, 3e3), (0.75e6, 16e3)] {
            let shares = [1u64, 2, 3, 4, 5, 6, 7, 8].map(|seed| {
                let mut sim = Sim::new(12.5e6, 50.0, 1e6, 0);
                (sim.paced, sim.police) = (Some(0.0), Some((rate, burst, burst)));
                sim.told = 0.35;
                let (mut dice, mut got) = (seed * 7919, 0.0);
                for turn in 0..240 {
                    dice = roll(dice);
                    let stalls = (dice >> 40).is_multiple_of(20);
                    sim.delay = if stalls { 0.095 } else { 0.05 };
                    let across = sim.run(0.112).1;
                    sim.waiting = sim.waiting.min(0.3 * sim.offered);
                    got += if turn < 60 {
                        0.0
                    } else {
                        across / rate / 180.0
                    };
                }
                got
            });
            let hop = format!("{rate}, {burst} at once: {shares:.2?} of it");
            assert!(shares.iter().sum::<f64>() / 8.0 > 0.8, "{hop}");
            assert!(shares.iter().all(|share| *share > 0.6), "{hop}");
        }
    }

    /// A hop with next to no queue drops as a policer does. The window that follows the trial is
    /// of what came across, and not of a rate that was never reached.
    #[test]
    fn the_window_after_a_trial_does_not_overrun_the_hop() {
        let mut sim = Sim::new(2.5e6, 40.0, 4e6, 0);
        (sim.holds, sim.told) = (0.008, 0.35);
        sim.run(5.0);
        let (packets, dropped) = (sim.packets, sim.dropped);
        let delivered = sim.run(10.0).1;
        let share = (sim.dropped - dropped) as f64 / (sim.packets - packets) as f64;
        assert!(share < 0.08, "{:.1} % dropped", 100.0 * share);
        assert!(delivered > 0.85 * 2.5e6, "{delivered:.0} B/s");
    }

    /// Loss that does not care for the rate is let go of once the trial has shown it.
    #[test]
    fn random_loss_is_let_go_of_after_the_trial() {
        for (share, offered, least) in [(0.08, 0.6e6, 0.98), (0.10, 0.6e6, 0.9)] {
            let (mut carried, mut held) = (0.0, 0);
            for seed in 1..=20 {
                let mut sim = Sim::new(12.5e6, 50.0, offered, 0);
                sim.strays = Some((share, 1.0, false, seed * 7919));
                sim.run(5.0);
                for _ in 0..240 {
                    carried += sim.run(0.112).1 / offered / 4800.0;
                    sim.waiting = sim.waiting.min(0.3 * offered);
                    held += u32::from(sim.window.path.pace().is_some());
                }
            }
            assert!(carried > least, "{share} lost: {carried:.2} of it");
            assert!(held < 400, "{share} lost: held {held} turns of 4800");
        }
    }

    /// The seconds of `seconds` in which less than four fifths of what a stream offers comes across.
    fn starved(sim: &mut Sim, seconds: u32) -> u32 {
        (0..seconds)
            .map(|_| {
                let across = sim.run(1.0).1;
                sim.waiting = sim.waiting.min(0.2 * sim.offered);
                u32::from(across < 0.8 * sim.offered)
            })
            .sum()
    }

    /// A path that loses a quarter of all it is sent, whatever that is, carries the stream all the
    /// same: once the trial has shown it, only more loss than that counts.
    #[test]
    fn heavy_random_loss_leaves_the_stream_its_rate() {
        for delay in [20.0, 50.0, 100.0] {
            for share in [0.10, 0.15, 0.20, 0.25] {
                let short: u32 = (1..=8)
                    .map(|seed| {
                        let mut sim = Sim::new(12.5e6, delay, 1.5e6, 0);
                        (sim.paced, sim.told) = (Some(0.0), 0.35);
                        sim.strays = Some((share, 1.0, false, seed * 7919));
                        sim.run(8.0);
                        starved(&mut sim, 24)
                    })
                    .sum();
                assert!(short <= 4, "{share} at {delay} ms: {short} s of 192 short");
            }
        }
    }

    /// A hop that polices drops a part of a stream until the trial has found its rate. No parity is
    /// told to be due for that from then on: it would take of the picture what the hop lets through.
    #[test]
    fn what_a_policer_dropped_is_not_told_once_its_rate_is_kept() {
        for (rate, burst) in [(0.75e6, 3e3), (0.75e6, 16e3), (0.375e6, 16e3)] {
            let mut told = 0.0;
            for seed in 1..=8u64 {
                let mut sim = Sim::new(12.5e6, 50.0, 1.2e6, 0);
                (sim.paced, sim.told) = (Some(0.0), 0.35);
                sim.run(3.0 + 0.01 * seed as f64);
                sim.police = Some((rate, burst, burst));
                sim.run(1.5);
                for _ in 0..20 {
                    sim.run(0.1);
                    sim.waiting = sim.waiting.min(0.1 * sim.offered);
                    told += sim.window.path.loss() / 160.0;
                }
            }
            assert!(told < 0.03, "{rate}, {burst} at once: {told:.3} told of");
        }
    }

    /// A still screen sends a packet now and then, and one lost among them is no path that began to
    /// lose much: the picture that moves next would carry parity for it.
    #[test]
    fn one_packet_lost_of_a_still_screens_is_no_heavy_loss() {
        for offered in [12e3, 30e3] {
            for seed in 1..=8 {
                let mut sim = Sim::new(12.5e6, 50.0, offered, 0);
                (sim.paced, sim.told) = (Some(0.0), 0.35);
                sim.strays = Some((0.02, 1.0, false, seed * 7919));
                for _ in 0..200 {
                    sim.run(0.1);
                    let told = sim.window.path.loss();
                    assert!(told < 0.08, "{offered} B/s: {told:.3} told of");
                }
            }
        }
    }

    /// Loss that sets in, grows, or lets up is found out within a second or two each time, and
    /// the picture does not pay for what the path lost before.
    #[test]
    fn heavy_loss_that_moves_costs_the_stream_little() {
        for shares in [
            [0.0001, 0.15, 0.0001],
            [0.10, 0.25, 0.10],
            [0.25, 0.12, 0.25],
        ] {
            let mut short = [0; 3];
            for seed in 1..=8 {
                let mut sim = Sim::new(12.5e6, 50.0, 1.5e6, 0);
                (sim.paced, sim.told) = (Some(0.0), 0.35);
                sim.strays = Some((shares[0], 1.0, false, seed * 7919));
                sim.run(8.0);
                for (short, share) in short.iter_mut().zip(shares) {
                    if let Some(strays) = &mut sim.strays {
                        strays.0 = share;
                    }
                    *short += starved(&mut sim, 8);
                }
            }
            assert!(
                short.iter().all(|short| *short <= 12),
                "{shares:?}: {short:?} s of 64 short"
            );
        }
    }

    /// A hop that polices a path which also loses a little at random is not taken for one that only
    /// loses: what it drops besides stays small, however the trial went at first.
    #[test]
    fn a_hop_that_polices_a_lossy_path_is_not_overrun() {
        for (rate, burst) in [
            (0.375e6, 3e3),
            (0.375e6, 16e3),
            (0.75e6, 6e3),
            (0.75e6, 16e3),
        ] {
            let (mut dropped, mut sent) = (0, 0);
            for seed in 1..=16 {
                let mut sim = Sim::new(12.5e6, 50.0, 1.5e6, 0);
                (sim.paced, sim.told) = (Some(0.0), 0.35);
                sim.police = Some((rate, burst, burst));
                sim.strays = Some((0.03, 1.0, false, seed * 7919));
                sim.run(8.0);
                let before = (sim.dropped, sim.packets);
                starved(&mut sim, 40);
                dropped += sim.dropped - before.0;
                sent += sim.packets - before.1;
            }
            let share = dropped as f64 / sent as f64;
            assert!(
                share < 0.06,
                "{rate}, {burst} at once: {:.1} % dropped",
                100.0 * share
            );
        }
    }

    /// A burst of stray loss fills two rounds as a policer does, and says nothing of the rate.
    #[test]
    fn loss_that_comes_in_bursts_leaves_the_stream_its_rate() {
        for (rate, share, row) in [
            (12.5e6, 0.02, 5.0),
            (12.5e6, 0.02, 10.0),
            (2.5e6, 0.05, 5.0),
            (2.5e6, 0.08, 1.0),
        ] {
            let mut carried = 0.0;
            for seed in 1..=8 {
                let mut sim = Sim::new(rate, 50.0, 1.2e6, 0);
                sim.holds = 0.2;
                sim.strays = Some((share, row, false, seed * 7919));
                sim.run(3.0);
                for _ in 0..200 {
                    carried += sim.run(0.112).1 / 1.2e6 / 1600.0;
                    sim.waiting = sim.waiting.min(0.4 * sim.offered);
                }
            }
            assert!(
                carried > 0.95,
                "{share} in rows of {row}: {carried:.2} of it"
            );
        }
    }

    /// Loss that is the same at a lower rate does not come of the rate, which is tried now and then
    /// and otherwise left alone.
    #[test]
    fn loss_that_stays_through_the_cuts_does_not_pace_the_stream() {
        for lose in [6, 8] {
            let mut sim = Sim::new(12.5e6, 50.0, 1e6, lose);
            sim.paced = Some(0.0);
            sim.run(5.0);
            let paced = (0..200).filter(|_| {
                sim.run(0.1);
                sim.window.path.pace().is_some()
            });
            let paced = paced.count();
            assert!(paced < 20, "one in {lose} lost: {paced} tenths of 20 s");
        }
    }

    /// A stream that needs less than its share of a hop keeps it through the losses there, and the
    /// display's steer is told whose the queue is.
    #[test]
    fn a_stream_that_needs_less_than_its_share_keeps_it() {
        let mut sim = Sim::new(2.5e6, 50.0, 1e6, 0);
        sim.run(5.0);
        assert_eq!(sim.window.path.others(), Duration::ZERO);
        sim.rival = Some(Cubic {
            fixed: true,
            bytes: 400e3,
            ..Cubic::new()
        });
        sim.run(5.0);
        let (mut least, mut known) = (f64::INFINITY, 0);
        for _ in 0..30 {
            // The other's bursts overflow the hop.
            sim.lose = 15;
            let got = 0.2 * sim.run(0.2).1;
            sim.lose = 0;
            least = least.min((got + 0.8 * sim.run(0.8).1) / sim.offered);
            known += usize::from(sim.window.path.others() > Duration::from_millis(100));
        }
        assert!(least > 0.9, "{least:.2} of it in its worst second");
        assert!(
            known > 20,
            "the queue known for another's in {known} seconds of 30"
        );
    }
}
