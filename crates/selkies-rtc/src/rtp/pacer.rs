/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Priority packet pacer for the DTLS transport choke point.
//!
//! One `Pacer` per transport. Classes, highest first: RTCP and audio (which bypass
//! the token bucket entirely: they are protocol rate-limited, tiny, and latency-critical),
//! data channel, video (with its RTX and FEC). Scheduling is an event-driven token bucket:
//! a packet goes straight out when nothing is queued and credit covers it (`Verdict::SendNow`);
//! otherwise it queues, and the driver calls `drain` when the returned delay elapses, which
//! is the exact instant credit covers the highest-priority head, and again after every
//! `send` that queued, so neither sleep overshoot nor coalescing adds latency to another
//! class. The pacer does no I/O and keeps no clock: every call takes `now` and what left
//! the bucket is returned to the driver, which writes it to the socket.
//!
//! Invariants:
//!
//! - The burst budget always covers one max-size packet, otherwise a packet could never
//!   become affordable and its class would wedge forever.
//! - The burst budget follows the link, never the pace alone: `DEBT_WINDOW_S` of the pace
//!   until transport-cc feedback typically shows the wire delivering frames' leading bursts
//!   at twice the active target or more without loss, then what that link delivers in
//!   `BURST_LINK_S` until it typically falls below 1.5 times the active target, loses a
//!   packet, delivers less than the target, or goes unmeasured (`set_link_bps`).
//! - Data goes ahead of queued video for `DATA_AHEAD_BYTES`, which covers input and its echoes;
//!   past it, while video waits, `VIDEO_PER_DATA` bytes of video leave for each of data's. Either
//!   class takes whatever the other leaves, so at `PACE_FACTOR` a transfer or a still screen's
//!   tiles run on what the encoder does not use.
//! - Video is the only droppable class; every other class is bounded by backpressure on
//!   the sender instead (`data_blocked`).
//! - The video queue budget is `max(CAP_MIN_MS of wire time at the configured pace,
//!   IDR_FLOOR_FACTOR x the largest of the last IDR_WINDOW keyframes, the frame floor)`. A
//!   budget below one IDR truncates
//!   every keyframe under sustained congestion and breaks the reference chain permanently,
//!   hence the sliding-window floor; the frame floor (`set_frame_floor`) lets a still
//!   screen's cleanup frame in whole.
//! - While the path holds a backlog, or a shallower queue whose wire feedback showed cut in
//!   several places within `PATH_HOLD_LOSS_S`, the pace is a steered target itself rather than `PACE_FACTOR` of it, and the
//!   budget's first term is `CAP_MIN_MS` of that pace (`set_path_queue`): what the encoder
//!   sent past the target is dropped as stale here instead of queued on the path, which the
//!   steer is draining. A hold lasts at most `PATH_HOLD_MAX_S` until the queue next clears,
//!   and gives back the pace it found unless a brake took it meanwhile.
//! - A page beside its display's owner (`set_follows_path`) is sent what the encoder makes of the
//!   owner's rate, whatever its own path carries, and its sender leaves frames out on what waits
//!   here. Paced at a multiple of the target, that wait stands on the path instead, where feedback
//!   reads it a round trip late and the path's buffer drops what a stall adds to it. So once
//!   feedback finds a queue standing on the path while the path delivers under `FOLLOW_NARROW` of
//!   what left here numbered for that feedback (data-channel packets are not), the pace is what
//!   it delivers, less what bypasses the bucket. What the path delivers is the most any feedback
//!   of the last `FOLLOW_RATE_WINDOW_S` read: a stall inside one, or one of a few packets, reads
//!   slower. While a queue stands the pace drains it within `FOLLOW_DRAIN_S`, from what the path
//!   delivers then, to `FOLLOW_DRAIN_FLOOR` of its rate at the least and for `PATH_HOLD_MAX_S` at
//!   most until it clears; the sender counts what waits here at the path's rate meanwhile
//!   (`backlog_s`), as what the drain keeps here it takes off the path. A reading that does not
//!   show the path narrower only raises its rate, to what left here at most: a burst after a
//!   stall reads faster than the path. With no queue standing, the pace rises as a brake
//!   recovers, but only while it held video back, and one back at its ceiling forgets the path's
//!   rate: a path with room is paced as any other.
//! - Overflow drops the whole GOP and requests a throttled keyframe rather than thinning arbitrary
//!   packet tails. Where overflows followed one another for `KEY_CUT_S`, a keyframe still leaving
//!   is sent whole: what is queued behind it goes, and the next is asked for once it has left. Cut
//!   short by the frames after it, each keyframe would answer the reset the last one ended in, and
//!   none arrive where a keyframe takes longer to leave than the budget takes to fill. A timeout
//!   resurrects video if no keyframe arrives, so a stuck encoder cannot kill the class permanently.
//!   Where the video sender can resync its peer without one (the encoder names each frame's
//!   reference and the peer reads the dependency descriptor), the drop is handed to it instead:
//!   `send` returns `Verdict::Overflow` with the oldest tag dropped, the sender answers through
//!   `resolve_overflow`, and video flows on, the shared stream carrying no keyframe for one peer.
//! - Rate control is AIMD on wire evidence: an internal overflow only proves injection
//!   outran the drain, and with UDP sends the drain is the pace setting, not the wire, so
//!   once one brake drops the pace below the encoder rate every further overflow is
//!   self-inflicted. An overflow resets the GOP but sizes a brake only from a fresh goodput
//!   estimate measured on a feedback window the wire cut in several places, at most one
//!   brake per `BRAKE_HOLD_S`; recovery is +25%/s toward `PACE_FACTOR` x the steered target
//!   (the target itself under a hold), or the configured target without one, and only a brake
//!   resets its clock. A raised setting (`raise_steered_bps`) and a path that trains of padding
//!   read as widened (`path_widened`) take the brake back whole. A path that reads clear for
//!   `BRAKE_CLEAR_S` returns a pace under `BRAKE_DEEP` of the target to it at once.

use std::collections::VecDeque;

use bytes::Bytes;

use super::twcc::TWCC_QUEUE_MS;

/// The priority classes, lower winning. RTCP and audio share one and never queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    /// RTCP and audio: bypass the bucket.
    Rtcp = 0,
    /// Data-channel traffic (input, status, clipboard).
    Data = 1,
    /// Video RTP, RTX, and FEC.
    Video = 2,
}

impl Class {
    pub const AUDIO: Class = Class::Rtcp;
}

/// Pace above the encoder target when the link allows.
pub const PACE_FACTOR: f64 = 2.5;
/// Wire share reserved for bypass classes (audio, RTCP, data) when braking from an estimate.
pub const BYPASS_RESERVE_BPS: u64 = 500_000;
/// Multiplicative pace recovery per second in the absence of internal overflow events.
pub const OVERFLOW_RECOVERY_PER_S: f64 = 0.25;
/// Brake depth floor (x encoder target): chained brakes must never crater the stream into
/// a starvation valley that +25%/s takes seconds to climb out of.
pub const AIMD_FLOOR_FACTOR: f64 = 0.35;
/// Burst credit window: how much wire time at the pace the bucket may hoard while the
/// link's room is unknown or short.
pub const DEBT_WINDOW_S: f64 = 0.005;
/// A link measured to have room takes the burst it delivers in `BURST_LINK_S`, never more
/// than libwebrtc's send burst interval at the pace under its byte cap.
pub const BURST_LINK_S: f64 = 0.010;
pub const BURST_WINDOW_S: f64 = 0.040;
pub const MAX_BURST_BYTES: f64 = 63_000.0;
/// Room is a link delivering a frame's leading burst at this many times the encoder's
/// rate or faster, typically over the last `LINK_SAMPLES` feedback packets and measured
/// within `LINK_MAX_AGE_S`; a link found to have room keeps it down to `LINK_KEEP_FACTOR`.
pub const LINK_HEADROOM_FACTOR: f64 = 2.0;
pub const LINK_KEEP_FACTOR: f64 = 1.5;
pub const LINK_SAMPLES: usize = 5;
pub const LINK_MAX_AGE_S: f64 = 2.0;
/// The share of the pace a still screen's cleanup may run at (`room_bps`).
pub const CLEANUP_PACE_SHARE: f64 = 0.8;
/// Floor under the burst budget: below one packet's size, that packet could never become
/// affordable; DTLS records here are MTU-sized and this keeps headroom above them.
pub const BURST_FLOOR_BYTES: f64 = 2048.0;
/// Video queue budget floor, time-denominated.
pub const CAP_MIN_MS: f64 = 120.0;
/// A path queue deeper than this, in s, holds the wire to the target (`set_path_queue`): a backlog
/// the steer drains rather than the queue it leaves standing at the link's rate.
pub const PATH_HOLD_BACKLOG_S: f64 = 0.25;
/// A shallower queue holds the wire too where feedback this recent, in s, showed the wire cut in
/// several places (the goodput a brake may size from): its queue is too short for the pace's bursts.
pub const PATH_HOLD_LOSS_S: f64 = 1.0;
/// The longest one hold lasts, in s: past the steer's drain and settling, a queue still read is a
/// path whose delay rose for good under a base not yet dated, and the hold waits for it to clear.
pub const PATH_HOLD_MAX_S: f64 = 4.0;
/// A path delivering under this share of what left here is narrower than the stream
/// (`set_follows_path`).
pub const FOLLOW_NARROW: f64 = 0.9;
/// A queue standing on a followed path is drained within this many seconds, the pace going no
/// lower than `FOLLOW_DRAIN_FLOOR` of what the path delivers.
pub const FOLLOW_DRAIN_S: f64 = 1.0;
pub const FOLLOW_DRAIN_FLOOR: f64 = 0.5;
/// What leaves here, and what bypasses the bucket, is measured at this many seconds at a time.
pub const METER_S: f64 = 0.5;
/// The path's delivery is the most any feedback of the last this many seconds read: a stall, or
/// a feedback of a few packets, reads slower than the path.
pub const FOLLOW_RATE_WINDOW_S: f64 = 1.0;
/// IDR-size floor for the video queue budget, over a rolling window of recent IDR sizes.
pub const IDR_FLOOR_FACTOR: f64 = 2.2;
pub const IDR_WINDOW: usize = 4;
pub const KEYREQ_MIN_INTERVAL_S: f64 = 0.5;
/// Sanity floor: a 0-goodput feedback window must never stall the scheduler.
pub const MIN_PACE_BPS: u64 = 100_000;
/// Defensive cap on drain sleeps.
pub const DRAIN_MAX_SLEEP_S: f64 = 0.05;
/// Frames whose end `frame_end` waits on at once; more than are ever in flight.
pub const FRAME_ENDS_MAX: usize = 64;
/// Post-enable grace: the first feedback windows carry audio-only or startup traffic and
/// would size an early brake far below capacity.
pub const GOODPUT_WARMUP_S: f64 = 5.0;
/// At most one brake per hold.
pub const BRAKE_HOLD_S: f64 = 1.0;
/// How long feedback must read no queue on the path, counted from the brake at the earliest, before
/// a pace braked far under the target returns to it: past the feedback sent before the brake.
pub const BRAKE_CLEAR_S: f64 = 0.25;
/// Only a pace under this share of the target returns so: a stall sizes a brake that deep. A
/// shallower one was sized by a path somewhat narrower than the target, whose buffer it spares.
pub const BRAKE_DEEP: f64 = 0.5;
/// A brake only trusts an estimate this fresh.
pub const GOODPUT_MAX_AGE_S: f64 = 2.0;
/// If no keyframe resurrects a dead GOP within this of the last request, resurrect anyway.
pub const RESURRECT_TIMEOUT_S: f64 = 1.0;
/// How long the video queue's overflows follow one another, no more than `OVERFLOW_RUN_S` apart,
/// before one leaves a keyframe on its way whole. A step to a narrower link is through in less,
/// and its keyframes are better cut: the next one is newer.
pub const KEY_CUT_S: f64 = 2.0;
pub const OVERFLOW_RUN_S: f64 = 1.5;
/// Data-channel backpressure: senders block once the backlog passes the high water mark
/// and are released again below the low water mark.
pub const DC_HIGH_WATER_BYTES: usize = 2_000_000;
pub const DC_LOW_WATER_BYTES: usize = 1_000_000;
/// Cap on one backpressure wait.
pub const DC_BLOCK_TIMEOUT_S: f64 = 1.0;

/// Data-channel bytes that go ahead of waiting video before video takes its turns.
pub const DATA_AHEAD_BYTES: usize = 8_000;
/// Bytes of waiting video that leave for each of data's past `DATA_AHEAD_BYTES`.
pub const VIDEO_PER_DATA: usize = 3;

/// What `send` decided for a packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The packet goes to the wire now; the caller writes it.
    SendNow,
    /// The packet is queued; `drain` releases it.
    Queued,
    /// The packet was dropped: video refused while its GOP is abandoned.
    Dropped,
    /// The packet overflowed the video budget or found the queue stale: the queue was
    /// purged and the packet refused. `first_tag` is the oldest tag dropped. The caller
    /// answers with `resolve_overflow` once it knows whether the video sender resyncs its
    /// peer; until then, or where it does not, the GOP is abandoned.
    Overflow { first_tag: Option<u16> },
}

/// What the pacer tells its driver after a call.
#[derive(Clone, Debug, PartialEq)]
pub enum PacerEvent {
    /// Ask the video source for a keyframe.
    KeyframeRequest,
    /// A video packet with this tag was dropped, refused, or purged: the transport's loss
    /// accounting leaves it out (`TwccSender::dropped`).
    Dropped(u16),
    /// The video packet with this tag, the last of its frame, left for the wire at `at`.
    FrameLeft { tag: u16, at: f64 },
}

/// A packet released by `drain`, for the driver to write.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub data: Bytes,
    pub class: Class,
    pub tag: Option<u16>,
}

/// The counters a running deployment reads as `webrtc_pacer_*` gauges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacerStats {
    pub video_dropped: u64,
    pub keyreqs: u64,
    pub gop_resets: u64,
    pub resyncs: u64,
    pub idr_resurrects: u64,
    pub timeout_resurrects: u64,
    pub stale_resets: u64,
    pub paced_bytes: u64,
    pub queue_max_bytes: u64,
    pub fastpath_bytes: u64,
    pub padding_bytes: u64,
}

/// The counters with the pacer's current rates and queue.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub stats: PacerStats,
    pub pace_bps: u64,
    pub burst_bytes: u64,
    pub queued_bytes: usize,
    pub video_bytes: usize,
    pub idr_floor_bytes: usize,
    pub frame_floor_bytes: usize,
    pub gop_dead: bool,
}

struct Queued {
    data: Bytes,
    tag: Option<u16>,
    at: f64,
}

/// A byte count's rate, read over `METER_S` at a time.
#[derive(Default)]
struct Meter {
    bytes: usize,
    since: f64,
    bps: f64,
}

impl Meter {
    fn add(&mut self, n: usize, now: f64) {
        self.roll(now);
        self.bytes += n;
    }

    /// The rate over the last whole stretch by `now`.
    fn bps(&mut self, now: f64) -> f64 {
        self.roll(now);
        self.bps
    }

    fn roll(&mut self, now: f64) {
        if now - self.since >= METER_S {
            self.bps = self.bytes as f64 * 8.0 / (now - self.since);
            self.bytes = 0;
            self.since = now;
        }
    }
}

pub struct Pacer {
    encoder_bps: u64,
    /// Congestion-controlled encoder target; the configured rate remains the capacity ceiling.
    steered_bps: Option<u64>,
    /// Whether the wire is held to the target (`set_path_queue`).
    path_hold: bool,
    /// The pace the hold found, given back when it ends.
    pace_before_hold: Option<u64>,
    /// When the hold in force began.
    hold_since: f64,
    /// Whether a hold ran its `PATH_HOLD_MAX_S` since the queue last cleared.
    hold_spent: bool,
    /// Whether the pace follows what the path delivers (`set_follows_path`).
    follows_path: bool,
    /// What the path delivers of what this pacer paces, once a queue showed it narrower than the
    /// stream: the rate a followed path is paced at.
    path_bps: Option<f64>,
    /// Whether the newest feedback found a queue standing on the path, since when one stands, and
    /// what the feedback of the last `FOLLOW_RATE_WINDOW_S` read the path delivering, oldest first.
    path_queued: bool,
    queue_since: f64,
    deliveries: VecDeque<(f64, f64)>,
    /// Whether a followed path's drain ran its `PATH_HOLD_MAX_S` since the queue last cleared.
    drain_spent: bool,
    /// Whether video waited for the pace since a followed pace last rose.
    held_back: bool,
    /// What left here numbered for transport-wide feedback, which reports it delivered, and what
    /// of it bypassed the bucket.
    wire: Meter,
    bypass: Meter,
    goodput_bps: Option<u64>,
    goodput_at: f64,
    brake_hold_until: f64,
    clear_since: Option<f64>,
    /// Tags whose frame's end the sender waits on, oldest first.
    frame_ends: VecDeque<u16>,
    /// The subset that ends a keyframe still queued, rather than already on the wire.
    key_ends: VecDeque<u16>,
    /// When the video queue's overflows began to follow one another, and the last of them.
    overflows: Option<(f64, f64)>,
    data_queue: VecDeque<Queued>,
    video_queue: VecDeque<Queued>,
    /// What data sent ahead of waiting video, in bytes, less what video made up since.
    data_ahead: usize,
    bytes_queued: usize,
    video_bytes: usize,
    credit: f64,
    debt_cap: f64,
    narrow_cap: f64,
    link_bps: Option<f64>,
    link_at: f64,
    link_recent: VecDeque<f64>,
    /// The typical delivery of the last bursts measured, kept past `LINK_MAX_AGE_S` (`burst_bps`).
    burst_bps: Option<f64>,
    link_room: bool,
    pace_bps: u64,
    ever_overflowed: bool,
    last_pace_update_at: f64,
    last: f64,
    stopped: bool,
    idr_sizes: VecDeque<usize>,
    idr_floor_bytes: usize,
    pace_bound: Option<u64>,
    frame_floor_bytes: usize,
    gop_dead: bool,
    /// A receiver-requested key does not make already-transmitted RTP history a failed GOP.
    receiver_recovery: bool,
    last_keyreq: f64,
    keyreq_answered: bool,
    enabled_at: f64,
    gop_dead_at: f64,
    oversize_warned: bool,
    /// Whole-GOP deadline for queued video, never tighter than one IDR's wire time; off at
    /// zero, since purging the backlog stalls the receiver's jitter buffer on the gap.
    stale_deadline_s: f64,
    pending_reset: Option<(String, usize)>,
    events: Vec<PacerEvent>,
    stats: PacerStats,
    stats_prev: PacerStats,
}

impl Pacer {
    pub fn new(encoder_bps: u64, now: f64) -> Self {
        let mut pacer = Self {
            encoder_bps: encoder_bps.max(100_000),
            steered_bps: None,
            path_hold: false,
            pace_before_hold: None,
            hold_since: 0.0,
            hold_spent: false,
            follows_path: false,
            path_bps: None,
            path_queued: false,
            queue_since: now,
            deliveries: VecDeque::new(),
            drain_spent: false,
            held_back: false,
            wire: Meter::default(),
            bypass: Meter::default(),
            goodput_bps: None,
            goodput_at: 0.0,
            brake_hold_until: 0.0,
            clear_since: None,
            frame_ends: VecDeque::with_capacity(FRAME_ENDS_MAX),
            key_ends: VecDeque::with_capacity(FRAME_ENDS_MAX),
            overflows: None,
            data_queue: VecDeque::new(),
            video_queue: VecDeque::new(),
            data_ahead: 0,
            bytes_queued: 0,
            video_bytes: 0,
            credit: 0.0,
            debt_cap: 0.0,
            narrow_cap: 0.0,
            link_bps: None,
            link_at: 0.0,
            link_recent: VecDeque::with_capacity(LINK_SAMPLES),
            burst_bps: None,
            link_room: false,
            pace_bps: MIN_PACE_BPS,
            ever_overflowed: false,
            last_pace_update_at: 0.0,
            last: now,
            stopped: false,
            idr_sizes: VecDeque::with_capacity(IDR_WINDOW),
            idr_floor_bytes: 0,
            pace_bound: None,
            frame_floor_bytes: 0,
            gop_dead: false,
            receiver_recovery: false,
            last_keyreq: 0.0,
            keyreq_answered: true,
            enabled_at: now,
            gop_dead_at: 0.0,
            oversize_warned: false,
            stale_deadline_s: 0.0,
            pending_reset: None,
            events: Vec::new(),
            stats: PacerStats::default(),
            stats_prev: PacerStats::default(),
        };
        pacer.refresh_windows(now);
        pacer
    }

    /// Enable the stale-video deadline: video queued longer than `seconds` is purged. Off (0)
    /// unless set; the server does not set it.
    pub fn set_stale_deadline(&mut self, seconds: f64) {
        self.stale_deadline_s = seconds.max(0.0);
    }

    /// The events since the last call, for the driver to apply.
    pub fn take_events(&mut self) -> Vec<PacerEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn set_encoder_bps(&mut self, bps: u64, now: f64) {
        let bps = bps.max(100_000);
        if bps != self.encoder_bps {
            self.encoder_bps = bps;
            self.refresh_windows(now);
        }
    }

    /// Set the congestion-controlled encoder target, or clear it to restore the configured
    /// target. The configured rate keeps the queue capacity; the active target sizes pacing,
    /// link-headroom thresholds, and burst budgets. Clearing a target also clears an overflow
    /// brake.
    pub fn set_steered_bps(&mut self, bps: Option<u64>, now: f64) {
        let bps = bps.map(|bps| bps.max(MIN_PACE_BPS));
        if bps == self.steered_bps {
            return;
        }
        self.steered_bps = bps;
        if bps.is_none() {
            self.pace_bound = None;
            self.ever_overflowed = false;
            self.last_pace_update_at = now;
            self.path_hold = false;
            self.pace_before_hold = None;
        }
        self.refresh_windows(now);
    }

    /// Bound the pace to `bps`, what a path that queues little delivered while it lost the rest, or
    /// let it to `PACE_FACTOR` of the target again.
    pub fn set_pace_bound(&mut self, bps: Option<u64>, now: f64) {
        if bps != self.pace_bound {
            self.pace_bound = bps;
            self.refresh_windows(now);
        }
    }

    /// Take a target raised by the setting it follows, at the whole pace: a brake kept from the
    /// old target would hold the new one's frames in the queue until they overflow it, and says
    /// nothing of a path that was asked for less.
    pub fn raise_steered_bps(&mut self, bps: u64, now: f64) {
        self.forget_brake(now);
        self.pace_bound = None;
        self.steered_bps = Some(bps.max(MIN_PACE_BPS));
        self.refresh_windows(now);
    }

    /// Trains of padding read the path as wider than a cut had left it: a brake from before says
    /// nothing of it now. Kept, it would recover by a quarter a second behind a target that
    /// doubles in one, whose frames would overflow the queue again and again.
    pub fn path_widened(&mut self, now: f64) {
        self.forget_brake(now);
        self.refresh_windows(now);
    }

    /// Give the active target its whole pace again, until the next brake.
    fn forget_brake(&mut self, now: f64) {
        self.ever_overflowed = false;
        self.brake_hold_until = self.brake_hold_until.min(now);
        self.last_pace_update_at = now;
    }

    /// While a backlog stands on the path (`PATH_HOLD_BACKLOG_S`), or a shallower queue whose wire
    /// cut feedback within `PATH_HOLD_LOSS_S`, the wire takes the target and no more, and the video
    /// queue holds what the pace sends in `CAP_MIN_MS`: past that a frame is stale, and dropping
    /// it here costs less than queueing it on the path. `queue_s` is the newest feedback's queue
    /// under its least-delayed packet, and `delivered_bps` the rate that feedback read the path
    /// delivering at, which a followed path is paced by (`set_follows_path`).
    pub fn set_path_queue(&mut self, queue_s: f64, delivered_bps: Option<f64>, now: f64) {
        let present = queue_s * 1000.0 > TWCC_QUEUE_MS;
        if !present {
            self.drain_spent = false;
        } else if !self.path_queued {
            self.queue_since = now;
        }
        self.path_queued = present;
        while self
            .deliveries
            .front()
            .is_some_and(|(at, _)| now - at > FOLLOW_RATE_WINDOW_S)
        {
            self.deliveries.pop_front();
        }
        if let Some(bps) = delivered_bps {
            self.deliveries.push_back((now, bps));
        }
        self.hold_path(queue_s, now);
        self.release_brake(now);
        if self.follows_path {
            self.follow_path(queue_s, now);
        }
    }

    /// Pace at what the path delivers, not at `PACE_FACTOR` of the target, where `follows`: a
    /// page beside its display's owner whose sender leaves frames out for it on what waits here
    /// (module docs). Turned off, the path's rate is forgotten and the pace is the target's again.
    pub fn set_follows_path(&mut self, follows: bool, now: f64) {
        if follows == self.follows_path {
            return;
        }
        self.follows_path = follows;
        self.path_bps = None;
        if !follows {
            // As the owner, or alone, the page is paced as one never beside it was.
            self.ever_overflowed = false;
            self.last_pace_update_at = now;
        }
        self.refresh_windows(now);
    }

    /// Whether the pace follows what the path delivers.
    pub fn follows_path(&self) -> bool {
        self.follows_path
    }

    /// Learn the path's rate from the queue standing on it, and pace at it (module docs).
    fn follow_path(&mut self, queue_s: f64, now: f64) {
        let bypass = self.bypass.bps(now);
        let sent = self.wire.bps(now);
        let delivered = self
            .deliveries
            .iter()
            .map(|(_, bps)| *bps)
            .fold(0.0, f64::max);
        if delivered > 0.0 {
            if self.path_queued && delivered < FOLLOW_NARROW * sent {
                if self.path_bps.is_none() {
                    log::debug!(
                        target: "webrtc",
                        "pacer: the path delivers {:.0} kbit/s of {:.0} sent; pacing at it",
                        delivered / 1000.0,
                        sent / 1000.0
                    );
                }
                self.path_bps = Some((delivered - bypass).max(MIN_PACE_BPS as f64));
            } else if let Some(path) = self.path_bps {
                self.path_bps = Some(path.max(delivered.min(sent) - bypass));
            }
        }
        let Some(path) = self.path_bps else {
            return;
        };
        if self.path_queued && now - self.queue_since > PATH_HOLD_MAX_S {
            self.drain_spent = true;
        }
        let pace = if self.path_queued && !self.drain_spent {
            self.held_back = false;
            let delivering = if delivered > 0.0 {
                (delivered - bypass).min(path)
            } else {
                path
            };
            (delivering * (1.0 - queue_s / FOLLOW_DRAIN_S)).max(FOLLOW_DRAIN_FLOOR * path)
        } else {
            path.max(self.pace_bps as f64)
        };
        let ceiling = self.pace_ceiling();
        self.pace_bps = (pace.min(ceiling) as u64).max(MIN_PACE_BPS);
        self.apply_pace(now);
    }

    /// Return a pace braked under `BRAKE_DEEP` of the target to it once the path has read clear for
    /// `BRAKE_CLEAR_S`: the encoder runs at the target, so a pace under it overflows the video queue
    /// again and again for as long as the recovery takes, on a path that has the room.
    fn release_brake(&mut self, now: f64) {
        if self.path_queued {
            self.clear_since = None;
            return;
        }
        let since = *self.clear_since.get_or_insert(now);
        let target = self.target_bps();
        if self.ever_overflowed
            && self.path_bps.is_none()
            && (self.pace_bps as f64) < BRAKE_DEEP * target as f64
            && now - since >= BRAKE_CLEAR_S
        {
            self.pace_bps = target;
            self.apply_pace(now);
        }
    }

    /// The hold `set_path_queue` describes.
    fn hold_path(&mut self, queue_s: f64, now: f64) {
        let present = queue_s * 1000.0 > TWCC_QUEUE_MS;
        if !present {
            self.hold_spent = false;
        }
        // Without a steered target nothing drains the queue, and the hold would only shrink
        // the video queue under the configured rate.
        let mut hold = present
            && self.steered_bps.is_some()
            && !self.hold_spent
            && (queue_s > PATH_HOLD_BACKLOG_S
                || (self.goodput_at > 0.0 && now - self.goodput_at < PATH_HOLD_LOSS_S));
        if hold && self.path_hold && now - self.hold_since > PATH_HOLD_MAX_S {
            self.hold_spent = true;
            hold = false;
        }
        if hold == self.path_hold {
            return;
        }
        self.path_hold = hold;
        if hold {
            self.hold_since = now;
            self.pace_before_hold = Some(self.pace_bps);
        } else if let Some(before) = self.pace_before_hold.take() {
            // The hold, not a brake, held the pace down: what it found comes back at once.
            self.pace_bps = self.pace_bps.max(before);
        }
        self.refresh_windows(now);
    }

    fn pace_factor(&self) -> f64 {
        if self.path_hold { 1.0 } else { PACE_FACTOR }
    }

    /// The most the pace is let to: `PACE_FACTOR` of the target, and no more than a path that loses
    /// what comes past its rate delivers (`set_pace_bound`), short of the target.
    fn pace_ceiling(&self) -> f64 {
        let target = self.target_bps() as f64;
        let ceiling = self.pace_factor() * target;
        self.pace_bound
            .map_or(ceiling, |bound| ceiling.min(target.max(bound as f64)))
    }

    fn target_bps(&self) -> u64 {
        self.steered_bps.unwrap_or(self.encoder_bps)
    }

    /// The estimate is control input only at overflow events: braking on own-output
    /// measurement continuously is a feedback loop that always drifts. AIMD: estimates
    /// merely size the step taken on overflow.
    pub fn set_goodput_bps(&mut self, bps: Option<u64>, now: f64) {
        let Some(bps) = bps else {
            return;
        };
        if now - self.enabled_at < GOODPUT_WARMUP_S {
            return;
        }
        if bps > 0 {
            self.goodput_bps = Some(bps);
            self.goodput_at = now;
        }
    }

    /// Take the rate the wire delivered a frame's leading burst at: 0 when the feedback
    /// showed the wire losing packets, `None` when it held no burst to measure, which leaves
    /// the last estimate to age out.
    pub fn set_link_bps(&mut self, bps: Option<f64>, now: f64) {
        let Some(bps) = bps else {
            return;
        };
        self.link_bps = Some(bps);
        self.link_at = now;
        if bps > 0.0 {
            if self.link_recent.len() == LINK_SAMPLES {
                self.link_recent.pop_front();
            }
            self.link_recent.push_back(bps);
            self.burst_bps = Some(self.typical_link());
        } else {
            self.link_recent.clear();
            self.burst_bps = None;
        }
        self.apply_pace(now);
    }

    fn typical_link(&self) -> f64 {
        if self.link_recent.is_empty() {
            return 0.0;
        }
        let mut sorted: Vec<f64> = self.link_recent.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = sorted.len();
        if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        }
    }

    /// The rate a still screen's cleanup may take through this pacer: what the wire
    /// delivered frames' leading bursts at, typically, within `CLEANUP_PACE_SHARE` of the
    /// pace; 0 where the latest feedback showed the wire losing packets, `None` where none
    /// measured it.
    pub fn room_bps(&self, now: f64) -> Option<f64> {
        let link = self.link_bps?;
        if now - self.link_at > LINK_MAX_AGE_S {
            return None;
        }
        if link == 0.0 {
            return Some(0.0);
        }
        let typical = if self.link_recent.is_empty() {
            link
        } else {
            self.typical_link()
        };
        Some(typical.min(CLEANUP_PACE_SHARE * self.pace_bps as f64))
    }

    /// What the wire last delivered frames' leading bursts at, typically, however long ago: the
    /// path's own rate or over it, whatever the pace. `None` where none was measured, or the
    /// latest feedback that measured one showed the wire losing packets.
    pub fn burst_bps(&self) -> Option<f64> {
        self.burst_bps
    }

    /// Take a video frame of `size` bytes into the queue whole: a still screen's cleanup
    /// frame at the rate `room_bps` gave.
    pub fn set_frame_floor(&mut self, size: usize) {
        self.frame_floor_bytes = size;
    }

    /// How much of a frame leaves unpaced whatever the link's room: the leading bytes whose
    /// arrivals measure the link rather than the pace.
    pub fn burst_probe_bytes(&self) -> f64 {
        self.narrow_cap
    }

    pub fn pace_bps(&self) -> u64 {
        self.pace_bps
    }

    pub fn burst_bytes(&self) -> f64 {
        self.debt_cap
    }

    pub fn gop_dead(&self) -> bool {
        self.gop_dead
    }

    /// Refused intermediate deltas and repairs must retain transmitted history for this
    /// receiver-driven recovery, unlike an overflow or a wire write failure.
    pub(crate) fn receiver_recovery(&self) -> bool {
        self.gop_dead && self.receiver_recovery
    }

    pub fn stats(&self) -> &PacerStats {
        &self.stats
    }

    /// Brake on queue overflow, sized by wire evidence alone: a brake needs a fresh goodput
    /// estimate and runs at most once per `BRAKE_HOLD_S`; without an estimate the GOP reset
    /// stands alone.
    fn on_overflow(&mut self, now: f64) {
        if now < self.brake_hold_until {
            return;
        }
        let est = if now - self.goodput_at <= GOODPUT_MAX_AGE_S {
            self.goodput_bps
        } else {
            None
        };
        let Some(est) = est.filter(|e| *e > 0) else {
            return;
        };
        let target = MIN_PACE_BPS
            .max(est.saturating_sub(BYPASS_RESERVE_BPS))
            .max((AIMD_FLOOR_FACTOR * self.target_bps() as f64) as u64);
        if target < self.pace_bps {
            // A brake within a hold keeps its pace when the hold ends.
            self.pace_before_hold = None;
            self.ever_overflowed = true;
            self.brake_hold_until = now + BRAKE_HOLD_S;
            self.clear_since = None;
            self.last_pace_update_at = now;
            self.pace_bps = target;
            self.apply_pace(now);
        }
    }

    /// +25%/s multiplicative recovery toward the encoder ceiling; only a brake resets the
    /// clock, so reset churn cannot stall the climb.
    pub fn maybe_recover_pace(&mut self, now: f64) {
        let dt = now - self.last_pace_update_at;
        if dt < 0.25 {
            return;
        }
        let ceiling = self.pace_ceiling();
        self.last_pace_update_at = now;
        if self.link_bps.is_some_and(|l| l > 0.0) && now - self.link_at > LINK_MAX_AGE_S {
            self.link_bps = None;
            self.link_recent.clear();
            self.apply_pace(now);
        }
        if self.pace_bps as f64 >= ceiling {
            return;
        }
        // A followed pace rises only on what shows the path may carry more: it held video back,
        // with no queue standing on the path to drain.
        let held_back = std::mem::take(&mut self.held_back);
        if self.path_bps.is_some() && (!held_back || (self.path_queued && !self.drain_spent)) {
            return;
        }
        let grown =
            (self.pace_bps as f64 * (1.0 + OVERFLOW_RECOVERY_PER_S).powf(dt.min(4.0))) as u64;
        self.pace_bps = (ceiling as u64).min(grown.max(MIN_PACE_BPS));
        if self.pace_bps as f64 >= ceiling {
            self.path_bps = None;
        }
        self.apply_pace(now);
    }

    /// Re-derive the burst budget from the pace and the link, and clamp credit to it. The
    /// budget is `DEBT_WINDOW_S` of the pace while the link's room is unknown or short. A
    /// link the latest feedback showed delivering a frame's leading burst at
    /// `LINK_HEADROOM_FACTOR` times the active target or faster, with nothing lost and the
    /// pace not braked, takes what it delivers in `BURST_LINK_S`, at most libwebrtc's burst,
    /// so a frame leaves whole instead of trickling out at the pace behind its first
    /// packets. Room is judged on the median of the last `LINK_SAMPLES` estimates and kept
    /// while that stays at `LINK_KEEP_FACTOR` times the active target or more, and a latest
    /// estimate below the active target closes the room at once.
    fn apply_pace(&mut self, now: f64) {
        let pace_bytes = self.pace_bps as f64 / 8.0;
        let mut cap = (pace_bytes * DEBT_WINDOW_S).max(BURST_FLOOR_BYTES);
        self.narrow_cap = cap;
        let typical = self.typical_link();
        let factor = if self.link_room {
            LINK_KEEP_FACTOR
        } else {
            LINK_HEADROOM_FACTOR
        };
        let target = self.target_bps() as f64;
        self.link_room = self.link_bps.is_some_and(|link| {
            link > 0.0
                && link >= target
                && typical >= factor * target
                && now - self.link_at <= LINK_MAX_AGE_S
        });
        if self.link_room && self.pace_bps >= (PACE_FACTOR * target) as u64 {
            let link = self.link_bps.unwrap_or(0.0);
            cap = cap.max(
                (link.min(typical) / 8.0 * BURST_LINK_S)
                    .min(pace_bytes * BURST_WINDOW_S)
                    .min(MAX_BURST_BYTES),
            );
        }
        self.debt_cap = cap;
        if self.credit > cap {
            self.credit = cap;
        }
    }

    fn refresh_windows(&mut self, now: f64) {
        let ceiling = self.pace_ceiling() as u64;
        // Until the first brake, or a followed path's rate, the active target owns the pace;
        // afterwards it can only clamp it.
        self.pace_bps = if self.ever_overflowed || self.path_bps.is_some() {
            self.pace_bps.min(ceiling)
        } else {
            ceiling
        };
        self.pace_bps = self.pace_bps.max(MIN_PACE_BPS);
        self.apply_pace(now);
    }

    fn video_cap_bytes(&self) -> usize {
        let configured_pace = if self.path_hold {
            self.pace_bps as f64
        } else {
            PACE_FACTOR * self.encoder_bps as f64
        };
        let base = (configured_pace / 8.0 * CAP_MIN_MS / 1000.0) as usize;
        base.max(self.idr_floor_bytes).max(self.frame_floor_bytes)
    }

    /// Feed the sliding-window IDR floor and resurrect the stream after a GOP reset. Only
    /// natural keyframes enter the window: a forced keyframe is emitted at the collapsed
    /// bitrate that made the pacer ask for it, so letting it evict a window entry would
    /// shrink the floor, shrink the cap, and trigger the next reset. A forced keyframe may
    /// still raise the floor. A keyframe arriving within `KEYREQ_MIN_INTERVAL_S` of the
    /// pacer's own request is treated as forced whatever the caller says, since on the
    /// pre-encoded path the sender cannot tell the two apart.
    pub fn note_keyframe(&mut self, total_payload_bytes: usize, natural: bool, now: f64) {
        let size = total_payload_bytes;
        let natural = natural && now - self.last_keyreq >= KEYREQ_MIN_INTERVAL_S;
        if natural {
            if self.idr_sizes.len() == IDR_WINDOW {
                self.idr_sizes.pop_front();
            }
            self.idr_sizes.push_back(size);
            let largest = self.idr_sizes.iter().copied().max().unwrap_or(0);
            self.idr_floor_bytes = (largest as f64 * IDR_FLOOR_FACTOR) as usize;
        } else {
            self.idr_floor_bytes = self
                .idr_floor_bytes
                .max((size as f64 * IDR_FLOOR_FACTOR) as usize);
        }
        self.keyreq_answered = true;
        if self.gop_dead {
            self.receiver_recovery = false;
            self.gop_dead = false;
            self.stats.idr_resurrects += 1;
            log::debug!(
                target: "webrtc",
                "pacer: keyframe of {size} bytes resurrects video {:.0} ms after the reset",
                (now - self.gop_dead_at) * 1000.0
            );
        }
    }

    /// Ask for a keyframe, unless one was asked for within `KEYREQ_MIN_INTERVAL_S` and has
    /// not arrived yet: that one resurrects the stream when it comes.
    pub fn request_keyframe_once(&mut self, now: f64) {
        if !self.keyreq_answered && now - self.last_keyreq < KEYREQ_MIN_INTERVAL_S {
            return;
        }
        self.last_keyreq = now;
        self.keyreq_answered = false;
        self.stats.keyreqs += 1;
        self.events.push(PacerEvent::KeyframeRequest);
    }

    /// Prepare for the keyframe the caller is about to request from its encoder. Packets still
    /// queued for the old GOP cannot help a receiver that asked for a fresh decode entry point,
    /// and a repair queued behind them only delays that entry point again. Already-sent RTP and
    /// the other classes are untouched. No request is emitted here: the caller makes that one.
    pub(crate) fn expect_keyframe(&mut self, now: f64) {
        if self.gop_dead {
            return;
        }
        if !self.key_ends.is_empty() {
            // A genuine queued IDR is the suppressing key-on-way even if this transport has
            // no delivery estimate yet. Never discard its remaining packets for another PLI.
            return;
        }
        let video_wait_s = self.video_bytes as f64 * 8.0 / self.pace_bps.max(1) as f64;
        if video_wait_s < RESURRECT_TIMEOUT_S {
            return;
        }
        let (_, purged) = self.purge_video();
        self.gop_dead = true;
        self.receiver_recovery = true;
        self.gop_dead_at = now;
        // The caller's request is the outstanding one, for the usual retry throttle.
        self.last_keyreq = now;
        self.keyreq_answered = false;
        self.stats.gop_resets += 1;
        if purged > 0 {
            // Retiring real backlog must not hide the same fresh wire evidence an overflow cut
            // would have learned from. With none, the recovery is scheduling only.
            self.on_overflow(now);
            log::info!(
                target: "webrtc",
                "pacer: receiver keyframe => {purged} stale queued packets purged"
            );
        }
    }

    /// Bytes the video queue takes before a packet overflows it.
    pub fn video_room(&self) -> usize {
        self.video_cap_bytes().saturating_sub(self.video_bytes)
    }

    /// Bytes that leave before a video packet sent now: the video queued, and what of the data
    /// `next_class` lets ahead of it.
    fn ahead_of_video(&self) -> usize {
        let data = self.bytes_queued - self.video_bytes;
        let turns = if self.video_queue.is_empty() {
            DATA_AHEAD_BYTES
        } else {
            DATA_AHEAD_BYTES.saturating_sub(self.data_ahead)
        };
        self.video_bytes + data.min(turns + self.video_bytes / VIDEO_PER_DATA)
    }

    /// Seconds until a video packet sent now leaves, at the current pace.
    pub fn drain_s(&self) -> f64 {
        self.ahead_of_video() as f64 * 8.0 / self.pace_bps.max(1) as f64
    }

    /// The part of a packet's wait to reach the peer that it spends here, counted with the queue
    /// standing on the path: `drain_s`, but at a followed path's rate where a drain holds the pace
    /// under it, since what the drain keeps here it takes off the path's queue, and the two
    /// together leave at that rate.
    pub fn backlog_s(&self) -> f64 {
        let pace = (self.pace_bps as f64).max(self.path_bps.unwrap_or(0.0));
        self.ahead_of_video() as f64 * 8.0 / pace.max(1.0)
    }

    /// The frames whose last packet waits in the queue.
    pub fn frames_pending(&self) -> usize {
        self.frame_ends.len()
    }

    pub fn bytes_queued(&self) -> usize {
        self.bytes_queued
    }

    /// Whether data-channel senders must wait: the backlog passed the high water mark. A
    /// driver holds them until `data_released`, for `DC_BLOCK_TIMEOUT_S` at most, since a
    /// wedged wire must slow senders, never park them forever.
    pub fn data_blocked(&self) -> bool {
        self.bytes_queued >= DC_HIGH_WATER_BYTES
    }

    /// Whether the backlog fell back to the low water mark.
    pub fn data_released(&self) -> bool {
        self.bytes_queued <= DC_LOW_WATER_BYTES
    }

    /// Whether a padding packet of `n` bytes goes out now: nothing queued, video flowing, and
    /// credit covering it. Padding never queues, so no frame waits behind it here, and none is
    /// ever dropped for it.
    pub fn padding_room(&mut self, n: usize, now: f64) -> bool {
        if self.stopped || self.bytes_queued > 0 || self.gop_dead {
            return false;
        }
        self.accrue(now);
        n as f64 <= self.credit
    }

    /// Spend the credit of a padding packet of `n` bytes, what there is of it: a train
    /// (`RtpSender::send_train`) sends more than `padding_room` admitted, and what it owed would
    /// hold the audio and the frames behind it.
    pub fn take_padding(&mut self, n: usize) {
        self.credit = (self.credit - n as f64).max(self.credit.min(0.0));
        self.stats.padding_bytes += n as u64;
    }

    fn accrue(&mut self, now: f64) {
        self.credit = self
            .debt_cap
            .min(self.credit + (now - self.last) * self.pace_bps as f64 / 8.0);
        self.last = now;
    }

    /// Send `data` now, queue it, or drop it. `tag` names a video packet to `PacerEvent::
    /// Dropped` and `FrameLeft`. A `Verdict::Overflow` left unresolved is resolved as not
    /// resynced by the next call.
    pub fn send(&mut self, data: Bytes, class: Class, tag: Option<u16>, now: f64) -> Verdict {
        if self.pending_reset.is_some() {
            self.resolve_overflow(false, now);
        }
        let n = data.len();
        if class == Class::Rtcp {
            self.stats.fastpath_bytes += n as u64;
            if tag.is_some() {
                self.bypass.add(n, now);
                self.wire.add(n, now);
            }
            return Verdict::SendNow;
        }
        self.maybe_recover_pace(now);
        if class == Class::Video && self.gop_dead && self.key_leaving() {
            // The frames behind it are gone, and the next keyframe is one made once it has left.
            self.gop_dead_at = now;
            self.stats.video_dropped += 1;
            self.drop_tag(tag);
            return Verdict::Dropped;
        }
        if class == Class::Video && self.gop_dead {
            // Safety net: if no keyframe resurrected the class within the timeout, let video
            // flow again anyway; the decoder recovers at the next keyframe.
            if now - self.gop_dead_at >= RESURRECT_TIMEOUT_S {
                self.gop_dead = false;
                self.receiver_recovery = false;
                self.stats.timeout_resurrects += 1;
                log::info!(
                    target: "webrtc",
                    "pacer: no keyframe within {RESURRECT_TIMEOUT_S:.1}s of reset; resurrecting video optimistically"
                );
            } else {
                // The request that caused the reset may have shared the display's IDR floor with
                // an earlier request whose keyframe the reset dropped. Keep asking at the existing
                // throttle instead of waiting for a receiver PLI past the resurrection deadline.
                self.request_keyframe_once(now);
                self.stats.video_dropped += 1;
                self.drop_tag(tag);
                return Verdict::Dropped;
            }
        }
        if self.stale_deadline_s > 0.0
            && class == Class::Video
            && let Some(head) = self.video_queue.front()
        {
            let mut deadline = self.stale_deadline_s;
            if self.idr_floor_bytes > 0 {
                let idr_time = self.idr_floor_bytes as f64 * 8.0 / self.pace_bps.max(1) as f64;
                deadline = deadline.max(idr_time);
            }
            if now - head.at > deadline {
                let reason = format!("video backlog stale (>{:.0}ms)", deadline * 1000.0);
                self.stats.stale_resets += 1;
                self.stats.video_dropped += 1;
                return self.reset_gop(reason, tag, 0);
            }
        }
        // Fast path when nothing is buffered: anything credit covers goes straight out.
        if self.bytes_queued == 0 {
            self.accrue(now);
            if n as f64 <= self.credit {
                self.credit -= n as f64;
                self.stats.fastpath_bytes += n as u64;
                if let Some(tag) = tag {
                    self.wire.add(n, now);
                    self.left(tag, now);
                }
                return Verdict::SendNow;
            }
        }
        // Video queue budget: a packet the budget cannot hold abandons the GOP, queue and
        // all. The cap is video-only: audio and data never push an IDR out.
        if class == Class::Video && self.video_bytes + n > self.video_cap_bytes() {
            self.stats.video_dropped += 1;
            let since = match self.overflows {
                Some((since, last)) if now - last <= OVERFLOW_RUN_S => since,
                _ => now,
            };
            self.overflows = Some((since, now));
            let kept = if now - since >= KEY_CUT_S {
                self.through_key()
            } else {
                0
            };
            return self.reset_gop("video queue overflow".to_string(), tag, kept);
        }
        let queue = match class {
            Class::Video => &mut self.video_queue,
            _ => &mut self.data_queue,
        };
        queue.push_back(Queued { data, tag, at: now });
        if class == Class::Video {
            self.video_bytes += n;
            self.held_back = true;
        }
        self.bytes_queued += n;
        if self.bytes_queued as u64 > self.stats.queue_max_bytes {
            self.stats.queue_max_bytes = self.bytes_queued as u64;
        }
        self.accrue(now);
        Verdict::Queued
    }

    fn left(&mut self, tag: u16, now: f64) {
        self.forget_key_end(tag);
        if let Some(pos) = self.frame_ends.iter().position(|t| *t == tag) {
            self.frame_ends.remove(pos);
            self.events.push(PacerEvent::FrameLeft { tag, at: now });
        }
    }

    /// A video packet tagged `tag` will not reach the wire: its frame's end is forgotten and
    /// the transport's loss accounting told.
    pub fn drop_tag(&mut self, tag: Option<u16>) {
        if let Some(tag) = tag {
            self.forget_key_end(tag);
            if let Some(pos) = self.frame_ends.iter().position(|t| *t == tag) {
                self.frame_ends.remove(pos);
            }
            self.events.push(PacerEvent::Dropped(tag));
        }
    }

    /// Call the sink once the video packet tagged `tag`, the last of its frame, leaves for
    /// the wire (`PacerEvent::FrameLeft`): how long a frame took to get there includes the
    /// time it queued here. At most `FRAME_ENDS_MAX` are held; the oldest goes first.
    pub fn frame_end(&mut self, tag: u16) {
        self.frame_end_with_keyframe(tag, false);
    }

    pub(crate) fn frame_end_with_keyframe(&mut self, tag: u16, keyframe: bool) {
        if let Some(pos) = self.frame_ends.iter().position(|t| *t == tag) {
            self.frame_ends.remove(pos);
        }
        self.forget_key_end(tag);
        self.frame_ends.push_back(tag);
        if keyframe {
            self.key_ends.push_back(tag);
        }
        while self.frame_ends.len() > FRAME_ENDS_MAX {
            if let Some(tag) = self.frame_ends.pop_front() {
                self.forget_key_end(tag);
            }
        }
    }

    fn forget_key_end(&mut self, tag: u16) {
        if let Some(pos) = self.key_ends.iter().position(|t| *t == tag) {
            self.key_ends.remove(pos);
        }
    }

    /// Forget the frame whose last packet, `tag`, will not be sent.
    pub fn forget_frame_end(&mut self, tag: u16) {
        if let Some(pos) = self.frame_ends.iter().position(|t| *t == tag) {
            self.frame_ends.remove(pos);
        }
        self.forget_key_end(tag);
    }

    /// Drop the whole video queue; the oldest tag dropped and how many packets went.
    fn purge_video(&mut self) -> (Option<u16>, usize) {
        self.purge_video_from(0)
    }

    /// Drop the video queued from the packet at `kept` on.
    fn purge_video_from(&mut self, kept: usize) -> (Option<u16>, usize) {
        let queue = self.video_queue.split_off(kept);
        let n = queue.len();
        self.stats.video_dropped += n as u64;
        let first = queue.iter().find_map(|q| q.tag);
        for q in queue {
            self.bytes_queued -= q.data.len();
            self.video_bytes -= q.data.len();
            self.drop_tag(q.tag);
        }
        (first, n)
    }

    /// The packets queued through the end of the last whole keyframe among them; one still being
    /// queued, its end named already, is none.
    fn through_key(&self) -> usize {
        self.video_queue
            .iter()
            .rposition(|q| q.tag.is_some_and(|tag| self.key_ends.contains(&tag)))
            .map_or(0, |at| at + 1)
    }

    /// The video packets queued, the newest first.
    pub(crate) fn queued_video(&self) -> impl Iterator<Item = &[u8]> {
        self.video_queue.iter().rev().map(|q| &q.data[..])
    }

    /// Whether a whole keyframe is still leaving.
    pub(crate) fn key_leaving(&self) -> bool {
        self.through_key() > 0
    }

    /// Abandon the GOP: purge the queued video, which nothing behind the requested keyframe can
    /// use, from the packet at `kept` on, and refuse the packet at hand. Where the GOP is not yet
    /// abandoned the decision is handed back as `Verdict::Overflow`, for the video sender to take
    /// the cut (`resolve_overflow`).
    fn reset_gop(&mut self, reason: String, tag: Option<u16>, kept: usize) -> Verdict {
        let (purged_first, purged) = self.purge_video_from(kept);
        let first = purged_first.or(tag);
        self.drop_tag(tag);
        if self.gop_dead {
            return Verdict::Dropped;
        }
        self.pending_reset = Some((reason, purged));
        Verdict::Overflow { first_tag: first }
    }

    /// Answer a `Verdict::Overflow`: `resynced` where the video sender resyncs its peer
    /// itself, so the purge and the brake are all and no keyframe is asked for; else the GOP
    /// is abandoned, video refused until a keyframe, and one requested, throttled.
    pub fn resolve_overflow(&mut self, resynced: bool, now: f64) {
        let Some((reason, purged)) = self.pending_reset.take() else {
            return;
        };
        if self.gop_dead {
            return;
        }
        if resynced {
            self.on_overflow(now);
            self.stats.resyncs += 1;
            log::info!(
                target: "webrtc",
                "pacer: {reason} => {purged} queued packets purged; the sender resyncs its peer"
            );
            return;
        }
        self.gop_dead = true;
        self.receiver_recovery = false;
        self.gop_dead_at = now;
        self.on_overflow(now);
        self.stats.gop_resets += 1;
        let leaving = self.key_leaving();
        if !leaving {
            self.request_keyframe_once(now);
        }
        log::info!(
            target: "webrtc",
            "pacer: {reason} => GOP reset, {purged} queued packets purged, {}",
            if leaving { "behind a keyframe still leaving" } else { "keyframe requested" }
        );
    }

    /// The class whose head leaves next: data, unless it is `DATA_AHEAD_BYTES` ahead of video
    /// that waits. `None` with nothing queued.
    fn next_class(&mut self) -> Option<Class> {
        if self.video_queue.is_empty() {
            self.data_ahead = 0;
            return (!self.data_queue.is_empty()).then_some(Class::Data);
        }
        let data = !self.data_queue.is_empty() && self.data_ahead < DATA_AHEAD_BYTES;
        Some(if data { Class::Data } else { Class::Video })
    }

    /// Release what credit covers, in `next_class`'s order, into `out`; the seconds until the
    /// next head is affordable, or `None` with nothing left queued. A packet wider than the
    /// whole burst budget can never be covered by credit, so it is released once the bucket
    /// is full so its class cannot wedge. The driver calls this again when the delay elapses
    /// and after every `send` that queued.
    pub fn drain(&mut self, now: f64, out: &mut Vec<Outgoing>) -> Option<f64> {
        if self.stopped {
            return None;
        }
        self.maybe_recover_pace(now);
        self.accrue(now);
        while let Some(class) = self.next_class() {
            let queue = if class == Class::Video {
                &mut self.video_queue
            } else {
                &mut self.data_queue
            };
            let size = queue.front().expect("a head").data.len();
            if size as f64 > self.credit {
                if size as f64 <= self.debt_cap || self.credit < self.debt_cap {
                    break;
                }
                if !self.oversize_warned {
                    self.oversize_warned = true;
                    log::warn!(
                        target: "webrtc",
                        "pacer: {size}-byte packet exceeds the {}-byte burst budget; releasing oversized packets on a full bucket",
                        self.debt_cap as u64
                    );
                }
            }
            let item = queue.pop_front().expect("a head");
            self.bytes_queued -= size;
            if class == Class::Video {
                self.video_bytes -= size;
                self.data_ahead = self.data_ahead.saturating_sub(size / VIDEO_PER_DATA);
            } else {
                self.data_ahead += size;
            }
            self.credit -= size as f64;
            self.stats.paced_bytes += size as u64;
            let tag = item.tag;
            if tag.is_some() {
                self.wire.add(size, now);
            }
            out.push(Outgoing {
                data: item.data,
                class,
                tag,
            });
            if let (Class::Video, Some(tag)) = (class, tag) {
                self.left(tag, now);
            }
        }
        let head = match self.next_class()? {
            Class::Video => self.video_queue.front(),
            _ => self.data_queue.front(),
        }
        .map(|q| q.data.len())?;
        Some(
            ((head as f64 - self.credit) * 8.0 / self.pace_bps as f64)
                .clamp(0.0005, DRAIN_MAX_SLEEP_S),
        )
    }

    /// A write the driver made failed: the receiver's reference chain dies with the queued
    /// packets, so the queues are dropped and the GOP reset, with a keyframe asked for.
    pub fn wire_failed(&mut self, tag: Option<u16>, now: f64) {
        log::warn!(target: "webrtc", "pacer: send failed; dropping queue");
        self.receiver_recovery = false;
        let verdict = self.reset_gop("send failed".to_string(), tag, 0);
        if matches!(verdict, Verdict::Overflow { .. }) {
            self.resolve_overflow(false, now);
        }
        let data = std::mem::take(&mut self.data_queue);
        self.bytes_queued = 0;
        self.video_bytes = 0;
        drop(data);
    }

    /// Stop the pacer: nothing is accepted or released after.
    pub fn close(&mut self) {
        self.stopped = true;
        log::debug!(target: "webrtc", "pacer closed: {:?}", self.snapshot());
    }

    /// Periodic counter deltas, at debug: one line per pacer per interval for as long as the
    /// session lasts and its counters move.
    pub fn log_stats(&mut self) {
        if self.stats != self.stats_prev {
            let s = &self.stats;
            let p = &self.stats_prev;
            log::debug!(
                target: "webrtc",
                "pacer: +dropped {} keyreqs {} resets {} resyncs {} paced {} fast {} | total {:?}",
                s.video_dropped - p.video_dropped,
                s.keyreqs - p.keyreqs,
                s.gop_resets - p.gop_resets,
                s.resyncs - p.resyncs,
                s.paced_bytes - p.paced_bytes,
                s.fastpath_bytes - p.fastpath_bytes,
                self.snapshot()
            );
            self.stats_prev = self.stats.clone();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            stats: self.stats.clone(),
            pace_bps: self.pace_bps,
            burst_bytes: self.debt_cap as u64,
            queued_bytes: self.bytes_queued,
            video_bytes: self.video_bytes,
            idr_floor_bytes: self.idr_floor_bytes,
            frame_floor_bytes: self.frame_floor_bytes,
            gop_dead: self.gop_dead,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_credit(&mut self, credit: f64, now: f64) {
        self.credit = credit;
        self.last = now;
    }

    #[cfg(test)]
    pub(crate) fn video_cap(&self) -> usize {
        self.video_cap_bytes()
    }

    #[cfg(test)]
    pub(crate) fn video_queue_len(&self) -> usize {
        self.video_queue.len()
    }

    #[cfg(test)]
    pub(crate) fn data_queue_len(&self) -> usize {
        self.data_queue.len()
    }

    #[cfg(test)]
    pub(crate) fn video_bytes(&self) -> usize {
        self.video_bytes
    }

    #[cfg(test)]
    pub(crate) fn overflow_now(&mut self, now: f64) {
        self.on_overflow(now);
    }

    #[cfg(test)]
    pub(crate) fn brake_hold_until(&self) -> f64 {
        self.brake_hold_until
    }

    #[cfg(test)]
    pub(crate) fn force_braked(&mut self, pace_bps: u64, now: f64) {
        self.ever_overflowed = true;
        self.pace_bps = pace_bps;
        self.apply_pace(now);
    }

    #[cfg(test)]
    pub(crate) fn reset_for_test(&mut self, now: f64) {
        let verdict = self.reset_gop("test".to_string(), None, 0);
        if matches!(verdict, Verdict::Overflow { .. }) {
            self.resolve_overflow(false, now);
        }
    }

    #[cfg(test)]
    pub(crate) fn frame_end_tags(&self) -> Vec<u16> {
        self.frame_ends.iter().copied().collect()
    }

    #[cfg(test)]
    pub(crate) fn age_video_head(&mut self, seconds: f64) {
        if let Some(head) = self.video_queue.front_mut() {
            head.at -= seconds;
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_gop_alive(&mut self) {
        self.gop_dead = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENCODER_BPS: u64 = 8_000_000;
    const NARROW_8M: f64 = 2.5 * 8_000_000.0 / 8.0 * 0.005;

    fn packet() -> Bytes {
        Bytes::from(vec![0x80u8; 1200])
    }

    #[test]
    fn padding_leaves_on_the_videos_credit_only_with_nothing_queued() {
        let now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        let credit = p.burst_bytes();
        p.set_credit(credit, now);
        assert!(
            p.padding_room(1200, now),
            "an idle pacer with credit admits padding"
        );
        p.take_padding(1200);
        assert!(
            p.stats().padding_bytes == 1200 && (p.credit - (credit - 1200.0)).abs() < 1e-6,
            "which leaves on the video's credit, counted apart"
        );
        p.set_credit(0.0, now);
        assert!(!p.padding_room(1200, now), "without credit it admits none");
        p.set_credit(1200.0, now);
        for _ in 0..30 {
            p.take_padding(1200);
        }
        assert_eq!(
            p.credit, 0.0,
            "a train owes nothing for what it sends past its credit"
        );
        p.send(packet(), Class::Video, Some(1), now);
        p.set_credit(credit, now);
        assert!(
            p.bytes_queued() > 0 && !p.padding_room(100, now),
            "nor with a frame queued, whatever its credit"
        );
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_credit(credit, now);
        p.reset_for_test(now);
        assert!(
            p.gop_dead() && !p.padding_room(100, now),
            "nor while its GOP is abandoned"
        );
        p.mark_gop_alive();
        assert!(
            p.padding_room(100, now),
            "and admits it again once video flows"
        );
    }

    #[test]
    fn a_backlog_holds_the_wire_to_the_target_and_gives_the_pace_back() {
        let now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_steered_bps(Some(1_000_000), now);
        assert_eq!(
            p.pace_bps(),
            2_500_000,
            "a steered target paces at PACE_FACTOR of it"
        );
        let open = p.video_cap_bytes();
        p.set_path_queue(0.3, None, now);
        assert_eq!(
            p.pace_bps(),
            1_000_000,
            "a backlog holds the wire to the target"
        );
        assert!(
            p.video_cap_bytes() < open
                && p.video_cap_bytes()
                    == ((1_000_000.0 / 8.0 * CAP_MIN_MS / 1000.0) as usize)
                        .max(p.idr_floor_bytes)
                        .max(p.frame_floor_bytes),
            "and the video queue to what the pace sends in CAP_MIN_MS"
        );
        p.set_path_queue(0.01, None, now + 0.5);
        assert_eq!(
            p.pace_bps(),
            2_500_000,
            "a queue gone gives the pace back at once"
        );
        assert_eq!(p.video_cap_bytes(), open);
    }

    #[test]
    fn a_shallow_queue_holds_the_wire_only_where_the_wire_cut() {
        let start = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, start);
        let now = start + GOODPUT_WARMUP_S + 1.0;
        p.set_steered_bps(Some(1_000_000), now);
        p.set_path_queue(0.1, None, now);
        assert_eq!(
            p.pace_bps(),
            2_500_000,
            "a queue the steer leaves standing keeps the bursts"
        );
        p.set_goodput_bps(Some(900_000), now + 0.1);
        p.set_path_queue(0.1, None, now + 0.1);
        assert_eq!(
            p.pace_bps(),
            1_000_000,
            "one whose wire cut in several places is too short for them"
        );
        p.set_path_queue(0.1, None, now + 0.2 + PATH_HOLD_LOSS_S);
        assert_eq!(p.pace_bps(), 2_500_000, "until that cut is past");
    }

    #[test]
    fn a_hold_ends_after_its_longest_and_waits_for_the_queue_to_clear() {
        let mut now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_steered_bps(Some(1_000_000), now);
        p.set_path_queue(0.3, None, now);
        while now < 10.0 + PATH_HOLD_MAX_S - 0.1 {
            now += 0.1;
            p.set_path_queue(0.3, None, now);
            assert_eq!(p.pace_bps(), 1_000_000);
        }
        now += 0.2;
        p.set_path_queue(0.3, None, now);
        assert_eq!(
            p.pace_bps(),
            2_500_000,
            "a queue past the longest hold is let go"
        );
        p.set_path_queue(0.3, None, now + 1.0);
        assert_eq!(p.pace_bps(), 2_500_000, "and held no more while it stands");
        p.set_path_queue(0.0, None, now + 2.0);
        p.set_path_queue(0.3, None, now + 3.0);
        assert_eq!(
            p.pace_bps(),
            1_000_000,
            "a queue that cleared may hold again"
        );
    }

    #[test]
    fn a_brake_within_a_hold_keeps_its_pace_when_the_hold_ends() {
        let start = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, start);
        let now = start + GOODPUT_WARMUP_S + 1.0;
        p.set_steered_bps(Some(1_000_000), now);
        p.set_path_queue(0.3, None, now);
        p.set_goodput_bps(Some(600_000), now);
        p.on_overflow(now);
        let braked = p.pace_bps();
        assert!(
            braked < 1_000_000,
            "the brake goes under the held pace: {braked}"
        );
        p.set_path_queue(0.0, None, now + 0.5);
        assert_eq!(
            p.pace_bps(),
            braked,
            "and the hold ending gives back nothing the brake took"
        );
    }

    #[test]
    fn a_keyframe_leaves_whole_though_what_follows_it_overflows() {
        // A 100 kbit/s target whose encoder makes 17 KB keyframes and 14 KB deltas 30 times a
        // second: a keyframe takes over half a second to leave, and the frames behind it fill
        // the budget sooner, as does the keyframe the peer asks for every third of a second.
        // After `KEY_CUT_S` of that the one leaving goes out whole, and the next is asked for once
        // it has.
        let mut now = 10.0;
        let mut p = Pacer::new(100_000, now);
        p.set_steered_bps(Some(100_000), now);
        let (mut tag, mut whole, mut key) = (0u16, 0, true);
        let mut ends = Vec::new();
        for frame in 1..=300 {
            key |= frame % 10 == 0;
            let packets: u16 = if key { 15 } else { 12 };
            if key {
                let end = tag.wrapping_add(packets);
                p.note_keyframe(usize::from(packets) * 1200, true, now);
                p.frame_end_with_keyframe(end, true);
                ends.push(end);
            }
            key = false;
            for _ in 0..packets {
                tag = tag.wrapping_add(1);
                if matches!(
                    p.send(packet(), Class::Video, Some(tag), now),
                    Verdict::Overflow { .. }
                ) {
                    p.resolve_overflow(false, now);
                }
            }
            for _ in 0..33 {
                now += 0.001;
                p.drain(now, &mut Vec::new());
            }
            for event in p.take_events() {
                match event {
                    PacerEvent::KeyframeRequest => key = true,
                    PacerEvent::FrameLeft { tag, .. } => {
                        whole += usize::from(ends.contains(&tag));
                    }
                    PacerEvent::Dropped(_) => {}
                }
            }
        }
        assert!(whole >= 10, "{whole} of {} left whole", ends.len());
    }

    #[test]
    fn an_unsteered_target_is_never_held() {
        let now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        let open = p.pace_bps();
        p.set_path_queue(0.3, None, now);
        assert_eq!(
            p.pace_bps(),
            open,
            "with congestion control off nothing drains the queue"
        );
        p.set_steered_bps(Some(1_000_000), now);
        p.set_path_queue(0.3, None, now + 0.1);
        assert_eq!(p.pace_bps(), 1_000_000);
        p.set_steered_bps(None, now + 0.2);
        assert_eq!(p.pace_bps(), open, "and turning it off ends a hold");
    }

    /// Offer `video_bps` of video in 1200-byte packets and `audio_bps` of audio in 160-byte ones,
    /// each numbered for transport-wide feedback, from `from` to `to`, draining every
    /// millisecond, as a peer's media task does.
    fn stream(p: &mut Pacer, from: f64, to: f64, video_bps: f64, audio_bps: f64) {
        stream_with_data(p, from, to, video_bps, audio_bps, 0.0);
    }

    /// `stream`, with `data_bps` of data-channel packets beside it, which nothing numbers.
    fn stream_with_data(
        p: &mut Pacer,
        from: f64,
        to: f64,
        video_bps: f64,
        audio_bps: f64,
        data_bps: f64,
    ) {
        let (mut video, mut audio, mut data) = (0.0, 0.0, 0.0);
        let mut seq = (from * 1000.0) as u16;
        let mut out = Vec::new();
        let mut now = from;
        while now < to {
            video += video_bps / 8.0 * 0.001;
            audio += audio_bps / 8.0 * 0.001;
            data += data_bps / 8.0 * 0.001;
            while video >= 1200.0 {
                video -= 1200.0;
                seq = seq.wrapping_add(1);
                p.send(packet(), Class::Video, Some(seq), now);
            }
            while audio >= 160.0 {
                audio -= 160.0;
                seq = seq.wrapping_add(1);
                p.send(Bytes::from(vec![0u8; 160]), Class::AUDIO, Some(seq), now);
            }
            while data >= 1200.0 {
                data -= 1200.0;
                p.send(packet(), Class::Data, None, now);
            }
            p.drain(now, &mut out);
            out.clear();
            now += 0.001;
        }
    }

    /// A pacer following its path, which a queue showed delivering `delivered` while 8 Mbit/s of
    /// video and 128 kbit/s of audio left it; the time after.
    fn following(delivered: f64) -> (Pacer, f64) {
        let mut now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_follows_path(true, now);
        stream(&mut p, now, now + 1.0, 8e6, 128e3);
        now += 1.0;
        p.set_path_queue(0.3, Some(delivered), now);
        (p, now)
    }

    #[test]
    fn a_page_beside_the_owner_is_paced_at_what_its_path_delivers() {
        let now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_follows_path(true, now);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "until a queue shows its path narrower, at the target's multiple"
        );
        let (mut p, now) = following(2_600_000.0);
        let path = 2_600_000.0 - 128_000.0;
        let near = |pace: u64, want: f64| (pace as f64 - want).abs() < 0.02 * want;
        assert!(
            near(p.pace_bps(), 0.7 * path),
            "what the path delivered less the audio beside it, and less again by what drains \
             0.3 s of queue in FOLLOW_DRAIN_S: {}",
            p.pace_bps()
        );
        p.set_path_queue(0.1, Some(2_600_000.0), now + 0.1);
        assert!(near(p.pace_bps(), 0.9 * path), "{}", p.pace_bps());
        p.set_path_queue(0.9, Some(2_600_000.0), now + 0.2);
        assert!(
            near(p.pace_bps(), FOLLOW_DRAIN_FLOOR * path),
            "no lower than the floor: {}",
            p.pace_bps()
        );
        p.set_path_queue(0.0, None, now + 0.3);
        assert!(
            near(p.pace_bps(), path),
            "the queue drained, at the path's rate: {}",
            p.pace_bps()
        );
        p.set_encoder_bps(6_000_000, now + 0.4);
        assert!(
            near(p.pace_bps(), path),
            "which a new target only clamps: {}",
            p.pace_bps()
        );
    }

    #[test]
    fn a_data_channel_transfer_does_not_read_as_a_narrow_path() {
        let mut now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        p.set_follows_path(true, now);
        stream_with_data(&mut p, now, now + 1.0, 2e6, 128e3, 6e6);
        now += 1.0;
        p.set_path_queue(0.05, Some(2_150_000.0), now);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "feedback acknowledges none of the channel's packets, so they are not what the path \
             fell short of"
        );
    }

    #[test]
    fn a_path_not_shown_narrower_than_the_stream_keeps_the_targets_multiple() {
        let (p, _) = following(7_900_000.0);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "a queue the path stood while delivering what left here: a longer way, not a narrower one"
        );
        let mut now = 10.0;
        let mut p = Pacer::new(ENCODER_BPS, now);
        stream(&mut p, now, now + 1.0, 8e6, 128e3);
        now += 1.0;
        p.set_path_queue(0.3, Some(2_600_000.0), now);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "the owner, or a page alone, is not paced at its path"
        );
    }

    /// Queue one video packet behind no credit at `now`, as a pace short of the stream holds it.
    fn hold_back(p: &mut Pacer, now: f64) {
        p.set_credit(0.0, now);
        p.send(packet(), Class::Video, None, now);
    }

    #[test]
    fn a_followed_pace_rises_only_while_it_holds_video_back_with_no_queue_standing() {
        let (mut p, mut now) = following(2_600_000.0);
        p.set_path_queue(0.0, None, now);
        let path = p.pace_bps();
        p.maybe_recover_pace(now + 0.5);
        assert_eq!(p.pace_bps(), path, "holding nothing back shows no room");
        now += 0.5;
        hold_back(&mut p, now);
        p.maybe_recover_pace(now + 0.3);
        now += 0.3;
        assert!(
            p.pace_bps() > path,
            "holding video back with no queue standing: {} > {path}",
            p.pace_bps()
        );
        p.set_path_queue(0.2, Some(2_600_000.0), now);
        let drained = p.pace_bps();
        assert!(drained < path, "a queue drains: {drained}");
        hold_back(&mut p, now);
        p.maybe_recover_pace(now + 0.3);
        now += 0.3;
        assert_eq!(p.pace_bps(), drained, "and holds the pace while it stands");
        p.set_path_queue(0.0, None, now);
        assert!(p.pace_bps() >= path);
        for _ in 0..60 {
            hold_back(&mut p, now);
            now += 0.3;
        }
        p.maybe_recover_pace(now);
        assert_eq!(p.pace_bps(), 20_000_000, "risen to its ceiling");
        p.set_path_queue(0.3, Some(19_000_000.0), now);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "where it forgot the path's rate: a queue that does not show it narrower leaves it"
        );
    }

    /// What a path that queues little delivered bounds the pace, short of the target.
    #[test]
    fn a_bound_holds_the_pace_to_what_the_path_carries() {
        let mut p = Pacer::new(40_000_000, 10.0);
        p.set_steered_bps(Some(15_400_000), 10.0);
        assert_eq!(p.pace_bps(), 38_500_000);
        p.set_pace_bound(Some(18_100_000), 11.0);
        assert_eq!(p.pace_bps(), 18_100_000);
        p.set_steered_bps(Some(20_000_000), 12.0);
        assert_eq!(p.pace_bps(), 20_000_000, "the target goes first");
        p.set_pace_bound(None, 13.0);
        assert_eq!(p.pace_bps(), 50_000_000);
    }

    #[test]
    fn a_raised_target_paces_whole_after_a_brake() {
        let mut p = Pacer::new(100_000, 0.0);
        p.set_steered_bps(Some(1_000_000), 0.0);
        p.set_goodput_bps(Some(400_000), 9.9);
        p.overflow_now(10.0);
        let braked = p.pace_bps();
        assert!(braked < 2_500_000, "braked to {braked}");
        p.set_encoder_bps(16_000_000, 10.1);
        p.set_steered_bps(Some(4_000_000), 10.1);
        assert_eq!(p.pace_bps(), braked, "a steered target keeps the brake");
        p.raise_steered_bps(4_000_000, 10.1);
        assert_eq!(p.pace_bps(), 10_000_000);
    }

    /// Frames sent at a target that climbs as on a path trains of padding read as widened, a
    /// factor of four and then two a second, to a pacer braked while the path was narrow: with the
    /// brake kept, they wait behind a pace that recovers by a quarter a second and overflow the
    /// queue, a key frame each time.
    #[test]
    fn a_widened_path_takes_back_the_brake_its_target_would_outrun() {
        let climb = |widened: bool| {
            let mut now = 10.0;
            let mut p = Pacer::new(8_000_000, 0.0);
            p.set_steered_bps(Some(600_000), 0.0);
            p.force_braked(800_000, now);
            if widened {
                p.path_widened(now);
                assert_eq!(p.pace_bps(), 1_500_000, "the target's own pace");
            }
            let mut out = Vec::new();
            for target in [2_400_000, 4_800_000, 8_000_000] {
                p.set_steered_bps(Some(target), now);
                for _ in 0..60 {
                    for _ in 0..target / 60 / 8 / 1200 {
                        p.send(packet(), Class::Video, None, now);
                    }
                    if p.gop_dead {
                        p.note_keyframe(20_000, false, now);
                    }
                    for _ in 0..16 {
                        now += 1.0 / 960.0;
                        p.drain(now, &mut out);
                    }
                }
            }
            p.stats().gop_resets
        };
        assert_eq!(climb(true), 0);
        let kept = climb(false);
        assert!(kept > 1, "{kept} resets behind the brake");
    }

    #[test]
    fn the_last_bursts_delivery_outlives_the_link_estimate() {
        let mut p = Pacer::new(8_000_000, 0.0);
        assert_eq!(p.burst_bps(), None);
        p.set_link_bps(Some(90e6), 1.0);
        p.set_link_bps(None, 60.0);
        p.maybe_recover_pace(60.0);
        assert_eq!((p.room_bps(60.0), p.burst_bps()), (None, Some(90e6)));
        p.set_link_bps(Some(0.0), 61.0);
        assert_eq!(p.burst_bps(), None, "a lossy wire shows no room");
    }

    #[test]
    fn a_burst_or_a_stall_read_under_a_queue_does_not_misread_the_path() {
        let (mut p, mut now) = following(2_600_000.0);
        p.set_path_queue(0.0, None, now);
        let path = p.pace_bps() as f64;
        let near = |pace: u64, want: f64| (pace as f64 - want).abs() < 0.02 * path;
        stream(&mut p, now, now + 1.0, 2.4e6, 128e3);
        now += 1.0;
        p.set_path_queue(0.25, Some(40_000_000.0), now);
        assert!(
            near(p.pace_bps(), 0.75 * path),
            "a burst released after a stall reads faster than the path, and raises its rate no \
             higher than what left here: {} of {path}",
            p.pace_bps()
        );
        p.set_path_queue(0.0, None, now + 0.1);
        stream(&mut p, now, now + 1.5, 2.4e6, 128e3);
        now += 1.5;
        p.set_path_queue(0.2, Some(2_600_000.0), now);
        p.set_path_queue(0.25, Some(1_000_000.0), now + 0.1);
        assert!(
            near(p.pace_bps(), 0.75 * path),
            "a stall inside one feedback reads slower, and the most the last second read stands: {}",
            p.pace_bps()
        );
        let until = now + 0.1 + FOLLOW_RATE_WINDOW_S + 0.2;
        now += 0.1;
        while now < until {
            stream(&mut p, now, now + 0.1, 2.4e6, 128e3);
            now += 0.1;
            p.set_path_queue(0.25, Some(1_000_000.0), now);
        }
        assert!(
            near(p.pace_bps(), 0.75 * (1_000_000.0 - 128_000.0)),
            "a path read narrower through a whole window is: {}",
            p.pace_bps()
        );
    }

    #[test]
    fn a_drain_past_the_longest_hold_paces_at_the_path_until_the_queue_clears() {
        let (mut p, mut now) = following(2_600_000.0);
        let start = now;
        while now < start + PATH_HOLD_MAX_S - 0.1 {
            now += 0.1;
            p.set_path_queue(0.3, Some(2_600_000.0), now);
        }
        let drained = p.pace_bps();
        now += 0.2;
        p.set_path_queue(0.3, Some(2_600_000.0), now);
        assert!(
            p.pace_bps() > drained,
            "a queue standing past the longest hold is not this stream's to drain"
        );
        p.set_path_queue(0.0, None, now + 1.0);
        p.set_path_queue(0.3, Some(2_600_000.0), now + 2.0);
        assert_eq!(p.pace_bps(), drained, "one standing anew is");
    }

    #[test]
    fn leaving_the_owners_side_gives_the_targets_multiple_back() {
        let (mut p, now) = following(2_600_000.0);
        assert!(p.pace_bps() < 20_000_000);
        p.set_follows_path(false, now);
        assert_eq!(p.pace_bps(), 20_000_000);
        let (mut p, now) = following(2_600_000.0);
        p.force_braked(1_000_000, now);
        p.set_follows_path(false, now);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "a brake taken beside the owner included"
        );
        p.set_path_queue(0.3, Some(2_600_000.0), now + 0.1);
        assert_eq!(p.pace_bps(), 20_000_000);
        p.set_follows_path(true, now + 0.2);
        assert_eq!(
            p.pace_bps(),
            20_000_000,
            "and back beside it, the path's rate is read anew"
        );
    }

    fn drain_events(p: &mut Pacer) -> Vec<PacerEvent> {
        p.take_events()
    }

    #[test]
    fn brake_contracts() {
        let floor = (AIMD_FLOOR_FACTOR * ENCODER_BPS as f64) as u64;
        let mut now = 100.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        assert_eq!(pacer.pace_bps(), (PACE_FACTOR * ENCODER_BPS as f64) as u64);
        pacer.overflow_now(now);
        assert_eq!(
            pacer.pace_bps(),
            (PACE_FACTOR * ENCODER_BPS as f64) as u64,
            "no estimate, no move"
        );
        now += GOODPUT_WARMUP_S + 1.0;
        pacer.set_goodput_bps(Some(374_857), now);
        pacer.overflow_now(now);
        assert_eq!(
            pacer.pace_bps(),
            floor,
            "a fresh cratered estimate brakes to the depth floor"
        );
        now += 0.5;
        pacer.maybe_recover_pace(now);
        let grown = pacer.pace_bps();
        assert!(grown > floor, "recovery climbs");
        pacer.overflow_now(now);
        assert_eq!(
            pacer.pace_bps(),
            grown,
            "an overflow inside the hold does not re-brake"
        );
        now += BRAKE_HOLD_S + GOODPUT_MAX_AGE_S + 1.0;
        pacer.overflow_now(now);
        assert_eq!(
            pacer.pace_bps(),
            grown,
            "a stale estimate does not size a brake"
        );
        for _ in 0..10 {
            now += 0.3;
            pacer.maybe_recover_pace(now);
            pacer.mark_gop_alive();
            pacer.reset_for_test(now);
        }
        assert!(
            pacer.pace_bps() > 2 * floor,
            "the pace outgrows reset churn: {}",
            pacer.pace_bps()
        );
        assert!(pacer.stats().gop_resets >= 10);
        pacer.set_goodput_bps(Some(4_000_000), now);
        let before = pacer.pace_bps();
        pacer.overflow_now(now);
        assert!(pacer.pace_bps() == 4_000_000 - 500_000 && pacer.pace_bps() < before);
        assert!(now < pacer.brake_hold_until() && pacer.brake_hold_until() <= now + BRAKE_HOLD_S);
    }

    /// Hand the pacer a frame of `size` bytes on a full bucket; how many packets went at once.
    fn frame(pacer: &mut Pacer, size: usize, now: f64) -> usize {
        pacer.set_credit(pacer.burst_bytes(), now);
        let mut sent = 0;
        for _ in 0..size / 1200 {
            if pacer.send(packet(), Class::Video, None, now) == Verdict::SendNow {
                sent += 1;
            }
        }
        sent
    }

    /// Drain the queue by advancing the clock a millisecond at a time; the milliseconds it took.
    fn drain(pacer: &mut Pacer, now: &mut f64) -> f64 {
        let start = *now;
        let mut out = Vec::new();
        while pacer.bytes_queued() > 0 && *now - start < 2.0 {
            *now += 0.001;
            pacer.drain(*now, &mut out);
        }
        ((*now - start) * 1000.0).round()
    }

    fn steady(pacer: &mut Pacer, bps: f64, clear: bool, now: f64) {
        if clear {
            pacer.set_link_bps(Some(0.0), now);
        }
        for _ in 0..LINK_SAMPLES {
            pacer.set_link_bps(Some(bps), now);
        }
    }

    #[test]
    fn a_steered_target_paces_without_shrinking_the_configured_queue() {
        let now = 10.0;
        let configured = 16_000_000;
        let steered = 500_000;
        let configured_pace = (PACE_FACTOR * configured as f64) as u64;
        let steered_pace = (PACE_FACTOR * steered as f64) as u64;
        let configured_burst = configured_pace as f64 / 8.0 * DEBT_WINDOW_S;
        let steered_burst = (steered_pace as f64 / 8.0 * DEBT_WINDOW_S).max(BURST_FLOOR_BYTES);
        let configured_cap = (configured_pace as f64 / 8.0 * CAP_MIN_MS / 1000.0) as usize;
        let mut pacer = Pacer::new(configured, now);
        let reference = Pacer::new(configured, now);

        pacer.set_steered_bps(Some(steered), now);
        assert_eq!(pacer.pace_bps(), steered_pace);
        assert_eq!(pacer.burst_bytes(), steered_burst);
        assert_eq!(pacer.video_cap(), configured_cap);
        pacer.set_credit(steered_burst, now);
        assert_eq!(pacer.burst_bytes(), steered_burst);
        assert_eq!(
            pacer.send(packet(), Class::Video, Some(1), now),
            Verdict::SendNow,
            "steered credit remains available at the lower pace"
        );
        assert_eq!(reference.pace_bps(), configured_pace);
        let remaining_credit = steered_burst - 1200.0;

        for _ in 0..64 {
            pacer.maybe_recover_pace(now + 4.0);
        }
        assert_eq!(pacer.pace_bps(), steered_pace);
        assert_eq!(pacer.burst_bytes(), steered_burst);
        assert!((pacer.credit - remaining_credit).abs() < 1e-6);

        pacer.set_steered_bps(None, now);
        assert_eq!(pacer.pace_bps(), configured_pace);
        assert_eq!(pacer.burst_bytes(), configured_burst);
        assert_eq!(pacer.video_cap(), configured_cap);
    }

    #[test]
    fn steered_headroom_widens_the_burst_against_the_steered_target() {
        let now = 10.0;
        let configured = 16_000_000;
        let steered = 500_000;
        let steered_pace = (PACE_FACTOR * steered as f64) as u64;
        let steered_burst = steered_pace as f64 / 8.0 * BURST_WINDOW_S;
        let mut pacer = Pacer::new(configured, now);

        pacer.set_steered_bps(Some(steered), now);
        steady(&mut pacer, 100_000_000.0, true, now);
        assert_eq!(pacer.pace_bps(), steered_pace);
        assert_eq!(pacer.burst_bytes(), steered_burst);
        assert_eq!(
            pacer.room_bps(now),
            Some(CLEANUP_PACE_SHARE * steered_pace as f64)
        );
        pacer.set_credit(steered_burst, now);
        pacer.send(packet(), Class::Video, None, now);
        assert_eq!(pacer.burst_bytes(), steered_burst);

        steady(&mut pacer, 700_000.0, true, now);
        assert_eq!(pacer.burst_bytes(), BURST_FLOOR_BYTES);
        steady(&mut pacer, 100_000_000.0, false, now);
        assert_eq!(
            pacer.burst_bytes(),
            steered_burst,
            "headroom returns against the steered demand rather than the configured rate"
        );

        pacer.set_steered_bps(None, now);
        assert_eq!(pacer.burst_bytes(), MAX_BURST_BYTES);
    }

    #[test]
    fn steered_overflow_recovery_and_forced_idr_keep_the_configured_floors() {
        let mut now = 10.0;
        let configured = 16_000_000;
        let steered = 500_000;
        let steered_pace = (PACE_FACTOR * steered as f64) as u64;
        let configured_cap =
            ((PACE_FACTOR * configured as f64) / 8.0 * CAP_MIN_MS / 1000.0) as usize;
        let mut pacer = Pacer::new(configured, now);
        for size in [100_000, 120_000, 80_000, 50_000] {
            pacer.note_keyframe(size, true, now);
        }
        assert_eq!(pacer.snapshot().idr_floor_bytes, 264_000);
        pacer.note_keyframe(60_000, true, now);
        pacer.note_keyframe(70_000, true, now);
        assert_eq!(
            pacer.snapshot().idr_floor_bytes,
            176_000,
            "the natural-keyframe window retains its four most recent sizes"
        );
        pacer.set_frame_floor(160_000);
        pacer.set_steered_bps(Some(steered), now);
        assert_eq!(pacer.video_cap(), configured_cap);
        assert!(
            pacer.video_cap() > (steered_pace as f64 / 8.0 * CAP_MIN_MS / 1000.0) as usize,
            "the configured budget stays out of the low-rate purge regime"
        );

        pacer.set_credit(0.0, now);
        let queued_packets = configured_cap / 1200;
        for tag in 0..queued_packets as u16 {
            let verdict = pacer.send(packet(), Class::Video, Some(tag), now);
            assert_eq!(verdict, Verdict::Queued);
        }
        now += GOODPUT_WARMUP_S + 1.0;
        pacer.set_goodput_bps(Some(200_000), now);
        let verdict = pacer.send(packet(), Class::Video, Some(queued_packets as u16), now);
        assert_eq!(verdict, Verdict::Overflow { first_tag: Some(0) });
        pacer.resolve_overflow(false, now);
        assert!(pacer.pace_bps() < steered_pace);
        assert_eq!(pacer.video_cap(), configured_cap);
        assert_eq!(pacer.stats().gop_resets, 1);

        now += BRAKE_HOLD_S;
        pacer.note_keyframe(190_000, false, now);
        assert!(!pacer.gop_dead());
        let forced_floor = (190_000.0 * IDR_FLOOR_FACTOR) as usize;
        assert_eq!(pacer.snapshot().idr_floor_bytes, forced_floor);
        assert_eq!(pacer.video_cap(), configured_cap);
        pacer.set_credit(0.0, now);
        for tag in 501..660u16 {
            let verdict = pacer.send(packet(), Class::Video, Some(tag), now);
            assert_eq!(verdict, Verdict::Queued, "forced IDR packet {tag}");
        }
        now += 4.0;
        pacer.maybe_recover_pace(now);
        assert!(pacer.pace_bps() > MIN_PACE_BPS);
        assert!(pacer.pace_bps() < steered_pace);
        assert!(pacer.burst_bytes() >= steered_pace as f64 / 8.0 * DEBT_WINDOW_S);

        assert_eq!(pacer.snapshot().idr_floor_bytes, forced_floor);
        pacer.set_steered_bps(None, now);
        assert_eq!(pacer.pace_bps(), (PACE_FACTOR * configured as f64) as u64);
        assert_eq!(pacer.snapshot().idr_floor_bytes, forced_floor);
    }

    #[test]
    fn burst_contracts() {
        let mut now = 50.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        let sent = frame(&mut pacer, 20_400, now);
        assert_eq!((sent, pacer.bytes_queued()), (10, 7 * 1200));
        drain(&mut pacer, &mut now);
        steady(&mut pacer, 5_500_000.0, true, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        steady(&mut pacer, 15_000_000.0, true, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        steady(&mut pacer, 16_000_000.0, true, now);
        assert_eq!(pacer.burst_bytes(), 20_000.0);
        steady(&mut pacer, 40_000_000.0, true, now);
        assert_eq!(pacer.burst_bytes(), 50_000.0);
        steady(&mut pacer, 1e9, true, now);
        assert_eq!(pacer.burst_bytes(), MAX_BURST_BYTES);
        let sent = frame(&mut pacer, 20_400, now);
        assert!(
            sent == 17 && pacer.bytes_queued() == 0,
            "a 20 KB frame leaves within its own sends"
        );
        let sent = frame(&mut pacer, 100_800, now);
        assert!(
            (52..=56).contains(&sent) && pacer.bytes_queued() > 0,
            "{sent}"
        );
        let ms = drain(&mut pacer, &mut now);
        assert!(
            pacer.bytes_queued() == 0 && (8.0..=60.0).contains(&ms),
            "{ms}"
        );

        steady(&mut pacer, 13_000_000.0, false, now);
        assert_eq!(pacer.burst_bytes(), 16_250.0);
        steady(&mut pacer, 11_000_000.0, false, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        steady(&mut pacer, 13_000_000.0, false, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        steady(&mut pacer, 40_000_000.0, true, now);
        pacer.set_link_bps(Some(11_000_000.0), now);
        assert_eq!(pacer.burst_bytes(), 13_750.0);
        for _ in 0..2 {
            pacer.set_link_bps(Some(11_000_000.0), now);
        }
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        steady(&mut pacer, 40_000_000.0, true, now);
        pacer.set_link_bps(Some(7_000_000.0), now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        pacer.set_link_bps(Some(1e9), now);
        pacer.set_link_bps(Some(0.0), now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);
        pacer.set_link_bps(None, now);
        assert_eq!(pacer.burst_bytes(), NARROW_8M);

        pacer.set_link_bps(Some(1e9), now);
        now += LINK_MAX_AGE_S + 0.1;
        pacer.maybe_recover_pace(now);
        assert_eq!(
            pacer.burst_bytes(),
            NARROW_8M,
            "an estimate older than its age"
        );

        pacer.set_link_bps(Some(1e9), now);
        pacer.force_braked(10_000_000, now);
        assert_eq!(pacer.burst_bytes(), 10_000_000.0 / 8.0 * 0.005);

        let mut slow = Pacer::new(1_000_000, now);
        slow.set_link_bps(Some(1e9), now);
        assert_eq!(slow.burst_bytes(), 2.5 * 1_000_000.0 / 8.0 * 0.040);
    }

    #[test]
    fn feedback_steers_the_burst_budget_through_twcc() {
        use crate::rtp::rtcp::pack_twcc_fci;
        use crate::rtp::twcc::TwccSender;
        let now = 10.0;
        let mut fed = Pacer::new(ENCODER_BPS, now);
        for (gap_ms, lost, cap) in [
            (0.0, false, MAX_BURST_BYTES),
            (1.75, false, NARROW_8M),
            (0.0, false, MAX_BURST_BYTES),
            (0.0, true, NARROW_8M),
        ] {
            let mut tr = TwccSender::new(now);
            for i in 0..10u16 {
                tr.seed_sent(i, 1200, now + f64::from(i) * 50e-6);
            }
            let times: Vec<Option<f64>> = (0..10)
                .map(|i| {
                    if lost && i == 5 {
                        None
                    } else {
                        Some(100.0 + f64::from(i) * gap_ms)
                    }
                })
                .collect();
            let steer = tr
                .process_feedback(&pack_twcc_fci(0, &times, 0), now, fed.burst_probe_bytes())
                .unwrap();
            fed.set_goodput_bps(steer.goodput_bps, now);
            fed.set_link_bps(steer.link_bps, now);
            assert_eq!(fed.burst_bytes(), cap, "gap {gap_ms} lost {lost}");
        }
    }

    #[test]
    fn queue_abandonment() {
        let now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        let count = pacer.video_cap() / 1000 + 1;
        let mut accepted = Vec::new();
        for i in 0..count {
            let v = pacer.send(
                Bytes::from(vec![0u8; 1000]),
                Class::Video,
                Some(i as u16),
                now,
            );
            accepted.push(v);
        }
        let dropped: Vec<u16> = drain_events(&mut pacer)
            .into_iter()
            .filter_map(|e| match e {
                PacerEvent::Dropped(t) => Some(t),
                _ => None,
            })
            .collect();
        let mut sorted = dropped;
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            (0..count as u16).collect::<Vec<_>>(),
            "every packet the abandonment dropped is reported"
        );
        assert!(accepted[..count - 1].iter().all(|v| *v == Verdict::Queued));
        assert_eq!(
            accepted[count - 1],
            Verdict::Overflow { first_tag: Some(0) }
        );
        pacer.resolve_overflow(false, now);
        let events = drain_events(&mut pacer);
        assert_eq!(events, vec![PacerEvent::KeyframeRequest]);
        assert!(
            pacer.video_queue_len() == 0 && pacer.video_bytes() == 0 && pacer.bytes_queued() == 0
        );
        assert!(pacer.gop_dead() && pacer.stats().video_dropped == count as u64);
        assert_eq!(
            pacer.send(Bytes::from(vec![0u8; 100]), Class::Video, None, now),
            Verdict::Dropped
        );
        assert_eq!(
            pacer.send(Bytes::from(vec![0u8; 100]), Class::Data, None, now),
            Verdict::Queued
        );
        assert_eq!(pacer.data_queue_len(), 1);
        pacer.note_keyframe(20_000, false, now);
        assert!(!pacer.gop_dead());
        assert_eq!(
            pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, now),
            Verdict::Queued
        );
        assert!(pacer.video_queue_len() == 1 && pacer.stats().idr_resurrects == 1);
        pacer.reset_for_test(now);
        assert_eq!(
            pacer.stats().keyreqs,
            2,
            "a reset right after the keyframe landed asks for another"
        );
        pacer.mark_gop_alive();
        pacer.reset_for_test(now);
        assert_eq!(
            pacer.stats().keyreqs,
            2,
            "a reset while that one is outstanding does not"
        );
        pacer.note_keyframe(20_000, false, now);
        pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, now);
        pacer.set_stale_deadline(0.05);
        pacer.age_video_head(1.0);
        let stale = pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, now);
        assert!(matches!(stale, Verdict::Overflow { .. }));
        pacer.resolve_overflow(false, now);
        assert!(
            pacer.video_queue_len() == 0
                && pacer.video_bytes() == 0
                && pacer.gop_dead()
                && pacer.stats().stale_resets == 1
        );

        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        for _ in 0..3 {
            pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, now);
        }
        pacer.wire_failed(None, now);
        assert!(pacer.gop_dead() && pacer.video_queue_len() == 0 && pacer.bytes_queued() == 0);
        assert_eq!(pacer.stats().keyreqs, 1);
    }

    #[test]
    fn an_abandoned_gop_retries_its_keyframe_request_before_the_timeout() {
        let now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.reset_for_test(now);
        assert_eq!(drain_events(&mut pacer), vec![PacerEvent::KeyframeRequest]);

        let dropped = Bytes::from_static(&[0u8; 100]);
        assert_eq!(
            pacer.send(dropped.clone(), Class::Video, None, now + 0.25),
            Verdict::Dropped
        );
        assert_eq!(
            pacer.stats().keyreqs,
            1,
            "the existing throttle still applies"
        );
        assert!(
            drain_events(&mut pacer).is_empty(),
            "the first refusal asks for nothing new"
        );
        let retry_at = now + KEYREQ_MIN_INTERVAL_S;
        assert_eq!(
            pacer.send(dropped.clone(), Class::Video, None, retry_at),
            Verdict::Dropped
        );
        assert_eq!(pacer.stats().keyreqs, 2);
        assert_eq!(pacer.stats().timeout_resurrects, 0);
        assert!(pacer.gop_dead());
        assert_eq!(drain_events(&mut pacer), vec![PacerEvent::KeyframeRequest]);
        assert_eq!(
            pacer.send(dropped, Class::Video, None, retry_at),
            Verdict::Dropped
        );
        assert_eq!(
            pacer.stats().keyreqs,
            2,
            "one refusal cannot repeat the retry"
        );
        assert!(drain_events(&mut pacer).is_empty());

        pacer.note_keyframe(20_000, false, retry_at + 0.02);
        assert!(
            !pacer.gop_dead(),
            "an actual keyframe clears the abandoned GOP"
        );
        assert_eq!(pacer.stats().idr_resurrects, 1);
        assert_eq!(pacer.stats().timeout_resurrects, 0);
    }

    #[test]
    fn a_receiver_keyframe_retires_only_its_unsent_video_once() {
        let now = 5.0;
        let mut ordinary = Pacer::new(ENCODER_BPS, now);
        ordinary.set_credit(0.0, now);
        ordinary.send(Bytes::from(vec![0u8; 1000]), Class::Video, Some(99), now);
        ordinary.expect_keyframe(now);
        assert!(!ordinary.gop_dead(), "an ordinary PLI keeps stock behavior");
        assert_eq!(ordinary.bytes_queued(), 1000);
        assert!(ordinary.events.is_empty());

        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        pacer.force_braked(MIN_PACE_BPS, now);
        pacer.last_pace_update_at = now;
        for tag in 0..3 {
            assert_eq!(
                pacer.send(Bytes::from(vec![0u8; 10_000]), Class::Video, Some(tag), now,),
                Verdict::Queued
            );
        }
        assert_eq!(
            pacer.send(Bytes::from(vec![1u8; 500]), Class::Data, None, now),
            Verdict::Queued
        );

        pacer.expect_keyframe(now);
        assert!(pacer.gop_dead());
        assert_eq!(pacer.video_queue_len(), 0);
        assert_eq!(pacer.data_queue_len(), 1);
        assert_eq!(pacer.bytes_queued(), 500);
        assert_eq!(pacer.stats().gop_resets, 1);
        assert_eq!(
            pacer.stats().keyreqs,
            0,
            "the receiver's request is not duplicated"
        );
        let dropped: Vec<u16> = drain_events(&mut pacer)
            .into_iter()
            .filter_map(|event| match event {
                PacerEvent::Dropped(tag) => Some(tag),
                _ => None,
            })
            .collect();
        assert_eq!(dropped, vec![0, 1, 2]);
        assert!(pacer.events.is_empty(), "no new native request is queued");

        pacer.expect_keyframe(now);
        assert_eq!(
            pacer.stats().gop_resets,
            1,
            "one recovery cannot retire it twice"
        );
        assert_eq!(
            pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, now + 0.25),
            Verdict::Dropped
        );
        assert_eq!(pacer.stats().keyreqs, 0);
        assert!(pacer.events.is_empty());
        let retry_at = now + KEYREQ_MIN_INTERVAL_S;
        assert_eq!(
            pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, None, retry_at),
            Verdict::Dropped
        );
        assert_eq!(
            pacer.stats().keyreqs,
            1,
            "the bounded 500 ms retry remains available"
        );
        assert_eq!(drain_events(&mut pacer), vec![PacerEvent::KeyframeRequest]);
        pacer.note_keyframe(1000, false, retry_at + 0.01);
        assert!(!pacer.gop_dead());
        assert_eq!(pacer.stats().idr_resurrects, 1);
        assert_eq!(pacer.stats().timeout_resurrects, 0);
        assert_eq!(pacer.data_queue_len(), 1);

        let mut key_waiting = Pacer::new(ENCODER_BPS, now);
        key_waiting.set_credit(0.0, now);
        key_waiting.note_keyframe(1000, false, now);
        key_waiting.frame_end_with_keyframe(90, true);
        assert_eq!(
            key_waiting.send(Bytes::from(vec![0u8; 1000]), Class::Video, Some(90), now),
            Verdict::Queued
        );
        let queued = key_waiting.bytes_queued();
        key_waiting.expect_keyframe(now);
        assert!(!key_waiting.gop_dead(), "the queued IDR remains the answer");
        assert_eq!(key_waiting.stats().gop_resets, 0);
        assert_eq!(
            key_waiting.bytes_queued(),
            queued,
            "no fresh key packet is discarded"
        );
        assert!(key_waiting.events.is_empty());

        let mut write_failed = Pacer::new(ENCODER_BPS, now);
        write_failed.set_credit(0.0, now);
        write_failed.force_braked(MIN_PACE_BPS, now);
        write_failed.last_pace_update_at = now;
        write_failed.send(Bytes::from(vec![0u8; 20_000]), Class::Video, None, now);
        write_failed.expect_keyframe(now);
        assert!(write_failed.receiver_recovery());
        write_failed.wire_failed(None, now);
        assert!(write_failed.gop_dead());
        assert!(
            !write_failed.receiver_recovery(),
            "a socket failure keeps its history-wide abandonment even during PLI recovery"
        );
    }

    #[test]
    fn receiver_retirement_uses_the_same_fresh_goodput_brake() {
        let now = 5.0;
        let mut retired = Pacer::new(ENCODER_BPS, now);
        let mut ordinary = Pacer::new(ENCODER_BPS, now);
        for pacer in [&mut retired, &mut ordinary] {
            pacer.set_credit(0.0, now);
            pacer.set_steered_bps(Some(4_000_000), now);
            pacer.force_braked(1_600_000, now);
            pacer.set_goodput_bps(Some(1_500_000), now + GOODPUT_WARMUP_S);
            pacer.last_pace_update_at = now + GOODPUT_WARMUP_S;
        }
        retired.send(Bytes::from(vec![0u8; 200_000]), Class::Video, Some(7), now);
        ordinary.on_overflow(now + GOODPUT_WARMUP_S);
        let expected = ordinary.snapshot().pace_bps;
        assert!(expected < ordinary.encoder_bps);
        retired.expect_keyframe(now + GOODPUT_WARMUP_S);
        assert_eq!(retired.snapshot().pace_bps, expected);
        let held_at = retired.brake_hold_until;
        let updated_at = retired.last_pace_update_at;
        retired.on_overflow(now + GOODPUT_WARMUP_S + 0.25);
        assert_eq!(
            retired.brake_hold_until, held_at,
            "the existing hold is unchanged"
        );
        assert_eq!(retired.last_pace_update_at, updated_at);

        let mut zero = Pacer::new(ENCODER_BPS, now);
        let zero_pace = zero.pace_bps;
        let zero_updated = zero.last_pace_update_at;
        zero.expect_keyframe(now + GOODPUT_WARMUP_S);
        assert_eq!(zero.pace_bps, zero_pace);
        assert!(!zero.ever_overflowed && zero.brake_hold_until == 0.0);
        assert_eq!(zero.last_pace_update_at, zero_updated);

        let mut no_fresh_estimate = Pacer::new(ENCODER_BPS, now);
        no_fresh_estimate.set_credit(0.0, now);
        no_fresh_estimate.force_braked(MIN_PACE_BPS, now);
        no_fresh_estimate.last_pace_update_at = now;
        no_fresh_estimate.send(Bytes::from(vec![0u8; 10_000]), Class::Video, Some(8), now);
        let before = no_fresh_estimate.pace_bps;
        let before_ever_overflowed = no_fresh_estimate.ever_overflowed;
        no_fresh_estimate.expect_keyframe(now + GOODPUT_MAX_AGE_S + 1.0);
        assert_eq!(no_fresh_estimate.pace_bps, before);
        assert_eq!(no_fresh_estimate.ever_overflowed, before_ever_overflowed);
    }

    #[test]
    fn unanswered_keyframe_retries_still_have_one_bounded_timeout() {
        let now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.reset_for_test(now);
        let packet = Bytes::from_static(&[0u8; 100]);
        let timed_out = now + RESURRECT_TIMEOUT_S;
        assert!(pacer.gop_dead());
        assert_eq!(
            pacer.send(packet.clone(), Class::Video, None, timed_out),
            Verdict::SendNow
        );
        assert_eq!(pacer.stats().timeout_resurrects, 1);
        assert!(!pacer.gop_dead());
        assert_eq!(
            pacer.send(packet, Class::Video, None, timed_out),
            Verdict::SendNow
        );
        assert_eq!(pacer.stats().timeout_resurrects, 1);
    }

    #[test]
    fn the_pacer_hands_a_drop_to_a_sender_that_resyncs() {
        let now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        let count = pacer.video_cap() / 1000 + 1;
        let mut offered = None;
        for i in 0..count {
            if let Verdict::Overflow { first_tag } = pacer.send(
                Bytes::from(vec![0u8; 1000]),
                Class::Video,
                Some(i as u16),
                now,
            ) {
                offered = Some(first_tag);
                pacer.resolve_overflow(true, now);
            }
        }
        assert_eq!(offered, Some(Some(0)));
        assert!(
            pacer.video_queue_len() == 0
                && pacer.stats().keyreqs == 0
                && !pacer.gop_dead()
                && pacer.stats().resyncs == 1
        );
        assert_eq!(
            pacer.send(
                Bytes::from(vec![0u8; 1000]),
                Class::Video,
                Some(count as u16),
                now
            ),
            Verdict::Queued,
            "video flows on"
        );
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        for i in 0..count {
            if let Verdict::Overflow { .. } = pacer.send(
                Bytes::from(vec![0u8; 1000]),
                Class::Video,
                Some(i as u16),
                now,
            ) {
                pacer.resolve_overflow(false, now);
            }
        }
        assert!(pacer.stats().keyreqs == 1 && pacer.gop_dead());
    }

    #[test]
    fn a_transfer_leaves_waiting_video_the_encoders_rate() {
        let mut now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        for _ in 0..1_500 {
            pacer.send(packet(), Class::Data, None, now);
        }
        let mut out = Vec::new();
        let (mut video, mut tag, mut data, mut seconds) = (0.0, 0u16, 0usize, 0.0);
        while seconds < 0.5 {
            video += ENCODER_BPS as f64 / 8.0 * 0.001;
            while video >= 1200.0 {
                video -= 1200.0;
                tag += 1;
                assert_eq!(
                    pacer.send(packet(), Class::Video, Some(tag), now),
                    Verdict::Queued,
                    "{seconds} s in"
                );
            }
            pacer.drain(now, &mut out);
            data += out
                .drain(..)
                .filter(|o| o.class == Class::Data)
                .map(|o| o.data.len())
                .sum::<usize>();
            assert!(pacer.backlog_s() < 0.12, "{} s in", seconds);
            now += 0.001;
            seconds += 0.001;
        }
        assert!(pacer.data_queue_len() > 0, "data waited throughout");
        assert_eq!(pacer.stats().gop_resets, 0);
        let left = data as f64 * 8.0 / seconds;
        let spare = pacer.pace_bps() as f64 - ENCODER_BPS as f64;
        assert!(left > spare * 0.9, "{left} bit/s of the {spare} video left");
    }

    #[test]
    fn data_goes_ahead_of_queued_video_and_audio_ahead_of_both() {
        let mut now = 5.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(0.0, now);
        for tag in 0..3 {
            let verdict = pacer.send(Bytes::from(vec![0u8; 1000]), Class::Video, Some(tag), now);
            assert_eq!(verdict, Verdict::Queued);
        }
        let data = pacer.send(Bytes::from(vec![1u8; 500]), Class::Data, None, now);
        assert_eq!(data, Verdict::Queued);
        let audio = pacer.send(Bytes::from(vec![2u8; 100]), Class::AUDIO, None, now);
        assert_eq!(audio, Verdict::SendNow, "audio bypasses the bucket");
        let mut out = Vec::new();
        now += 0.0002;
        pacer.drain(now, &mut out);
        assert_eq!(
            out[0].class,
            Class::Data,
            "{:?}",
            out.iter().map(|o| o.class).collect::<Vec<_>>()
        );
        while pacer.bytes_queued() > 0 {
            now += 0.001;
            pacer.drain(now, &mut out);
        }
        assert_eq!(
            out.iter().filter_map(|o| o.tag).collect::<Vec<_>>(),
            vec![0, 1, 2],
            "video in order"
        );
        assert!(!pacer.data_blocked() && pacer.data_released());
        pacer.set_credit(0.0, now);
        for _ in 0..3 {
            pacer.send(
                Bytes::from(vec![0u8; DC_HIGH_WATER_BYTES / 2]),
                Class::Data,
                None,
                now,
            );
        }
        assert!(
            pacer.data_blocked() && !pacer.data_released(),
            "reliable traffic is held, never dropped"
        );
    }

    #[test]
    fn a_frame_is_on_the_wire_once_its_last_packet_leaves() {
        let mut now = 20.0;
        let mut pacer = Pacer::new(ENCODER_BPS, now);
        pacer.set_credit(pacer.burst_bytes(), now);
        pacer.frame_end(7);
        for tag in 4..8u16 {
            assert_eq!(
                pacer.send(packet(), Class::Video, Some(tag), now),
                Verdict::SendNow
            );
        }
        assert_eq!(
            drain_events(&mut pacer),
            vec![PacerEvent::FrameLeft { tag: 7, at: now }]
        );
        pacer.set_credit(0.0, now);
        pacer.frame_end(11);
        for tag in [10u16, 11] {
            assert_eq!(
                pacer.send(packet(), Class::Video, Some(tag), now),
                Verdict::Queued
            );
        }
        let mut out = Vec::new();
        let mut left = Vec::new();
        while left.is_empty() && now < 22.0 {
            now += 0.001;
            pacer.drain(now, &mut out);
            left = drain_events(&mut pacer);
        }
        assert_eq!(out.len(), 2);
        assert_eq!(left, vec![PacerEvent::FrameLeft { tag: 11, at: now }]);
        pacer.frame_end(21);
        pacer.drop_tag(Some(21));
        pacer.frame_end(31);
        pacer.send(packet(), Class::Video, Some(31), now);
        pacer.set_credit(0.0, now);
        pacer.send(packet(), Class::Video, Some(32), now);
        let _ = pacer.purge_video();
        let events = drain_events(&mut pacer);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PacerEvent::FrameLeft { .. })),
            "{events:?}"
        );
        assert!(pacer.frame_end_tags().is_empty());
        for tag in 1000..1000 + 3 * FRAME_ENDS_MAX as u16 {
            pacer.frame_end(tag);
        }
        assert_eq!(pacer.frame_end_tags().len(), FRAME_ENDS_MAX);
        assert_eq!(pacer.frame_end_tags()[0], 1000 + 2 * FRAME_ENDS_MAX as u16);
    }

    #[test]
    fn a_path_that_reads_clear_returns_a_braked_pace_to_the_target() {
        let mut p = Pacer::new(50_000_000, 0.0);
        p.set_goodput_bps(Some(900_000), 10.0);
        p.overflow_now(10.0);
        let braked = p.pace_bps();
        assert_eq!(braked, 17_500_000);
        p.set_path_queue(0.0, None, 10.05);
        p.set_path_queue(0.15, None, 10.1);
        p.set_path_queue(0.15, None, 10.5);
        assert_eq!(p.pace_bps(), braked, "a queue stands on the path");
        p.set_path_queue(0.0, None, 10.6);
        p.set_path_queue(0.0, None, 10.8);
        assert_eq!(p.pace_bps(), braked, "clear, but not for long enough");
        p.set_path_queue(0.0, None, 10.9);
        assert_eq!(p.pace_bps(), 50_000_000);
        p.set_steered_bps(Some(1_000_000), 11.0);
        p.set_steered_bps(Some(50_000_000), 12.0);
        p.set_path_queue(0.0, None, 12.1);
        assert_eq!(p.pace_bps(), 50_000_000, "a target back after a stall");
        p.force_braked(30_000_000, 13.0);
        p.set_path_queue(0.0, None, 13.5);
        assert_eq!(
            p.pace_bps(),
            30_000_000,
            "a shallow brake recovers by itself"
        );
    }
}
