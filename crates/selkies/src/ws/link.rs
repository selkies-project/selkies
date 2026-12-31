/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a display learns of its owner's link: the frames stamped as they go to the socket
//! and acknowledged as the page gets them, the round trip and its floor, the backpressure
//! gate that stops a lagging client's delta frames, and the congestion steer that holds a
//! display's encoder to the rate its path carries: a CBR display's target, a CRF display's
//! peak.
//!
//! Every frame handed to a display's owner is stamped (`note_send`); the owner acks the
//! newest frame it has every 50 ms and repeats an unchanged id every second as a heartbeat
//! (`note_ack`), so a client that has nothing new to ack is told apart from one gone silent.
//! An acked id matched to its stamp yields a round trip less the time the client held the id,
//! which feeds the smoothed round trip the stats report, the ten-minute floor the gate
//! forgives and the steer measures a queue from, and the acked history the steer takes its
//! windows from. The floor begins at the round trip of a ping the socket opened with
//! (`seed_floor`), which no video had crossed the path before.
//!
//! The gate (`backpressure_tick`, every `BACKPRESSURE_CHECK_INTERVAL_S`) counts the frames
//! sent after the one the client last acked, and those its relay holds back from a late path
//! (`ws::flight`), sized by the client's measured consumption rate,
//! and shuts when more than `BACKPRESSURE_ALLOWED_DESYNC_MS` of them stand past the path's own
//! round trip: a lagging client stops receiving delta frames, and the lift resumes it on the
//! frame predicting past the ones dropped, else on a key frame. Where congestion control
//! steers the display the queue must stand at two checks in a row before the gate shuts, a
//! moment's hold (a lost segment's retransmission, a radio's pause) releasing within one;
//! otherwise the first check shuts it while the client's acks move on. A path holding the
//! whole stream, or a page gone silent, is waited for up to `PATH_HOLD_MAX_S`. A client gone
//! silent for `STALLED_CLIENT_TIMEOUT_SECONDS` is a stall; a shut gate whose client's acks no
//! longer move is re-probed on an IDR after `STALLED_CLIENT_REPROBE_SECONDS`, since a gated
//! client is sent nothing to ack. After a lift, a new page, or a reset the key frame the
//! client is sent is waited for to cross and its queue to drain (`key_frame_pending`).
//!
//! The steer (`steer_bitrate_to_link`) reads a queue as the least round trip among a window's
//! acked frames, each less its own crossing time, standing `LINK_QUEUE_MS` (plus half the
//! path's jitter) over the floor, the stream that stood with the relay behind a paced path
//! through two checks counted with it, or as `LINK_RISE_ACKS` round trips each longer than
//! the last; a cut with the least round trip at the floor is taken back at the next acks where
//! the newest is there too (`HeldCut`);
//! a queue that outlasts the cuts it answers, sent well under what the path delivered or under
//! the wall the steer learned of it, is a longer path's or other traffic's and becomes the floor
//! (`settle_path_floor`). Until the floor falls back near where it stood, and after it until the
//! stream carries again what it did before, the steer learns no wall
//! (`CongestionSteer::share_path`). A link that controls its own sending knows sooner what stands
//! on its path (`SocketLink::path_known`): another flow's queue is taken off the round trips at
//! once, and the target is the rate the link holds itself to. The kernel tells of a
//! socket of its own whether a queue stood on the path as the target was cut
//! (`DisplayLink::queued`), and only the rate a queue cut is owed.
//!
//! Once a queue has cut the target, a still screen's trickle tests nothing of the path, so a
//! page that sent `_pad,1` is padded by its relay up to the target while the display's
//! `PathProbe` asks for it (`probe_path`); a tick with no acks and nothing in flight is an idle
//! path, padded the same way. The padding counts in what the display sent and, through a ping
//! behind it, in what its path acked, and is taken back out of the stream's own offer.

use std::collections::VecDeque;

use log::{debug, info, warn};

use crate::ws::client::{PathKnown, RoundTrip};
use crate::ws::host::KeyFrameCause;
use crate::ws::owed::{Answer, Before, OwedRate};
use crate::ws::server::PACED_DEPTH_HOLD_S;
use crate::ws::sounding::{self, SoundPhase, Sounding};
use crate::ws::steer::{
    CongestionSteer, LinkAllowance, LinkProbeTick, PathProbe, RateHold, SteerTick,
    peak_ceiling_kbps,
};
use crate::ws::trains::{PathTrains, TrainTick};
use crate::ws::uplink::FloorHistory;

/// How much stream may stand queued past the path's own round trip before the gate stops a
/// display's delta frames.
pub const BACKPRESSURE_ALLOWED_DESYNC_MS: f64 = 250.0;
/// Acks that moved on no later than this say the path is delivering; acks that stood still
/// longer say it holds the stream a moment.
pub const BACKPRESSURE_ACK_HOLD_S: f64 = 0.1;
/// A capture that produced nothing for this long was a still screen; the gate leaves the
/// stream it resumes unjudged for the grace after.
pub const STILL_SCREEN_GAP_SECONDS: f64 = 1.0;
pub const STILL_RESUME_GRACE_SECONDS: f64 = 1.0;
/// Round trips above this measure a stalled path or an id collision, not the link.
pub const RTT_SAMPLE_SANE_MAX_MS: f64 = 10000.0;
/// How far an ack's hold may run past the time since its frame was sent and still be that
/// send's ack: the client rounds the hold to a millisecond.
pub const ACK_HOLD_SLACK_MS: f64 = 1.0;
/// How often a display logs an ack that names an earlier frame's id.
pub const STALE_ACK_LOG_S: f64 = 60.0;
pub const BACKPRESSURE_CHECK_INTERVAL_S: f64 = 0.5;
/// How long a path may hold a display's whole stream before the gate takes it for a queue.
pub const PATH_HOLD_MAX_S: f64 = 1.5;
/// How far past its floor, beyond half the path's jitter, a round trip stands before the
/// steer reads a queue.
pub const LINK_QUEUE_MS: f64 = 40.0;
/// How long the kernel's round trips to a page count (`DisplayLink::queued`), and how far past the
/// least one they stand where no queue is on the path, in ms.
const KERNEL_RTT_S: f64 = 2.0;
const UNQUEUED_MS: f64 = 20.0;
/// Frames that go unanswered for this many of the path's least round trips, and at least
/// `LINK_UNANSWERED_MIN_S`, with no ack in a tick, are a queue the steer cuts for though no round
/// trip reads it (`DisplayLink::unanswered_s`). The least is a frame's longest train of pieces
/// (`client::PIECE_TRAIN_S`): a frame the writer still cuts is not yet the path's. A page silent
/// past `LINK_SILENT_BOUNDS` of it, or none at all, is no queue, and its target is held.
pub const LINK_UNANSWERED_FLOORS: f64 = 10.0;
pub const LINK_UNANSWERED_MIN_S: f64 = 1.0;
/// A page silent for this many of those bounds while its acks are missing sits on a socket
/// half-open; one behind a queue of seconds can fall silent for a bound when nothing reaches it.
pub const LINK_SILENT_BOUNDS: f64 = 2.0;
/// Acks less than this apart were read at one instant, whatever the path did between them.
pub const LINK_INSTANT_S: f64 = 0.001;
/// Bytes a frame carries for its crossing time to tell what the path carries.
pub const LINK_MEASURE_BYTES: u64 = 4096;
/// How finely one frame's round trip tells its crossing: a page's clock and its ack's hold are
/// off by as much.
const LINK_CROSSING_MS: f64 = 2.0;
/// The most a frame gives of a higher rate the page kept, as a multiple of the rate in force. A
/// hop that lets a burst through hides what it carries for a while, and the steer, which climbs
/// from there, would run into its queue the faster for a larger step.
const LINK_KEPT_STEP: f64 = 2.0;
/// The longest train of padding a socket is written: eight segments, within the window TCP opens
/// again with after an idle moment, past which the rest leaves a round trip later.
pub const TRAIN_MOST: usize = 8 * 1448;
/// How long the largest frame a link has sent is kept for a peak's ceiling, at least
/// (`DisplayLink::largest_frame`).
pub const FRAME_WINDOW_S: f64 = 60.0;
/// The share of what the stream sent that a window delivered at or above which a gated window
/// with nothing acked is taken for the path holding the stream, not for a queue.
pub const LINK_CARRIED_SHARE: f64 = 0.8;
pub const LINK_JITTER_GAIN: f64 = 0.125;
/// Share of the target a stream makes, sent and left out together, that shows it asks for all of
/// it, and how long it must while a queue stands: past the second check in a row.
pub const LINK_ASKS_SHARE: f64 = 0.9;
pub const LINK_ASKS_S: f64 = 1.5 * BACKPRESSURE_CHECK_INTERVAL_S;
/// Acked frames kept for the steer's windows.
pub const LINK_ACK_HISTORY: usize = 64;
/// Consecutive rising round trips that read as a queue building, one more per
/// `LINK_RISE_JITTER_MS` of jitter.
pub const LINK_RISE_ACKS: usize = 4;
pub const LINK_RISE_JITTER_MS: f64 = 3.0;
/// An ack carrying this many times the bytes of any before it in a rising row ends none.
pub const LINK_RISE_LONE: u64 = 4;
/// Seconds without a steer tick after which the next window starts afresh.
pub const LINK_GAP_S: f64 = 2.0 * BACKPRESSURE_CHECK_INTERVAL_S;
/// Windows in a row sent under this share of what the path delivered before a standing round
/// trip becomes the floor.
pub const LINK_PATH_WINDOWS: usize = 3;
pub const LINK_PATH_SENT: f64 = 0.5;
pub const MAX_UINT16_FRAME_ID: i64 = 65535;
pub const FRAME_ID_SUSPICIOUS_GAP_THRESHOLD: i64 = MAX_UINT16_FRAME_ID / 2;
/// A frame unanswered by any ack for this long marks the client stalled.
pub const STALLED_CLIENT_TIMEOUT_SECONDS: f64 = 4.0;
/// How long a gate stays shut with the client's acks standing still before it reopens on an IDR.
pub const STALLED_CLIENT_REPROBE_SECONDS: f64 = 2.0;
/// A socket whose peer takes nothing for this long is dead (`client::SEND_STALL_SECONDS`).
pub const SEND_STALL_SECONDS: f64 = 10.0;
pub const RTT_SMOOTHING_SAMPLES: usize = 20;
pub const SENT_FRAME_TIMESTAMP_HISTORY_SIZE: usize = 1000;

/// A key frame the client was sent and cannot ack before the whole of it crossed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyCrossing {
    pub since: f64,
    pub sent: Option<f64>,
    pub delivered: Option<f64>,
}

/// The drain of the queue a key frame put on the path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyDrain {
    pub since: f64,
    pub excess_ms: f64,
}

/// A desync gate waiting to re-probe its client.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesyncGate {
    pub acked: Option<f64>,
    pub since: f64,
    pub pinged: f64,
    pub delivered: Option<f64>,
}

/// Windows in a row sent under `LINK_PATH_SENT` of what the path delivered while the round
/// trip stood past the floor.
#[derive(Clone, Debug, Default)]
pub struct PathStand {
    pub delivered: f64,
    pub quiet: VecDeque<f64>,
}

/// What a display's owner's link is known to be.
#[derive(Clone, Debug, Default)]
pub struct DisplayLink {
    pub sent_bytes: u64,
    /// Send stamps by frame id, oldest first: `(id, send time, cumulative bytes)`.
    pub sent_timestamps: VecDeque<(u16, f64, u64)>,
    pub last_sent_frame_id: u16,
    pub has_sent_any_frame: bool,
    /// When the owner's page was last heard on its socket, as of the last backpressure tick.
    page_heard_at: Option<f64>,
    /// The first send after the newest ack, cleared by every ack, a repeated one too: how
    /// long the client has said nothing of what it is sent, the stall's clock. Whether a
    /// frame awaits its ack is `awaits_ack`.
    pub unacked_since: Option<f64>,
    /// The newest id the client acked, -1 before any.
    pub acknowledged_frame_id: i64,
    /// When the frame the client last acked was sent.
    pub acked_sent_at: Option<f64>,
    /// When the client's acks last moved on.
    pub acked_at: f64,
    pub rtt_samples: VecDeque<f64>,
    pub smoothed_rtt: f64,
    pub rtt_floors: FloorHistory,
    pub rtt_floor_ms: Option<f64>,
    /// `(time, rtt_ms, cumulative bytes)` of the acked frames.
    pub link_acks: VecDeque<(f64, f64, u64)>,
    /// The bytes sent ahead of the first frame of `link_acks`, which its own are counted from.
    link_acks_from: u64,
    stale_ack_logged_at: f64,
    pub key_crossing: Option<KeyCrossing>,
    pub key_drain: Option<KeyDrain>,
    pub backpressure_enabled: bool,
    pub gate_moved_at: f64,
    pub stall_gated_at: Option<f64>,
    /// Whether the page was taken for stalled since the gate closed: it comes back on a key frame.
    stalled: bool,
    pub desync_gated: Option<DesyncGate>,
    pub resumed_at: f64,
    pub produced_at: f64,
    /// When the capture was last held back for want of room on the path.
    waited_at: f64,
    queue_over_at: Option<f64>,
    queue_over_since: Option<f64>,
    /// The stream that waited with the relay behind a paced path at the last check, in ms of
    /// it, and the least of that over the last two checks: what stood there, not a moment's.
    waiting_ms: f64,
    waiting_stood_ms: f64,
    /// What the relay left out of a paced path over the last two checks, in bits a second.
    left_out_bps: f64,
    /// Since when less than half of the target has gone behind a queue, and the stream made all
    /// of it: the relay left out the rest.
    asks_since: Option<f64>,
    /// The steer before the last cut, where the path's least round trip showed no queue, until acks
    /// tell of the path again, and when such a cut was last taken back.
    held_cut: Option<HeldCut>,
    taken_back_at: Option<f64>,
    /// The steer before a queue cut the target, until the path said whether it carries that rate.
    pub(super) owed: OwedRate,
    /// What the writer's gauge read the path delivering at the last check, in bits a second,
    /// where it paces the path (`GateEffects::paced_bps`).
    paced_bps: Option<f64>,
    /// What the page's link knows of its path (`GateEffects::path_known`).
    path_known: PathKnown,
    /// The kernel's round trips to the page over the last `KERNEL_RTT_S`, with when.
    kernel_rtts: VecDeque<(f64, RoundTrip)>,
    hold_ping: Option<u64>,
    fps_sample: Option<(i64, f64)>,
    measured_client_fps: Option<f64>,
    pub loop_late_ms: f64,
    pub link_tick_at: Option<f64>,
    pub link_tick_sent: Option<u64>,
    pub link_steer: Option<CongestionSteer>,
    pub link_delivered_bps: f64,
    pub link_carried: Option<bool>,
    pub link_jitter_ms: Option<f64>,
    pub link_allowance: Option<LinkAllowance>,
    pub link_path_stand: Option<PathStand>,
    /// The floor a queue other traffic keeps raised the round trip's from, while that queue
    /// stands: the steer learns no wall under it (`CongestionSteer::share_path`).
    pub link_shared_from_ms: Option<f64>,
    /// The bytes of the delta frame being sent, by its id, and of the largest sent over this
    /// `FRAME_WINDOW_S` and the one before, with when this one began (`note_frame`).
    frame_bytes: (u16, u64),
    largest_frames: [u64; 2],
    largest_since: f64,
    /// The bytes of the largest delta frame sent over this `PACED_DEPTH_HOLD_S` and the one
    /// before, with when this one began (`recent_frame`).
    recent_frames: [u64; 2],
    recent_since: f64,
    /// Whether the display's rate is a capped CRF display's peak, as the server last said, and
    /// whether a queue has shown this peak its path since content last filled it
    /// (`probe_path`).
    pub capped: bool,
    pub(super) peak_settled: bool,
    /// The rate congestion control holds the display at, under its target.
    pub link_kbps: Option<f64>,
    /// The rate the page kept, waiting for its opening ping's pong (`seed_floor`), and behind it
    /// for frames that show the path still carries it (`weigh_kept`).
    pub kept_kbps: Option<f64>,
    /// The least round trip those frames are weighed over, once the pong gave it.
    kept_floor_ms: Option<f64>,
    /// The rate they showed goes to the encoder (`take_kept`).
    kept_due: bool,
    pub link_hold: RateHold,
    /// The padding written to the owner (counted in `sent_bytes` too), and its count at the
    /// last steer tick.
    pub pad_bytes: u64,
    pub link_tick_pad: Option<u64>,
    pub link_probe: Option<PathProbe>,
    /// The padding the probe last asked of the owner's relay, in bits per second.
    pub link_padding: f64,
    /// The trains that ask a cut path whether it widened.
    pub link_trains: PathTrains,
    /// The sounding of the path the probe's padding carries (`ws::sounding`).
    pub sounding: Sounding,
    /// What the gate did, as its log lines say it.
    pub gate_counts: GateCounts,
}

/// How many times the gate shut, lifted, and re-probed, by the branch that decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GateCounts {
    pub triggered: u32,
    pub lifted: u32,
    pub reprobed_desync: u32,
    pub stalled: u32,
    pub reprobed_stall: u32,
}

impl GateCounts {
    /// What each count gained since `before`, named as its field: the events of one check,
    /// for the `websockets_gate_events` metric, which outlives the link a page registers.
    pub fn since(&self, before: &GateCounts) -> [(&'static str, u32); 5] {
        [
            ("triggered", self.triggered - before.triggered),
            ("lifted", self.lifted - before.lifted),
            (
                "reprobed_desync",
                self.reprobed_desync - before.reprobed_desync,
            ),
            ("stalled", self.stalled - before.stalled),
            (
                "reprobed_stall",
                self.reprobed_stall - before.reprobed_stall,
            ),
        ]
    }
}

impl DisplayLink {
    /// A fresh link with the gate open.
    pub fn new() -> DisplayLink {
        DisplayLink {
            acknowledged_frame_id: -1,
            backpressure_enabled: true,
            ..Default::default()
        }
    }

    /// Note that the display's client is next sent a key frame it cannot ack before the whole
    /// of it has crossed the path: a gate's lift, a new page, a reset.
    pub fn expect_key_frame(&mut self, now: f64) {
        self.key_crossing = Some(KeyCrossing {
            since: now,
            sent: None,
            delivered: None,
        });
        self.key_drain = None;
    }

    /// Stamp one frame sent to the display's registered client, with the bytes sent through
    /// it for the delivery rate; whether this is the key frame `expect_key_frame` waits for,
    /// behind which the caller writes a ping to learn when the whole of it arrived.
    pub fn note_send(&mut self, frame_id: u16, size: usize, now: f64) -> bool {
        self.sent_bytes += size as u64;
        if let Some(entry) = self.sent_timestamps.iter_mut().find(|e| e.0 == frame_id) {
            entry.1 = now;
            entry.2 = self.sent_bytes;
        } else {
            self.sent_timestamps
                .push_back((frame_id, now, self.sent_bytes));
        }
        self.last_sent_frame_id = frame_id;
        self.has_sent_any_frame = true;
        if self.unacked_since.is_none() {
            self.unacked_since = Some(now);
        }
        while self.sent_timestamps.len() > SENT_FRAME_TIMESTAMP_HISTORY_SIZE {
            self.sent_timestamps.pop_front();
        }
        if let Some(crossing) = self.key_crossing.as_mut()
            && crossing.sent.is_none()
        {
            crossing.sent = Some(now);
            return true;
        }
        false
    }

    /// Fold one `CLIENT_FRAME_ACK` from the display's registered client in: any ack, a
    /// repeated id included, is the client alive; an id matching a send stamp, held no
    /// longer than that send has been out, moves the gate's reference to that send, is dated,
    /// and yields a round trip less the hold. Whether the ack was a stale earlier frame's.
    pub fn note_ack(&mut self, frame_id: u16, held_ms: f64, now: f64) -> bool {
        self.note_ack_held_back(frame_id, held_ms, 0.0, now)
    }

    /// Fold in an ack of a frame of an earlier numbering: the client is alive, and no send
    /// is answered.
    pub fn note_earlier_ack(&mut self, frame_id: u16) {
        self.acknowledged_frame_id = i64::from(frame_id);
        self.unacked_since = None;
    }

    /// `note_ack` for an ack its way back held `back_ms` past the least it took, by the
    /// page's own stamps (`ws::flight`): an upload filling its uplink. That comes off the
    /// round trip as the page's own hold does: it is none of the stream's queue, which is
    /// what the steer reads round trips for.
    pub fn note_ack_held_back(
        &mut self,
        frame_id: u16,
        held_ms: f64,
        back_ms: f64,
        now: f64,
    ) -> bool {
        self.acknowledged_frame_id = i64::from(frame_id);
        self.unacked_since = None;
        let Some(index) = self.sent_timestamps.iter().position(|e| e.0 == frame_id) else {
            return false;
        };
        let (_, send_time, sent_bytes) = self.sent_timestamps[index];
        let rtt_sample_ms = (now - send_time) * 1000.0 - held_ms;
        // Held longer than this send has been out, the id is an earlier frame's (ids start
        // over with a stream): a round trip of 0 would be the floor for ten minutes.
        if rtt_sample_ms < -ACK_HOLD_SLACK_MS {
            if now - self.stale_ack_logged_at >= STALE_ACK_LOG_S {
                self.stale_ack_logged_at = now;
                info!(target: "ws", "Ack of frame {frame_id} held {held_ms:.0} ms, past the {:.0} ms since its send: an earlier frame's, no round trip.",
                    (now - send_time) * 1000.0);
            }
            return true;
        }
        // The frame's own bytes: those sent through it past the frame before.
        let before = match index.checked_sub(1) {
            Some(before) => self.sent_timestamps[before].2,
            None => (self.link_acks.back()).map_or(self.link_acks_from, |ack| ack.2),
        };
        self.sent_timestamps.remove(index);
        self.acked_sent_at = Some(send_time);
        self.acked_at = now;
        let rtt_sample_ms = rtt_sample_ms.max(0.0);
        // What the way back held the ack comes off, down to the least round trip known and
        // no further: a hold read longer than that (a page's clock losing time against this
        // one) says the path took no less than it ever did, and a round trip of 0 would be
        // the floor for ten minutes.
        let least = self
            .rtt_floor_ms
            .map_or(rtt_sample_ms, |floor| floor.min(rtt_sample_ms));
        let rtt_sample_ms = (rtt_sample_ms - back_ms.max(0.0)).max(least);
        self.sounding.ack_held_ms = held_ms.max(0.0);
        self.sounding.ack_is_frame = true;
        if let Some(crossing) = self.key_crossing
            && let Some(sent) = crossing.sent
            && send_time >= sent
        {
            self.key_crossing = None;
            self.key_drain = Some(KeyDrain {
                since: now,
                excess_ms: rtt_sample_ms - self.rtt_floor_ms.unwrap_or(0.0),
            });
        }
        if (0.0..=RTT_SAMPLE_SANE_MAX_MS).contains(&rtt_sample_ms) {
            self.weigh_kept(sent_bytes.saturating_sub(before), rtt_sample_ms);
            self.note_round_trip(rtt_sample_ms, sent_bytes, now);
        }
        false
    }

    /// Whether a frame sent to the client still awaits its ack: one went out after the
    /// newest frame it acked. `unacked_since` does not say: any ack clears that, a repeat of
    /// an older frame's among them, any ack being the client alive.
    pub fn awaits_ack(&self) -> bool {
        match self.acked_sent_at {
            None => !self.sent_timestamps.is_empty(),
            Some(at) => self.sent_timestamps.iter().any(|e| e.1 > at),
        }
    }

    /// How long the oldest frame sent after the newest one the client acked has gone
    /// unanswered at `now`; 0 where none awaits its ack.
    pub fn unanswered_s(&self, now: f64) -> f64 {
        let acked = self.acked_sent_at.unwrap_or(f64::NEG_INFINITY);
        self.sent_timestamps
            .iter()
            .filter(|e| e.1 > acked)
            .map(|e| now - e.1)
            .fold(0.0, f64::max)
    }

    /// Whether the key frame the client was last sent is still crossing its path, or the
    /// queue it put there still draining; `answered` is when the socket's newest answered
    /// ping was sent.
    pub fn key_frame_pending(&mut self, now: f64, answered: f64) -> bool {
        if let Some(mut crossing) = self.key_crossing {
            if let Some(sent) = crossing.sent
                && crossing.delivered.is_none()
                && answered >= sent
            {
                crossing.delivered = Some(now);
            }
            self.key_crossing = Some(crossing);
            if now - crossing.since < SEND_STALL_SECONDS
                && crossing
                    .delivered
                    .is_none_or(|d| now - d < STILL_RESUME_GRACE_SECONDS)
            {
                return true;
            }
            self.key_crossing = None;
        }
        let Some(drain) = self.key_drain else {
            return false;
        };
        let floor = self.rtt_floor_ms.unwrap_or(0.0);
        let newest = self
            .link_acks
            .iter()
            .rev()
            .find(|a| a.0 >= drain.since)
            .map(|a| a.1);
        let deeper = newest.is_some_and(|n| n - floor > 2.0 * drain.excess_ms);
        if deeper || now - drain.since >= SEND_STALL_SECONDS.min(2.0 * drain.excess_ms / 1000.0) {
            self.key_drain = None;
            return false;
        }
        true
    }

    /// Fold one acked frame's round trip into the link state: the smoothed round trip, the
    /// floor, and the acked history with the bytes sent through the acked frame.
    pub fn note_round_trip(&mut self, rtt_ms: f64, sent_bytes: u64, now: f64) {
        self.rtt_samples.push_back(rtt_ms);
        while self.rtt_samples.len() > RTT_SMOOTHING_SAMPLES {
            self.rtt_samples.pop_front();
        }
        self.smoothed_rtt = self.rtt_samples.iter().sum::<f64>() / self.rtt_samples.len() as f64;
        let floor_ms = self.rtt_floors.observe(rtt_ms, now);
        // A floor that falls by a queue's worth is a queue other traffic kept leaving: the
        // path a wall was read on is not the one the stream meets now.
        if self
            .rtt_floor_ms
            .is_some_and(|before| floor_ms < before - LINK_QUEUE_MS)
            && let Some(steer) = self.link_steer.as_mut()
        {
            steer.forget_wall();
        }
        if self
            .link_shared_from_ms
            .is_some_and(|from| floor_ms <= from + LINK_QUEUE_MS)
        {
            self.link_shared_from_ms = None;
        }
        self.rtt_floor_ms = Some(floor_ms);
        self.sound_note(rtt_ms, sent_bytes, now);
        self.link_acks.push_back((now, rtt_ms, sent_bytes));
        while self.link_acks.len() > LINK_ACK_HISTORY {
            if let Some((_, _, through)) = self.link_acks.pop_front() {
                self.link_acks_from = through;
            }
        }
    }

    /// Fold the round trip of a ping written before any video was into the floor. The least
    /// round trip among the first acked frames has the queue the stream opened with in it, and a
    /// floor learned from those alone reads that queue as the path's own. The rate the page kept
    /// waited for it: the link goes there now, and gives it, unless the steer has begun on a rate
    /// of its own. Where a frame went out meanwhile, written behind the ping and not in its round
    /// trip, a rate above the one in force waits for that frame's ack (`weigh_kept`), as far as
    /// `LINK_KEPT_STEP` goes: the path may have narrowed since, and the frame is about to say.
    pub fn seed_floor(&mut self, rtt_ms: f64, now: f64) -> Option<f64> {
        self.rtt_floor_ms = Some(self.rtt_floors.observe(rtt_ms, now));
        let kept = self.kept_kbps.take().filter(|_| self.link_steer.is_none());
        if let (true, Some(kept), Some(current)) = (self.has_sent_any_frame, kept, self.link_kbps)
            && kept > current
        {
            self.kept_kbps = Some(kept.min(current * LINK_KEPT_STEP));
            self.kept_floor_ms = Some(rtt_ms);
            return None;
        }
        self.link_kbps = kept.or(self.link_kbps);
        kept
    }

    /// Go to the rate the page kept as far as a frame of `bytes` that took `rtt_ms` shows that the
    /// path carries it, by the time it took to cross over the opening ping's round trip. The first
    /// to show more than the rate in force decides, and the steer climbs from there; one that has
    /// met a queue, or climbed as far by itself, needs no telling. A frame well under that round
    /// trip says the ping was held up, by a page still loading: it is the least from there on, and
    /// tells nothing itself.
    fn weigh_kept(&mut self, bytes: u64, rtt_ms: f64) {
        let (Some(kept), Some(floor_ms), Some(current)) =
            (self.kept_kbps, self.kept_floor_ms, self.link_kbps)
        else {
            return;
        };
        if current >= kept || (self.link_steer.as_ref()).is_some_and(|steer| steer.met_queue) {
            self.kept_kbps = None;
            return;
        }
        if rtt_ms < floor_ms - LINK_CROSSING_MS {
            self.kept_floor_ms = Some(rtt_ms);
            return;
        }
        if bytes < LINK_MEASURE_BYTES {
            return;
        }
        // Bits a millisecond are kbit/s. The steer's headroom, or the start itself is a queue.
        let carried = bytes as f64 * 8.0 / (rtt_ms - floor_ms).max(LINK_CROSSING_MS)
            * CongestionSteer::HEADROOM;
        if carried > current {
            self.link_kbps = Some(carried.min(kept));
            self.kept_kbps = None;
            self.kept_due = true;
        }
    }

    /// The rate a frame showed of the one the page kept, once.
    pub fn take_kept(&mut self) -> Option<f64> {
        std::mem::take(&mut self.kept_due)
            .then_some(self.link_kbps)
            .flatten()
    }

    /// The acked frames' round trips less their own crossing times (`queued_round_trips`). The
    /// first has none before it to read the path's rate from, so its bytes are given the time
    /// they take at the `rate_kbps` in force: over the opening ping's floor, the key frame a
    /// stream opens with is a queue only on a path that carries less.
    fn queued_ms(&self, path_bps: Option<f64>, rate_kbps: f64) -> Vec<f64> {
        let mut queued = queued_round_trips(&self.link_acks, path_bps);
        if let (Some(first), Some(&(_, rtt_ms, through))) =
            (queued.first_mut(), self.link_acks.front())
        {
            let crossing_ms = through.saturating_sub(self.link_acks_from) as f64 * 8.0 / rate_kbps;
            let floor_ms = self.rtt_floor_ms.unwrap_or(rtt_ms);
            *first = (rtt_ms - crossing_ms).max(floor_ms.min(rtt_ms));
        }
        queued
    }

    /// What a path with a queue delivered the one frame it has acked at, in bits a second: its
    /// bytes over the time its round trip took past the floor; 0 for one under
    /// `LINK_MEASURE_BYTES`, and once it has acked more, whose span tells.
    fn opening_delivery_bps(&self, floor_ms: f64) -> f64 {
        match self.link_acks.front() {
            Some(&(_, rtt_ms, through)) if self.link_acks.len() == 1 && rtt_ms > floor_ms => {
                let bytes = through.saturating_sub(self.link_acks_from);
                if bytes < LINK_MEASURE_BYTES {
                    return 0.0;
                }
                bytes as f64 * 8_000.0 / (rtt_ms - floor_ms)
            }
            _ => 0.0,
        }
    }

    /// Whether the stream has sent its path less than the queue the steer reads there,
    /// `LINK_QUEUE_MS` at the `rate_kbps` in force: acks a page sends late while it still loads
    /// are not that queue.
    fn sent_no_queue(&self, rate_kbps: f64) -> bool {
        let through = self.link_acks.back().map_or(0, |ack| ack.2);
        let sent = self.sent_bytes.max(through);
        sent.saturating_sub(self.link_acks_from) as f64 * 8.0 < rate_kbps * LINK_QUEUE_MS
    }

    /// Start the next steer window at `now` where the steer has not run for `LINK_GAP_S`: a
    /// window reaching back past a stop would take what the restart sends over seconds.
    pub fn start_link_window(&mut self, now: f64) {
        if let Some(last) = self.link_tick_at
            && now - last > LINK_GAP_S
        {
            self.link_tick_at = Some(now);
            self.link_tick_sent = Some(self.sent_bytes);
        }
    }

    /// Drop what the link learned about the path of the page it served, for a new connection
    /// taking the display over: a page on a longer path would read its own propagation delay
    /// as a standing queue for the ten minutes the floor remembers. The steered rate stays.
    pub fn forget_path(&mut self) {
        self.rtt_floors = FloorHistory::default();
        self.rtt_floor_ms = None;
        self.kept_kbps = None;
        self.kept_due = false;
        self.link_acks.clear();
        self.link_acks_from = self.sent_bytes;
        self.link_steer = None;
        self.held_cut = None;
        self.owed = OwedRate::default();
        self.kernel_rtts.clear();
        self.link_delivered_bps = 0.0;
        self.link_carried = None;
        self.link_jitter_ms = None;
        self.link_allowance = None;
        self.link_path_stand = None;
        self.link_shared_from_ms = None;
        self.link_probe = None;
        self.link_trains = PathTrains::default();
        self.sounding = Sounding::default();
    }

    /// Reset the frame-id state with the numbering (`PIPELINE_RESETTING`): a stale stamp
    /// matched by a new id of the same value would manufacture a giant round trip.
    pub fn reset_frame_ids(&mut self, now: f64) {
        self.last_sent_frame_id = 0;
        self.has_sent_any_frame = false;
        self.acknowledged_frame_id = -1;
        self.acked_sent_at = None;
        self.sent_timestamps.clear();
        self.rtt_samples.clear();
        self.smoothed_rtt = 0.0;
        self.fps_sample = None;
        self.expect_key_frame(now);
        self.backpressure_enabled = true;
        self.unacked_since = None;
        self.stall_gated_at = None;
        self.stalled = false;
    }

    /// Point the link at the page that owns the display now: acks, round trips, and the
    /// key-frame expectation start over.
    pub fn seat(&mut self, now: f64) {
        self.acknowledged_frame_id = -1;
        self.acked_sent_at = None;
        self.unacked_since = None;
        self.stall_gated_at = None;
        self.stalled = false;
        self.expect_key_frame(now);
        self.sent_timestamps.clear();
        self.rtt_samples.clear();
        self.smoothed_rtt = 0.0;
    }

    /// Measured client FPS from the acked-frame cadence, clamped to `[1, configured_fps]`,
    /// updated only from unthrottled intervals with forward progress.
    pub fn estimate_client_fps(&mut self, acked_id: i64, configured_fps: f64, now: f64) -> f64 {
        let Some((prev_id, prev_t)) = self.fps_sample else {
            self.fps_sample = Some((acked_id, now));
            self.measured_client_fps = Some(configured_fps);
            return configured_fps;
        };
        let mut est = self.measured_client_fps.unwrap_or(configured_fps);
        let dt = now - prev_t;
        if dt >= 0.25 {
            let delta = (acked_id - prev_id).rem_euclid(MAX_UINT16_FRAME_ID + 1);
            self.fps_sample = Some((acked_id, now));
            if self.backpressure_enabled && delta > 0 && delta <= FRAME_ID_SUSPICIOUS_GAP_THRESHOLD
            {
                est = 0.4 * (delta as f64 / dt) + 0.6 * est;
            }
        }
        est = est.clamp(1.0, configured_fps.max(1.0));
        self.measured_client_fps = Some(est);
        est
    }

    /// A frame left the capture: a resume after a still screen is granted the gate's grace. While the
    /// gate is shut a software session waits before it reads the screen, and the gap that leaves is no
    /// still screen's: it would open the gate for a client that has answered nothing.
    pub fn note_produced(&mut self, now: f64) {
        let quiet_since = self.produced_at.max(self.waited_at);
        if self.backpressure_enabled && now - quiet_since > STILL_SCREEN_GAP_SECONDS {
            self.resumed_at = now;
        }
        self.produced_at = now;
    }

    /// The capture waits for room on the path before it reads the screen: the gap that leaves is
    /// no still screen's, and the frame after it no resume.
    pub fn note_waiting(&mut self, now: f64) {
        self.waited_at = now;
    }

    /// The rate the display's encoder is held to, a CBR target or a CRF peak: its ceiling
    /// `target` kbps, held down to what its path carries while congestion control steers it.
    pub fn video_bitrate_kbps(&self, target: f64) -> f64 {
        match self.link_kbps {
            Some(link) if link > 0.0 => target.min(link),
            _ => target,
        }
    }
}

/// What the path carries, in bits a second, as the acked frames show it; infinite where a
/// frame of `LINK_MEASURE_BYTES` crossed at the floor, `None` where none was acked.
pub fn path_rate(acks: &VecDeque<(f64, f64, u64)>, floor_ms: f64) -> Option<f64> {
    let acks: Vec<&(f64, f64, u64)> = acks.iter().collect();
    let sizes: Vec<(f64, u64)> = acks
        .windows(2)
        .map(|w| (w[1].1, w[1].2.saturating_sub(w[0].2)))
        .collect();
    let largest = sizes.iter().map(|s| s.1).max().unwrap_or(0);
    let threshold = LINK_MEASURE_BYTES.max(largest / 4);
    let crossed: Vec<(f64, u64)> = sizes
        .iter()
        .filter(|s| s.1 >= threshold)
        .map(|s| (s.0 - floor_ms, s.1))
        .collect();
    if crossed.is_empty() {
        return None;
    }
    if crossed.iter().any(|c| c.0 <= 0.0) {
        return Some(f64::INFINITY);
    }
    let span = acks[acks.len() - 1].0 - acks[0].0;
    let carried = if span > 0.0 {
        acks[acks.len() - 1].2.saturating_sub(acks[0].2) as f64 * 8.0 / span
    } else {
        0.0
    };
    let fastest = crossed
        .iter()
        .map(|(ms, n)| *n as f64 * 8000.0 / ms)
        .fold(0.0, f64::max);
    Some(carried.max(fastest))
}

/// The delivery rate over completed frames after `after`, anchored at the latest earlier ack.
/// Thus the first completed frame is included rather than shrinking the denominator around it;
/// the first sample after starting may use zero. No earlier ack after that means no comparison.
pub(crate) fn completed_delivery_bps(acks: &VecDeque<(f64, f64, u64)>, after: f64) -> Option<f64> {
    let (at, _, bytes) = *acks.back()?;
    if at <= after {
        return None;
    }
    let before = acks
        .iter()
        .rev()
        .find(|ack| ack.0 <= after)
        .map(|ack| (ack.0, ack.2))
        .or((after == 0.0).then_some((0.0, 0)))?;
    let (since, acknowledged) = before;
    if at <= since {
        return None;
    }
    Some(bytes.saturating_sub(acknowledged) as f64 * 8.0 / (at - since))
}

/// The round trips of acked frames, each after the first less the time its own bytes took to
/// cross a path carrying `bps`; none taken off where that is infinite or unknown.
pub fn queued_round_trips(acks: &VecDeque<(f64, f64, u64)>, bps: Option<f64>) -> Vec<f64> {
    let acks: Vec<&(f64, f64, u64)> = acks.iter().collect();
    match bps {
        None => acks.iter().map(|a| a.1).collect(),
        Some(b) if b.is_infinite() => acks.iter().map(|a| a.1).collect(),
        Some(b) => {
            let mut out: Vec<f64> = acks.iter().take(1).map(|a| a.1).collect();
            out.extend(
                acks.windows(2)
                    .map(|w| w[1].1 - w[1].2.saturating_sub(w[0].2) as f64 * 8.0 / b * 1000.0),
            );
            out
        }
    }
}

/// The mean change between successive round trips, less the change they share: a queue
/// building or draining moves every round trip by the same step, which is not jitter.
pub fn round_trip_jitter(round_trips: &[f64]) -> f64 {
    let changes: Vec<f64> = round_trips.windows(2).map(|w| w[1] - w[0]).collect();
    if changes.is_empty() {
        return 0.0;
    }
    let trend = changes.iter().sum::<f64>() / changes.len() as f64;
    changes.iter().map(|c| (c - trend).abs()).sum::<f64>() / changes.len() as f64
}

/// One steer window, as `DisplayLink::settle_path_floor` reads it.
#[derive(Clone, Copy, Debug)]
pub struct PathWindow {
    /// The window's least round trip.
    pub least_ms: f64,
    /// That round trip before the frames' crossing times came off.
    pub raw_least_ms: f64,
    /// How far over the floor a round trip may stand.
    pub allowed_ms: f64,
    /// What the path delivered over the window.
    pub delivered_bps: f64,
    /// What the stream sent over the window; `None` unmeasured.
    pub offered_bps: Option<f64>,
    /// Whether the window holds enough acks to judge.
    pub measured: bool,
}

impl DisplayLink {
    /// The floor the steer reads a queue from after a window whose least round trip was
    /// `least_ms` (`raw_least_ms` before the frames' crossing times came off): a round trip
    /// that stands past the allowance through `LINK_PATH_WINDOWS` windows sent under
    /// `LINK_PATH_SENT` of what the path delivered is the path's and becomes the floor. A window
    /// sent under a wall's cap, the stream leaving its path room, is no quiet one: its own frames'
    /// crossing stands in the least round trip read before they came off, and a floor settled on
    /// it early takes the other flow's queue, as it grows, for the stream's.
    pub fn settle_path_floor(&mut self, window: PathWindow, now: f64) -> f64 {
        let PathWindow {
            least_ms,
            raw_least_ms,
            allowed_ms,
            delivered_bps,
            offered_bps,
            measured,
        } = window;
        let floor_ms = self.rtt_floor_ms.unwrap_or(0.0);
        if least_ms - floor_ms <= allowed_ms {
            self.link_path_stand = None;
            return floor_ms;
        }
        if !measured {
            return floor_ms;
        }
        let stand = self.link_path_stand.get_or_insert_with(PathStand::default);
        stand.delivered = stand.delivered.max(delivered_bps);
        match offered_bps {
            Some(offered) if offered <= stand.delivered * LINK_PATH_SENT => {
                stand.quiet.push_back(raw_least_ms);
                while stand.quiet.len() > LINK_PATH_WINDOWS {
                    stand.quiet.pop_front();
                }
            }
            _ => stand.quiet.clear(),
        }
        let quiet = &stand.quiet;
        let (min, max) = quiet
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                (lo.min(*v), hi.max(*v))
            });
        if quiet.len() < LINK_PATH_WINDOWS || max - min > allowed_ms {
            return floor_ms;
        }
        self.link_path_stand = None;
        self.rtt_floor_ms = Some(min);
        self.rtt_floors.reset_to(min, now);
        min
    }
}

/// The encoder a steer tick retargets.
pub trait SteerTarget {
    /// Apply a video bitrate in kbps.
    fn update_video_bitrate(&self, kbps: i64) -> Result<(), String>;
    /// Tell the encoder what the path carries for a still screen's cleanup.
    fn update_link_rate(&self, kbps: i64);
}

/// What one steer tick decided.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SteerOutcome {
    /// A rate the page is told to remember (`CC_RATE`).
    pub cc_rate: Option<i64>,
    /// The rate applied to the encoder, where it changed.
    pub applied_kbps: Option<i64>,
    /// The padding the owner's relay writes until the tick after next, in bits per second;
    /// `None` where the probe was not asked (the page never sent `_pad,1`).
    pub pad_bps: Option<f64>,
    /// The bytes of the train of padding the owner's relay writes now (`ws::trains`).
    pub train: Option<usize>,
}

/// Whether a display's owner may be padded: it sent `_pad,1`, and it streams (its video is
/// neither stopped nor paused).
#[derive(Clone, Copy, Debug, Default)]
pub struct PadPermit {
    pub announced: bool,
    pub streaming: bool,
    /// How long its way back holds what it sends, in s (`Client::held_back`).
    pub back_s: f64,
    /// Whether its writer paces its video, which would hold a train as well.
    pub paced: bool,
}

impl DisplayLink {
    /// Count `size` bytes of video frame `frame_id` sent at `now` toward the largest frame the
    /// link has sent of late (`largest_frame`). A frame's messages (its stripes) count
    /// together, and a key frame's not at all: a capped encoder fits one to a share of its
    /// bucket whatever the screen does, and a ceiling read off it would rise with every key
    /// frame coded under the ceiling before.
    pub fn note_frame(&mut self, frame_id: u16, size: usize, key: bool, now: f64) {
        if key {
            return;
        }
        if now - self.largest_since >= FRAME_WINDOW_S {
            self.largest_frames = [0, self.largest_frames[0]];
            self.largest_since = now;
        }
        let before = if self.frame_bytes.0 == frame_id {
            self.frame_bytes.1
        } else {
            0
        };
        self.frame_bytes = (frame_id, before + size as u64);
        self.largest_frames[0] = self.largest_frames[0].max(self.frame_bytes.1);
        let age = now - self.recent_since;
        if age >= PACED_DEPTH_HOLD_S {
            let last = if age < 2.0 * PACED_DEPTH_HOLD_S {
                self.recent_frames[0]
            } else {
                0
            };
            self.recent_frames = [0, last];
            self.recent_since = now;
        }
        self.recent_frames[0] = self.recent_frames[0].max(self.frame_bytes.1);
    }

    /// The bytes of the largest delta frame sent within the last `PACED_DEPTH_HOLD_S` to twice
    /// that, as of `now`: none once the screen has sent none for that long.
    pub fn recent_frame(&self, now: f64) -> u64 {
        let age = now - self.recent_since;
        if age >= 2.0 * PACED_DEPTH_HOLD_S {
            0
        } else if age >= PACED_DEPTH_HOLD_S {
            self.recent_frames[0]
        } else {
            self.recent_frames[0].max(self.recent_frames[1])
        }
    }

    /// The rate a capped CRF display's frames have asked for of late, in kbps: its largest
    /// delta frame within the last `PACED_DEPTH_HOLD_S` to twice that (`recent_frame`) on
    /// every one of its `fps` frames.
    pub fn asked_kbps(&self, now: f64, fps: f64) -> f64 {
        self.recent_frame(now) as f64 * 8.0 * fps.max(1.0) / 1_000.0
    }

    /// The bytes of the largest delta frame sent within the last `FRAME_WINDOW_S` to twice
    /// that.
    pub fn largest_frame(&self) -> u64 {
        self.largest_frames[0].max(self.largest_frames[1])
    }

    /// The ceiling of the display's rate where it is a capped CRF display's peak
    /// ([`peak_ceiling_kbps`], from the largest frame the link has sent at `fps`), within
    /// `ceiling_kbps`, and never under the rate the link holds, which a smaller frame or a
    /// lower frame rate leaves standing.
    pub fn peak_ceiling(&self, ceiling_kbps: f64, fps: f64) -> f64 {
        peak_ceiling_kbps(self.largest_frame(), fps, ceiling_kbps)
            .max(self.link_kbps.unwrap_or(0.0).min(ceiling_kbps))
    }

    /// Hold a display's encoder to the rate its path carries, once per backpressure check:
    /// `target_kbps` is the display's ceiling (`DisplayState::rate_ceiling`), `(lo_kbps,
    /// hi_kbps)` the configured range, `encoder` the capture's controls, `pad` whether its owner
    /// may be padded.
    pub fn steer_bitrate_to_link(
        &mut self,
        display_id: &str,
        now: f64,
        target_kbps: f64,
        (lo_kbps, hi_kbps): (f64, f64),
        encoder: Option<&dyn SteerTarget>,
        pad: PadPermit,
    ) -> SteerOutcome {
        if !matches!(self.sounding.phase, SoundPhase::Idle)
            && let Some(outcome) = self.sound_land(display_id, now, target_kbps, lo_kbps, encoder)
        {
            self.held_cut = None;
            return outcome;
        }
        let last_tick = self.link_tick_at.unwrap_or(0.0);
        self.link_tick_at = Some(now);
        let sent = self.sent_bytes;
        let sent_then = self.link_tick_sent.unwrap_or(sent);
        self.link_tick_sent = Some(sent);
        let window: Vec<(f64, f64, u64)> = self
            .link_acks
            .iter()
            .filter(|a| a.0 > last_tick)
            .copied()
            .collect();
        let gated = !self.backpressure_enabled;
        // Frames sent and none answered past many of the path's least round trips: the path
        // holds them, a queue of seconds that returns no round trip to read, and the tick
        // steers as on a queue.
        let unanswered = self.unanswered_s(now);
        let unanswered_bound = (LINK_UNANSWERED_FLOORS * self.rtt_floor_ms.unwrap_or(0.0) / 1000.0)
            .max(LINK_UNANSWERED_MIN_S);
        // A page that goes on talking while none of its acks come is behind a queue; one that
        // fell silent with them sits on a socket half-open, and a display with no page has no
        // path: neither says anything of it.
        let silent_s = self
            .page_heard_at
            .map_or(f64::INFINITY, |heard| now - heard);
        let unanswered_long = window.is_empty() && unanswered > unanswered_bound;
        let held_unanswered = unanswered_long && silent_s < LINK_SILENT_BOUNDS * unanswered_bound;
        if held_unanswered {
            debug!(target: "ws", "Congestion control[{display_id}]: no ack for {unanswered:.2} s of frames sent (bound {unanswered_bound:.2} s): steering as on a queue");
        } else if unanswered_long {
            debug!(target: "ws", "Congestion control[{display_id}]: no ack for {unanswered:.2} s and the page silent for {silent_s:.2} s: its socket half-open, the target held");
        }
        if window.is_empty() && !held_unanswered && (!gated || self.link_carried.unwrap_or(true)) {
            // A screen that sends nothing acks nothing; with nothing in flight its path is
            // idle, which a cut target may pad to test.
            let mut outcome = SteerOutcome::default();
            if self.link_steer.is_some() && !gated && !self.awaits_ack() {
                let offered = (last_tick > 0.0)
                    .then(|| sent.saturating_sub(sent_then) as f64 * 8.0 / (now - last_tick));
                let tick = ProbeTick {
                    ceiling: target_kbps,
                    rate: self.video_bitrate_kbps(target_kbps),
                    queue_s: Some(0.0),
                    offered_bps: offered,
                };
                (outcome.pad_bps, outcome.train) =
                    self.probe_path(display_id, now, last_tick, tick, pad);
            }
            return outcome;
        }
        let target = target_kbps;
        let Some(encoder) = encoder else {
            return SteerOutcome::default();
        };
        if target <= 0.0 {
            return SteerOutcome::default();
        }
        let mut floor_ms = self.rtt_floor_ms.unwrap_or(0.0);
        let mut path_now = path_rate(&self.link_acks, floor_ms);
        let rate_now = self.video_bitrate_kbps(target);
        let mut queued_ms = self.queued_ms(path_now, rate_now);
        let stand_len = window.len().max(2 * LINK_RISE_ACKS);
        let mut stand: Vec<f64> = queued_ms
            .iter()
            .rev()
            .take(stand_len)
            .rev()
            .copied()
            .collect();
        let mut least_ms = if window.is_empty() {
            0.0
        } else {
            stand.iter().copied().fold(f64::INFINITY, f64::min)
        };
        if least_ms.is_infinite() {
            least_ms = 0.0;
        }
        let held = gated || self.gate_moved_at > last_tick;
        let offered_bps = if last_tick > 0.0 && !held {
            Some((sent.saturating_sub(sent_then)) as f64 * 8.0 / (now - last_tick))
        } else {
            None
        };
        let mut acked_offered_bps = None;
        let mut capacity_bps = None;
        let mut measured_bps = None;
        let mut completed_bps = None;
        let delivered_bps;
        let queue_s;
        let mut standing_s = None;
        let applied = self.video_bitrate_kbps(target);
        // A check with no ack, after what was held is through, leaves the cut to the next one.
        let held_cut = self.held_cut.take();
        let mut taken_back = false;
        let mut held_back = false;
        if window.is_empty() {
            delivered_bps = 0.0;
            queue_s = LINK_QUEUE_MS / 1000.0;
        } else {
            // Acks that waited behind a hole on their way back are read at one instant, and
            // the time between them is none: what they cover began at the ack before them.
            let first = window
                .windows(2)
                .find(|pair| pair[1].0 - pair[0].0 >= LINK_INSTANT_S)
                .map_or(window[window.len() - 1], |pair| pair[0]);
            let last = window[window.len() - 1];
            let span = last.0 - first.0;
            completed_bps = completed_delivery_bps(&self.link_acks, last_tick);
            let mut delivered = if span > 0.0 {
                last.2.saturating_sub(first.2) as f64 * 8.0 / span
            } else if window.len() > 1 {
                completed_bps.unwrap_or(0.0)
            } else {
                0.0
            };
            measured_bps = (span > 0.0).then_some(delivered);
            let sent_span = span - (last.1 - first.1) / 1000.0;
            if sent_span > 0.0 && span > 0.0 {
                acked_offered_bps = Some(last.2.saturating_sub(first.2) as f64 * 8.0 / sent_span);
            }
            let mut jitter_ms = self.link_jitter_ms;
            if jitter_ms.is_none() && stand.len() >= LINK_RISE_ACKS {
                jitter_ms = Some(round_trip_jitter(&stand));
                self.link_jitter_ms = jitter_ms;
            }
            let allowed_ms =
                LINK_QUEUE_MS + jitter_ms.unwrap_or(0.0) / 2.0 + self.path_known.others_ms;
            let catching_up =
                delivered > self.video_bitrate_kbps(target) * 1000.0 && last.1 < first.1;
            let raw_least_ms = self
                .link_acks
                .iter()
                .rev()
                .take(stand.len())
                .map(|a| a.1)
                .fold(f64::INFINITY, f64::min);
            let settled_ms = self.settle_path_floor(
                PathWindow {
                    least_ms,
                    raw_least_ms,
                    allowed_ms,
                    delivered_bps: delivered,
                    offered_bps,
                    measured: window.len() >= 2 * LINK_RISE_ACKS && !catching_up,
                },
                now,
            );
            if settled_ms != floor_ms {
                info!(target: "ws", "Congestion control[{display_id}]: round trip floor {floor_ms:.0} -> {settled_ms:.0} ms (the rate cuts left it standing)");
                if settled_ms > floor_ms && self.link_shared_from_ms.is_none() {
                    debug!(target: "ws", "Congestion control[{display_id}]: another flow's queue raised the floor");
                    self.link_shared_from_ms = Some(floor_ms);
                }
                floor_ms = settled_ms;
                if let Some(steer) = self.link_steer.as_mut() {
                    if self.link_shared_from_ms.is_some() {
                        steer.share_path(true, delivered / 1_000.0, now);
                    } else {
                        steer.forget_wall();
                    }
                }
                path_now = path_rate(&self.link_acks, floor_ms);
                queued_ms = self.queued_ms(path_now, rate_now);
                stand = queued_ms
                    .iter()
                    .rev()
                    .take(stand_len)
                    .rev()
                    .copied()
                    .collect();
                least_ms = stand.iter().copied().fold(f64::INFINITY, f64::min);
            }
            let newest_ms = queued_ms.last().copied().unwrap_or(0.0) - floor_ms;
            let run =
                LINK_RISE_ACKS + (jitter_ms.unwrap_or(0.0) / LINK_RISE_JITTER_MS).round() as usize;
            let acks: Vec<(f64, f64, u64)> = self.link_acks.iter().copied().collect();
            let tail: Vec<&(f64, f64, u64)> = acks.iter().rev().take(run + 1).rev().collect();
            let sizes: Vec<u64> = tail
                .windows(2)
                .map(|w| w[1].2.saturating_sub(w[0].2))
                .collect();
            let lone = sizes.len() >= 2 && {
                let last_size = sizes[sizes.len() - 1];
                let before = sizes[..sizes.len() - 1].iter().copied().max().unwrap_or(0);
                last_size >= LINK_MEASURE_BYTES && last_size >= LINK_RISE_LONE * before
            };
            let row: Vec<f64> = if lone {
                let n = queued_ms.len();
                queued_ms[n.saturating_sub(run + 1)..n.saturating_sub(1)].to_vec()
            } else {
                queued_ms.iter().rev().take(run).rev().copied().collect()
            };
            let rising = row.len() >= LINK_RISE_ACKS
                && row.windows(2).all(|w| w[1] > w[0])
                && row.last().copied().unwrap_or(0.0) - floor_ms > allowed_ms;
            // The writer's pacing keeps a late path to its bound and the rest of the stream
            // with the relay (`ws::flight`): that stands queued as what is in the path does,
            // and is read with it, or a target a little over the path would go on until the
            // gate let the frames go.
            //
            // One lost segment holds up what follows it, and once it is through the frames held
            // back count for a queue, or their round trips for one that builds, on a path whose
            // least is at its floor. The next acks tell: the newest round trip is the path's own
            // again, where a narrow path's stands. What was counted up to here is none of the next
            // queue, and a cut that follows soon stands.
            if let Some(cut) = held_cut.filter(|_| newest_ms <= allowed_ms) {
                self.link_steer = Some(cut.steer);
                self.link_kbps = Some(cut.kbps);
                self.peak_settled = cut.peak_settled;
                self.waiting_ms = 0.0;
                self.waiting_stood_ms = 0.0;
                self.taken_back_at = Some(now);
                taken_back = true;
            }
            let stood_ms = least_ms - floor_ms + self.waiting_stood_ms;
            let standing = stood_ms > allowed_ms;
            let opening = last_tick <= 0.0 && self.sent_no_queue(rate_now);
            let queued = (standing || rising) && !catching_up && !opening;
            held_back = queued
                && least_ms - floor_ms <= allowed_ms
                && self
                    .taken_back_at
                    .is_none_or(|at| now - at > CongestionSteer::STALL_EPISODE_S);
            // Past half the round trip's jitter, as the queue's allowance reads it: a window's
            // least round trip on a jittery path wanders by that much with nothing queued.
            if window.len() >= LINK_RISE_ACKS && !catching_up {
                let wander_ms = jitter_ms.unwrap_or(0.0) / 2.0;
                standing_s = Some((stood_ms - wander_ms).max(0.0) / 1000.0);
            }
            if rising && !standing {
                // A queue that only builds stood over the row's acks, not the window's: what
                // the path delivered over them is its capacity.
                let n = acks.len();
                let burst: &[(f64, f64, u64)] = if lone {
                    &acks[n.saturating_sub(run + 2)..n.saturating_sub(1)]
                } else {
                    &acks[n.saturating_sub(run + 1)..]
                };
                if burst.len() >= 2 {
                    let burst_span = burst[burst.len() - 1].0 - burst[0].0;
                    if burst_span > 0.0 {
                        capacity_bps =
                            Some((burst[burst.len() - 1].2 - burst[0].2) as f64 * 8.0 / burst_span);
                    }
                }
            }
            if !queued
                && !catching_up
                && let Some(j) = jitter_ms
            {
                self.link_jitter_ms = Some(j + LINK_JITTER_GAIN * (round_trip_jitter(&stand) - j));
            }
            queue_s = if queued {
                newest_ms.max(LINK_QUEUE_MS) / 1000.0
            } else {
                0.0
            };
            let previous_bps = self.link_delivered_bps;
            self.link_delivered_bps = delivered;
            if queued {
                delivered = delivered
                    .max(previous_bps)
                    .max(self.opening_delivery_bps(floor_ms));
                // The acked frames of a window that began before the path narrowed tell of
                // the path as it was, and the tick before of nothing else. The writer's
                // gauge reads a path it paces a stamp apart: it delivers no more than that.
                if let Some(paced) = self.paced_bps {
                    delivered = delivered.min(paced);
                }
            }
            delivered_bps = delivered;
        }
        // Frames out past the bound with no ack in the tick stand queued for as long.
        let queue_s = if held_unanswered { unanswered } else { queue_s };
        let current = self.video_bitrate_kbps(target);
        if let (Some(offered), Some(measured)) = (offered_bps, measured_bps)
            && !window.is_empty()
        {
            self.link_carried = Some(measured >= LINK_CARRIED_SHARE * offered);
        }
        // The padding fills the path to the probe's own rate (`sound_rate`): the steer reads
        // the stream alone, as on a tick without padding.
        let (mut steer_offered_bps, mut steer_acked_bps, mut steer_goodput_bps) =
            (offered_bps, acked_offered_bps, delivered_bps);
        if self.link_probe.as_ref().is_some_and(|p| p.padding) || self.sounding.rate_kbps.is_some()
        {
            let padded = self
                .pad_bytes
                .saturating_sub(self.link_tick_pad.unwrap_or(self.pad_bytes));
            if let Some(offered) = offered_bps.filter(|o| *o > 0.0 && now > last_tick) {
                let content = (offered - padded as f64 * 8.0 / (now - last_tick)).max(0.0);
                steer_goodput_bps = delivered_bps * (content / offered).min(1.0);
                steer_offered_bps = Some(content);
                steer_acked_bps = None;
            }
        }
        // By what went alone, a stream whose path carries less than half of the target passes for
        // one that has little to send, and is never cut. One that keeps making all of the target
        // is no such stream: what the relay left out of the path was asked for too. A quiet one
        // makes as much for a moment, or loses a few frames of the little it makes.
        let asks = queue_s > 0.0
            && !held_unanswered
            && steer_acked_bps.or(steer_offered_bps).is_some_and(|went| {
                went < current * 1_000.0 * CongestionSteer::APP_LIMITED
                    && went + self.left_out_bps >= current * 1_000.0 * LINK_ASKS_SHARE
            });
        self.asks_since = asks.then(|| self.asks_since.unwrap_or(now));
        let asked_past_bps = self
            .asks_since
            .filter(|since| now - since >= LINK_ASKS_S)
            .map_or(0.0, |_| self.left_out_bps);
        let steer = self.link_steer.get_or_insert_with(CongestionSteer::default);
        steer.share_path(
            self.link_shared_from_ms.is_some(),
            delivered_bps / 1_000.0,
            now,
        );
        // Delivery reads a narrowed link on the tick its queue stands; held to the drain of the
        // cut before, the target the faster path set would keep filling it until the hold ran
        // out.
        if queue_s > 0.0 && now < steer.hold_until && steer.narrowed(delivered_bps) {
            steer.end_hold(now);
        }
        // A stream that fills its path is cut to that, and clears a narrow one by it. So is one
        // that asks far more than comes through, by what its encoder made: sent, or left out.
        let made_bps = self.left_out_bps
            + if now > last_tick {
                sent.saturating_sub(sent_then) as f64 * 8.0 / (now - last_tick)
            } else {
                0.0
            };
        let quiet = delivered_bps.max(made_bps) < current * 1_000.0 * CongestionSteer::APP_LIMITED;
        let before = (held_back && quiet).then(|| HeldCut {
            steer: steer.clone(),
            kbps: current,
            peak_settled: self.peak_settled,
        });
        if queue_s <= 0.0 {
            self.owed.clean(delivered_bps / 1_000.0);
        }
        let uncut = (queue_s > 0.0 && !taken_back).then(|| steer.clone());
        // What a held segment lets go at once is no rate to climb to: the tick that takes a cut
        // back does no more.
        let rate = if taken_back {
            current
        } else {
            steer.target(SteerTick {
                current,
                ceiling: target,
                floor: lo_kbps,
                goodput_bps: steer_goodput_bps,
                loss: 0.0,
                now,
                queue_s: Some(queue_s),
                // Frames that go unanswered are the path's limit, not the stream's, however
                // little of it the tick offered.
                offered_bps: steer_offered_bps
                    .filter(|_| !held_unanswered)
                    .map(|bps| bps + asked_past_bps),
                acked_offered_bps: steer_acked_bps
                    .filter(|_| !held_unanswered)
                    .map(|bps| bps + asked_past_bps),
                capacity_bps,
                probed: false,
                pacer_dropped: false,
                pace_bps: None,
                standing_s,
            })
        }
        .round();
        // A link that holds itself to a rate found what its path carries: what is lost past that
        // leaves no queue to read, and the frames that wait for their turn under it are none.
        let rate = self.path_known.holds_to_bps.map_or(rate, |bps| {
            let known = bps / 1_000.0 * CongestionSteer::HEADROOM;
            known.min(target).max(lo_kbps).round()
        });
        self.held_cut = before.filter(|before| rate < before.kbps);
        let restored = steer.restored || taken_back;
        let probing = steer.cap_probing && steer.wall_kbps().is_none();
        // A queue that cut the peak showed it its path; content that fills it since asks for
        // more of the path than the peak allows.
        if queue_s > 0.0 && rate < current {
            self.peak_settled = true;
        } else if steer_offered_bps
            .is_some_and(|o| o >= current * 1_000.0 * CongestionSteer::APP_LIMITED)
        {
            self.peak_settled = false;
        }
        // A lift past a wall is judged on the steer's own ticks.
        if probing {
            self.sounding.armed_until = now + sounding::ARMED_CAP_S;
        }
        self.link_kbps = Some(rate);
        let cleanup_bps = path_now.filter(|bps| bps.is_infinite()).or(completed_bps);
        let settled = now >= steer.hold_until;
        let ends = if taken_back {
            self.owed.forget()
        } else {
            self.owed.reached(rate)
        };
        if ends {
            self.drop_run();
        }
        if let Some(steer) = uncut.filter(|_| rate < current) {
            self.owe(steer, current, delivered_bps / 1_000.0, now);
        }
        let pad_sent = self
            .pad_bytes
            .saturating_sub(self.link_tick_pad.unwrap_or(self.pad_bytes));
        let content_bps = offered_bps
            .filter(|_| now > last_tick)
            .map(|offered| (offered - pad_sent as f64 * 8.0 / (now - last_tick)).max(0.0));
        let allowance_kbps = self
            .link_allowance
            .as_ref()
            .and_then(|allowance| allowance.kbps);
        let filled = settled
            && allowance_kbps.is_some_and(|kbps| {
                content_bps.is_some_and(|bps| bps >= kbps as f64 * 1000.0 * LinkAllowance::SHARE)
            });
        // path_rate remains the serialization evidence for queue detection and the established
        // uncut baseline. In a cut, actual sustained completion governs the bounded probe, but
        // an under-filled span must not refute that established capacity. Queued samples and
        // ones which carried the current allowance remain valid honest floors.
        let told = if rate < target {
            let sample_in_history = queue_s > 0.0
                || cleanup_bps.is_some_and(|bps| {
                    allowance_kbps.is_none_or(|kbps| kbps == 0 || bps >= kbps as f64 * 1000.0)
                });
            self.link_allowance
                .get_or_insert_with(LinkAllowance::default)
                .probe_tick(
                    LinkProbeTick {
                        measured_bps: cleanup_bps,
                        sample_in_history,
                        queue_s: Some(queue_s),
                        filled,
                        now,
                    },
                    target,
                    None,
                )
        } else {
            self.link_allowance
                .get_or_insert_with(LinkAllowance::default)
                .note(
                    if window.is_empty() { None } else { path_now },
                    hi_kbps,
                    None,
                )
        };
        if let Some(kbps) = told {
            encoder.update_link_rate(kbps);
        }
        let tick = ProbeTick {
            ceiling: target,
            rate,
            queue_s: Some(queue_s),
            offered_bps,
        };
        let (pad_bps, train) = self.probe_path(display_id, now, last_tick, tick, pad);
        let cc_rate = self.keep_rate(rate, now);
        let mut outcome = SteerOutcome {
            cc_rate,
            applied_kbps: None,
            pad_bps,
            train,
        };
        if rate != applied.round() {
            let why = if taken_back {
                "round trips back at the floor after held frames: the rate before the cut"
                    .to_string()
            } else if restored {
                "round trips back at the floor after a stall: the rate before it".to_string()
            } else {
                format!(
                    "round trip {least_ms:.0} ms over a {floor_ms:.0} ms floor, {:.0} kbps delivered, the server's loop {:.0} ms late",
                    delivered_bps / 1000.0,
                    self.loop_late_ms
                )
            };
            let line = format!(
                "Congestion control[{display_id}]: video bitrate {applied:.0} -> {rate:.0} kbps ({why})"
            );
            if rate < applied || restored {
                info!(target: "ws", "{line}");
            } else {
                debug!(target: "ws", "{line}");
            }
            match encoder.update_video_bitrate(rate as i64) {
                Ok(()) => outcome.applied_kbps = Some(rate as i64),
                Err(e) => {
                    warn!(target: "ws", "Congestion control could not retarget '{display_id}' ({e}).")
                }
            }
        }
        outcome
    }
}

/// The steer and its target before a cut (`DisplayLink::held_cut`).
#[derive(Clone, Debug)]
struct HeldCut {
    steer: CongestionSteer,
    kbps: f64,
    peak_settled: bool,
}

impl DisplayLink {
    /// Take in what the kernel measured of the page's round trip.
    pub fn note_kernel_rtt(&mut self, round_trip: Option<RoundTrip>, now: f64) {
        self.kernel_rtts.extend(round_trip.map(|rtt| (now, rtt)));
        while (self.kernel_rtts.front()).is_some_and(|(at, _)| now - at > KERNEL_RTT_S) {
            self.kernel_rtts.pop_front();
        }
    }

    /// Whether a queue stood on the path of late, where the kernel can tell.
    ///
    /// Frames come late behind a lost segment as they do behind a queue. A hop that holds the
    /// stream to a rate by dropping what is past it queues nothing, and what came through is what
    /// it carries, however fast a train within its allowance crosses it. Of a path past a proxy the
    /// kernel tells nothing: its round trip is far shorter than the page's. So is that of a path
    /// too short to tell the two apart.
    fn queued(&self) -> Option<bool> {
        let least_ms = self.kernel_rtts.back()?.1.least_ms;
        let over_ms = (self.kernel_rtts.iter())
            .map(|(_, rtt)| rtt.ms - rtt.least_ms)
            .fold(0.0, f64::max);
        debug!(target: "ws", "Congestion control: the kernel's round trip stood {over_ms:.0} ms at most over its least of {least_ms:.0} ms");
        let floor_ms = self.rtt_floor_ms?;
        let the_pages = floor_ms <= (2.0 * least_ms).min(least_ms + UNQUEUED_MS);
        the_pages.then_some(over_ms > UNQUEUED_MS)
    }

    /// Leave `kbps`, the target `steer` held until a queue cut it, owed (`OwedRate::cut`), but
    /// where no queue stood.
    pub(super) fn owe(&mut self, steer: CongestionSteer, kbps: f64, read_kbps: f64, now: f64) {
        if self.queued() == Some(false) {
            return;
        }
        let before = Before {
            steer,
            kbps,
            peak_settled: self.peak_settled,
            audio_kbps: 0.0,
        };
        let known = self.path_known.holds_to_bps.is_some();
        if self.owed.cut(before, read_kbps, known, now) {
            self.drop_run();
        }
    }

    /// Have the run on its way ask for nothing.
    fn drop_run(&mut self) {
        self.link_trains.run = None;
        self.link_trains.ended = None;
    }

    /// The bytes of the first train to ask the path of a target at `rate` for the one owed with.
    fn ask_owed(&mut self, rate: f64, now: f64) -> Option<usize> {
        if self.link_trains.run.is_some() {
            return None;
        }
        let run = self.owed.ask(rate, TRAIN_MOST, now)?;
        self.link_trains.ended = None;
        self.link_trains.run = Some(run);
        Some(run.bytes)
    }

    /// Take the path's answer for the rate owed, and the target it gives back.
    pub fn answer_owed(&mut self, now: f64) -> Option<f64> {
        if !self.owed.asked() {
            return None;
        }
        let late = self.link_trains.take_late();
        let ended = self.link_trains.ended.take();
        let current = self.link_kbps.unwrap_or(f64::INFINITY);
        let steer = self.link_steer.get_or_insert_default();
        let answer = self.owed.answer(ended, late, steer, current, now);
        if !matches!(answer, Answer::Awaited) {
            self.link_trains.run = None;
        }
        let Answer::Carries {
            kbps,
            crossed_kbps,
            before_kbps,
            peak_settled,
        } = answer
        else {
            return None;
        };
        info!(target: "ws", "Congestion control: video bitrate {current:.0} -> {kbps:.0} kbps (the path carries {crossed_kbps:.0} kbps once its queue is gone; {before_kbps:.0} before the cut)");
        self.peak_settled = peak_settled.unwrap_or(self.peak_settled);
        self.held_cut = None;
        self.link_kbps = Some(kbps);
        Some(kbps)
    }
}

/// What one steer tick tells the path probe.
struct ProbeTick {
    /// The display's configured target, in kbps.
    ceiling: f64,
    /// The target the steer set, in kbps.
    rate: f64,
    /// The queue the tick read.
    queue_s: Option<f64>,
    /// What the display sent over the tick, padding included; `None` where the gate held any.
    offered_bps: Option<f64>,
}

impl DisplayLink {
    /// The rate the display's page is told to keep for its next stream (`RateHold`), where
    /// `rate` has held long enough. A capped CRF display's page keeps only a peak a queue
    /// showed its path: one the padding carried to its ceiling says what its content asked of
    /// this path, not what a path carries, and a stream opened at it elsewhere would queue
    /// before a tick could read it.
    pub(super) fn keep_rate(&mut self, rate: f64, now: f64) -> Option<i64> {
        if self.capped && !self.peak_settled {
            return None;
        }
        self.link_hold.note(rate, now)
    }

    /// The padding a display's owner is to be written through the next tick, where its
    /// `PathProbe` asks for it, and the train that asks a path it does not pad whether it
    /// widened; `None` where the page never sent `_pad,1`. A capped CRF
    /// display whose peak a queue has shown its path (a landing, a cut) is padded again only
    /// once content has filled that peak: over most paths its ceiling stands past what they
    /// carry, and a probe on a timer, as a constant rate's target under its ceiling takes,
    /// would fill the path under a still screen for nothing the screen has asked for.
    ///
    /// What the display sent over the tick is taken without the padding the relay wrote
    /// through it, so the probe weighs the stream's own.
    fn probe_path(
        &mut self,
        display_id: &str,
        now: f64,
        last_tick: f64,
        tick: ProbeTick,
        pad: PadPermit,
    ) -> (Option<f64>, Option<usize>) {
        let ProbeTick {
            ceiling,
            rate,
            queue_s,
            offered_bps,
        } = tick;
        let pad_sent = self.pad_bytes;
        let pad_then = self.link_tick_pad.unwrap_or(pad_sent);
        self.link_tick_pad = Some(pad_sent);
        let span = if last_tick > 0.0 {
            now - last_tick
        } else {
            0.0
        };
        let content_bps = offered_bps
            .filter(|_| span > 0.0)
            .map(|offered| (offered - (pad_sent - pad_then) as f64 * 8.0 / span).max(0.0));
        if !pad.announced {
            return (None, None);
        }
        let held = self.link_steer.as_ref().is_some_and(|s| now < s.hold_until);
        let settled = self.capped && self.peak_settled;
        let mut bps = if settled {
            if let Some(probe) = self.link_probe.as_mut() {
                probe.padding = false;
            }
            self.sounding.rate_kbps = None;
            0.0
        } else {
            self.sound_rate(rate, ceiling, content_bps, queue_s, held, span, now)
        };
        if !pad.streaming {
            bps = 0.0;
            self.sounding.rate_kbps = None;
        }
        if (bps > 0.0) != (self.link_padding > 0.0) {
            if bps > 0.0 {
                debug!(target: "ws", "Congestion control[{display_id}]: probing the path at {rate:.0} kbps (a still screen under a cut target)");
            } else {
                let why = if queue_s.is_some_and(|q| q > 0.0) {
                    " (a queue)"
                } else {
                    ""
                };
                debug!(target: "ws", "Congestion control[{display_id}]: probe ended at {rate:.0} kbps{why}");
            }
        }
        if bps > 0.0 {
            self.sounding.armed_until = now + sounding::ARMED_S;
        }
        self.link_padding = bps;
        let clear =
            queue_s.is_some_and(|q| q <= 0.0) && !pad.paced && pad.back_s <= PathTrains::LATE_S;
        let mut train = None;
        if pad.streaming && clear && bps <= 0.0 {
            train = self.ask_owed(rate, now);
        }
        let asked = self.owed.asked();
        if let Some(steer) = self
            .link_steer
            .as_mut()
            .filter(|_| pad.streaming && !settled && !asked)
        {
            let (run, read) = self.link_trains.tick(
                steer,
                TrainTick {
                    target_kbps: rate,
                    ceiling_kbps: ceiling,
                    content_bps,
                    queue_s: queue_s.unwrap_or(0.0),
                    padded: bps > 0.0,
                    back_s: pad.back_s,
                    arrivals: false,
                    least: crate::ws::relay::PAD_CHUNK_MIN,
                    most: TRAIN_MOST,
                    now,
                },
            );
            if run.is_some() {
                self.link_trains.run = run;
                train = run.map(|run| run.bytes);
            }
            if read.is_some() {
                self.link_probe
                    .get_or_insert_with(PathProbe::default)
                    .carried(now);
            }
        }
        (Some(bps), train)
    }
}

/// What a backpressure check reaches beyond the link state: the page's socket, its relay,
/// and the display's encoder.
pub trait GateEffects {
    /// Ask the encoder for a key frame.
    fn request_idr(&mut self, cause: KeyFrameCause);
    /// The gate lifted: whether the page's relay resumes on its own (`VideoRelay::ungate`).
    fn relay_ungate(&mut self, resync: bool) -> bool;
    /// A key frame is on its way to the relay (`VideoRelay::hold_sync`).
    fn relay_hold_sync(&mut self);
    /// Write a ping behind everything sent; its counter.
    fn ping_behind(&mut self) -> u64;
    /// Whether the ping carrying `counter` is still out.
    fn ping_outstanding(&self, counter: u64) -> bool;
    /// When the newest answered ping was sent.
    fn answered(&self) -> f64;
    /// Sample the socket's gauge, pinging where due.
    fn gauge_sample(&mut self);
    /// When the page last sent anything, `None` where nothing is known.
    fn heard_at(&self) -> Option<f64>;
    /// The Prometheus gauges, for the primary.
    fn metrics(&mut self, _client_fps: f64, _rtt_ms: f64) {}
    /// Frames waiting with the page's relay behind a late path its writer paces
    /// (`ws::flight`): stream standing queued for the page, as the frames sent and not yet
    /// acked are.
    fn waiting_frames(&self) -> usize {
        0
    }
    /// Frames the page's relay left out of its paced path over the last two checks, for
    /// want of room (`ws::relay`): stream standing behind the path to the steer, as what
    /// waits is, and nothing the gate could let go.
    fn left_out_frames(&self) -> usize {
        0
    }
    /// The bytes of the frames `left_out_frames` counts, whether or not the path has room again.
    fn left_out_bytes(&self) -> usize {
        0
    }
    /// What the writer's gauge reads a path it paces delivering, in bits a second
    /// (`ws::flight`); `None` on a path that is not paced.
    fn paced_bps(&self) -> Option<f64> {
        None
    }
    /// What the page's link knows of its path (`SocketLink::path_known`).
    fn path_known(&self) -> PathKnown {
        PathKnown::default()
    }
    /// What the kernel measured of the page's round trip (`SocketLink::round_trip`).
    fn round_trip(&self) -> Option<RoundTrip> {
        None
    }
    /// How long the page's acks are held on their way back, past the least any took, in
    /// seconds: the least of the last few stamps, where they tell (`ws::flight`), an upload
    /// filling its uplink.
    fn held_back(&self) -> f64 {
        0.0
    }
}

/// What a check knows about the display beyond its link.
#[derive(Clone, Copy, Debug)]
pub struct TickInput {
    /// Whether the display's capture runs.
    pub capturing: bool,
    /// The rate the capture runs at.
    pub configured_fps: f64,
    /// Whether congestion control steers the display (`congestion_control`).
    pub steered: bool,
    pub interval_s: f64,
    pub allowed_desync_ms: f64,
    /// Whether this display feeds the Prometheus gauges.
    pub primary: bool,
}

impl DisplayLink {
    /// Update the backpressure flag, requesting an IDR when it lifts: while backpressure was
    /// active, delta frames were dropped, so the lift needs a key frame unless the client's
    /// acks caught up (`resync`) on a stream naming each frame's reference, which resumes on
    /// the frame predicting past the ones dropped.
    pub fn set_backpressure_enabled(
        &mut self,
        enabled: bool,
        resync: bool,
        now: f64,
        effects: &mut dyn GateEffects,
    ) {
        self.move_gate(enabled, resync, KeyFrameCause::GateLift, now, effects);
    }

    /// [`Self::set_backpressure_enabled`], the key frame a lift asks for counted as `cause`.
    fn move_gate(
        &mut self,
        enabled: bool,
        resync: bool,
        cause: KeyFrameCause,
        now: f64,
        effects: &mut dyn GateEffects,
    ) {
        let prev = self.backpressure_enabled;
        self.backpressure_enabled = enabled;
        if enabled != prev {
            self.gate_moved_at = now;
        }
        if enabled {
            self.stalled = false;
        }
        if enabled && !prev {
            if effects.relay_ungate(resync) {
                return;
            }
            effects.request_idr(cause);
            self.expect_key_frame(now);
            effects.relay_hold_sync();
        }
    }

    /// One backpressure check for `display_id` at `now`.
    pub fn backpressure_tick(
        &mut self,
        display_id: &str,
        input: TickInput,
        now: f64,
        effects: &mut dyn GateEffects,
    ) {
        let waited_ms = std::mem::take(&mut self.waiting_ms);
        self.waiting_stood_ms = 0.0;
        self.left_out_bps = 0.0;
        if !input.capturing {
            if !self.backpressure_enabled {
                debug!(target: "ws", "Backpressure LIFTED for '{display_id}' (video pipeline is not active).");
            }
            self.set_backpressure_enabled(true, false, now, effects);
            return;
        }
        let server_id = i64::from(self.last_sent_frame_id);
        let client_id = self.acknowledged_frame_id;
        if client_id == -1 {
            if !self.backpressure_enabled {
                debug!(target: "ws", "Backpressure LIFTED for '{display_id}' (client ACK is -1).");
            }
            self.set_backpressure_enabled(true, false, now, effects);
            self.unacked_since = None;
            self.stall_gated_at = None;
            self.start_link_window(now);
            return;
        }
        let configured_fps = if input.configured_fps > 0.0 {
            input.configured_fps
        } else {
            60.0
        };
        let client_fps = self.estimate_client_fps(client_id, configured_fps, now);
        if input.primary {
            effects.metrics(client_fps, self.smoothed_rtt);
        }
        // Circular distance, so the suspicious-gap test is not tripped at the uint16 wrap.
        let wrapped = (server_id - client_id).rem_euclid(MAX_UINT16_FRAME_ID + 1);
        if wrapped > FRAME_ID_SUSPICIOUS_GAP_THRESHOLD {
            self.set_backpressure_enabled(true, false, now, effects);
            self.unacked_since = None;
            self.stall_gated_at = None;
            return;
        }
        if !self.has_sent_any_frame {
            return;
        }
        let acked_sent_at = self.acked_sent_at;
        let frame_desync = match acked_sent_at {
            None => wrapped as f64,
            Some(at) => self.sent_timestamps.iter().filter(|e| e.1 > at).count() as f64,
        } + effects.waiting_frames() as f64;
        // What waits with the relay is the stream's queue to the steer as well, once it has
        // stood through two checks, and so is what the relay left out for want of room.
        self.waiting_ms = (effects.waiting_frames() + effects.left_out_frames()) as f64
            / client_fps.max(1.0)
            * 1000.0;
        self.left_out_bps =
            effects.left_out_bytes() as f64 * 8.0 / (2.0 * input.interval_s.max(f64::EPSILON));
        self.paced_bps = effects.paced_bps();
        self.path_known = effects.path_known();
        self.note_kernel_rtt(effects.round_trip(), now);
        self.page_heard_at = effects.heard_at();
        self.waiting_stood_ms = waited_ms.min(self.waiting_ms);
        let allowed_desync_frames = input.allowed_desync_ms / 1000.0 * client_fps;
        let floor_ms = self.rtt_floor_ms.unwrap_or(0.0);
        // The frames sent while the newest ack was on its way are not behind: over the round
        // trip's least, and over what its way back held it past that, by the page's stamp.
        let on_its_way = floor_ms / 1000.0 + effects.held_back();
        let effective_desync_frames = frame_desync - on_its_way * client_fps;
        let unanswered_for = self.unacked_since.map(|s| now - s).unwrap_or(0.0);
        let over = !self.key_frame_pending(now, effects.answered())
            && effective_desync_frames > allowed_desync_frames
            && now - self.resumed_at >= STILL_RESUME_GRACE_SECONDS;
        let over_at = self.queue_over_at;
        self.queue_over_at = if over { Some(now) } else { None };
        let over_since = if over_at.is_some() {
            self.queue_over_since.unwrap_or(now)
        } else {
            now
        };
        self.queue_over_since = if over { Some(over_since) } else { None };
        let acked_at = self.acked_at;
        let delivering = now - acked_at <= BACKPRESSURE_ACK_HOLD_S;
        if over && over_at.is_none() {
            self.hold_ping = Some(effects.ping_behind());
        }
        let ping_out = self
            .hold_ping
            .is_some_and(|counter| effects.ping_outstanding(counter));
        let heard_at = effects.heard_at().unwrap_or(now);
        let page_silent = now - heard_at >= input.interval_s;
        let holding = now - acked_at >= input.interval_s
            && (ping_out || page_silent)
            && now - over_since < PATH_HOLD_MAX_S;
        let standing = over
            && (!self.backpressure_enabled
                || (!holding
                    && ((!input.steered && delivering)
                        || over_at.is_some_and(|at| now - at <= 1.5 * input.interval_s))));

        if unanswered_for > STALLED_CLIENT_TIMEOUT_SECONDS {
            self.desync_gated = None;
            let gated_at = self.stall_gated_at;
            if self.backpressure_enabled || gated_at.is_none() {
                if self.backpressure_enabled {
                    self.gate_counts.stalled += 1;
                    warn!(target: "ws", "Client stall for '{display_id}': no ACK in {unanswered_for:.1}s since the last frame sent. Forcing backpressure.");
                }
                self.stall_gated_at = Some(now);
                self.stalled = true;
                self.set_backpressure_enabled(false, false, now, effects);
            } else if gated_at.is_some_and(|at| now - at >= STALLED_CLIENT_REPROBE_SECONDS) {
                self.gate_counts.reprobed_stall += 1;
                info!(target: "ws", "Re-probing stalled client for '{display_id}': reopening on an IDR.");
                self.stall_gated_at = None;
                self.unacked_since = None;
                self.move_gate(true, false, KeyFrameCause::Reprobe, now, effects);
            }
        } else if standing {
            self.stall_gated_at = None;
            let mut gate = self.desync_gated;
            if self.backpressure_enabled || gate.is_none() {
                if self.backpressure_enabled {
                    self.gate_counts.triggered += 1;
                    warn!(target: "ws", "Backpressure TRIGGERED for '{display_id}'. S:{server_id}, C:{client_id} (EffDesync:{effective_desync_frames:.1}f > Allowed:{allowed_desync_frames:.1}f; path {}, page heard {:.1} s ago).",
                        if ping_out { "holding" } else { "delivered" }, now - heard_at);
                }
                // The pong to a ping written behind the last frame says it all arrived.
                gate = Some(DesyncGate {
                    acked: acked_sent_at,
                    since: now,
                    pinged: now,
                    delivered: None,
                });
                effects.gauge_sample();
            } else if let Some(g) = gate.as_mut()
                && g.acked != acked_sent_at
            {
                g.acked = acked_sent_at;
                g.since = now;
            }
            if let Some(g) = gate.as_mut()
                && g.delivered.is_none()
                && (now - g.pinged >= SEND_STALL_SECONDS || effects.answered() >= g.pinged)
            {
                g.delivered = Some(now);
            }
            self.desync_gated = gate;
            let reprobe = self.unacked_since.is_none()
                && gate.is_some_and(|g| {
                    g.delivered
                        .is_some_and(|d| now - g.since.max(d) >= STALLED_CLIENT_REPROBE_SECONDS)
                });
            if reprobe {
                let since = gate.map(|g| g.since).unwrap_or(now);
                self.gate_counts.reprobed_desync += 1;
                info!(target: "ws", "Re-probing desynced client for '{display_id}': no ack past {client_id} in {:.1}s; reopening on an IDR.", now - since);
                self.desync_gated = None;
                self.sent_timestamps.clear();
                self.acked_sent_at = Some(now);
                self.move_gate(true, false, KeyFrameCause::Reprobe, now, effects);
            } else {
                self.set_backpressure_enabled(false, false, now, effects);
            }
        } else {
            self.stall_gated_at = None;
            self.desync_gated = None;
            if !self.backpressure_enabled {
                self.gate_counts.lifted += 1;
                info!(target: "ws", "Backpressure LIFTED for '{display_id}'. S:{server_id}, C:{client_id} (EffDesync:{effective_desync_frames:.1}f <= Allowed:{allowed_desync_frames:.1}f).");
            }
            // A frame dropped during the stall would have closed the relay's rows, and a capture
            // that stands for the gate gives it none.
            self.set_backpressure_enabled(true, !self.stalled, now, effects);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::steer::START_KBPS;
    use std::cell::RefCell;
    use std::rc::Rc;

    const NOW: f64 = 1000.0;

    fn state(sent_ms_ago: &[(u16, f64)]) -> DisplayLink {
        let mut link = DisplayLink::new();
        for (fid, ms) in sent_ms_ago {
            link.sent_timestamps
                .push_back((*fid, NOW - ms / 1000.0, 1000));
        }
        link
    }

    /// A frame that went out before the pong says how far the path still carries the rate the page
    /// kept: a wide path takes twice the rate in force, a narrowed one no more than it carries, and
    /// a frame of a few hundred bytes leaves it to the next. A lower rate is taken with the pong. A
    /// ping held up while the page loaded is no floor, so the frame that shows it is not read as
    /// crossing at once; and once the steer met a queue the kept rate is forgotten.
    #[test]
    fn a_kept_rate_behind_a_frame_is_taken_as_far_as_its_crossing_shows() {
        let opened = |kept: f64, ping_ms: f64| {
            let mut link = DisplayLink::new();
            link.link_kbps = Some(4000.0);
            link.kept_kbps = Some(kept);
            link.note_send(1, 20_000, 10.0);
            (link.seed_floor(ping_ms, 10.1), link)
        };
        let ack = |link: &mut DisplayLink, id: u16, sent: f64, rtt_ms: f64| {
            link.note_ack(id, 0.0, sent + rtt_ms / 1000.0);
            link.take_kept().map(f64::round)
        };
        let (taken, link) = opened(2000.0, 200.0);
        assert_eq!((taken, link.link_kbps), (Some(2000.0), Some(2000.0)));

        // 20 kB in 2 ms, in 20 ms (8 Mbit/s), and in 160 ms (1 Mbit/s).
        for (kept, crossing_ms, shown) in [
            (6_000.0, 2.0, Some(6_000.0)),
            (50_000.0, 2.0, Some(8_000.0)),
            (50_000.0, 20.0, Some(6_800.0)),
            (50_000.0, 160.0, None),
        ] {
            let (taken, mut link) = opened(kept, 200.0);
            assert_eq!((taken, link.link_kbps), (None, Some(4000.0)));
            assert_eq!(ack(&mut link, 1, 10.0, 200.0 + crossing_ms), shown);
            // Where that frame showed no more than the start, a later one may.
            link.note_send(2, 20_000, 11.0);
            let later = shown.is_none().then_some(8_000.0);
            assert_eq!(ack(&mut link, 2, 11.0, 202.0), later, "{shown:?}");
        }

        let (_, mut link) = opened(50_000.0, 500.0);
        assert_eq!(ack(&mut link, 1, 10.0, 360.0), None, "the ping was held up");
        link.note_send(2, 20_000, 11.0);
        assert_eq!(ack(&mut link, 2, 11.0, 520.0), None);

        let (_, mut link) = opened(50_000.0, 200.0);
        link.note_send(2, 500, 11.0);
        assert_eq!(ack(&mut link, 2, 11.0, 200.0), None, "too small to tell");
        link.link_kbps = Some(9_000.0);
        link.note_send(4, 20_000, 11.5);
        assert_eq!(ack(&mut link, 4, 11.5, 202.0), None, "the steer was faster");

        let (_, mut link) = opened(50_000.0, 200.0);
        link.link_steer.insert(CongestionSteer::default()).met_queue = true;
        link.note_send(3, 20_000, 12.0);
        assert_eq!(ack(&mut link, 3, 12.0, 202.0), None, "a queue was met");
        assert_eq!(link.kept_kbps, None);
    }

    /// What a capped display's frames asked for of late is read off its largest delta frame
    /// within the last `PACED_DEPTH_HOLD_S` to twice that: a key frame counts not at all, and
    /// two holds of still screen let it go while the peak's own window keeps it.
    #[test]
    fn a_recent_frame_is_let_go_after_two_holds_of_still_screen() {
        let mut link = DisplayLink::default();
        link.note_frame(1, 40_000, false, 100.0);
        link.note_frame(2, 90_000, true, 101.0);
        link.note_frame(3, 10_000, false, 105.0);
        assert_eq!(link.recent_frame(105.0), 40_000);
        assert_eq!(link.asked_kbps(105.0, 60.0), 19_200.0);
        link.note_frame(4, 5_000, false, 111.0);
        assert_eq!(link.recent_frame(115.0), 40_000, "the hold before");
        assert_eq!(
            link.recent_frame(125.0),
            5_000,
            "past it, the frame of this hold"
        );
        assert_eq!(link.recent_frame(131.0), 0, "two holds of still screen");
        assert_eq!(link.largest_frame(), 40_000, "the peak keeps it");
        link.note_frame(5, 2_000, false, 140.0);
        assert_eq!(link.recent_frame(140.0), 2_000);
    }

    #[test]
    fn an_ack_yields_the_round_trip_less_its_hold() {
        let mut ds = state(&[(7, 80.0)]);
        ds.note_ack(7, 10.0, NOW);
        assert!((ds.rtt_floor_ms.unwrap() - 70.0).abs() <= 5.0);
        assert!(!ds.sent_timestamps.iter().any(|e| e.0 == 7));
    }

    #[test]
    fn an_ack_held_past_its_send_is_an_earlier_frames() {
        let mut ds = state(&[(7, 20.0)]);
        assert!(
            ds.note_ack(7, 5000.0, NOW),
            "a stale ack, said once a minute"
        );
        assert!(ds.note_ack(7, 6000.0, NOW));
        assert_eq!(ds.rtt_floor_ms, None, "no round trip of 0");
        assert!(
            ds.sent_timestamps.iter().any(|e| e.0 == 7),
            "the send waits for its own ack"
        );
        assert_eq!(ds.acked_at, 0.0);
        assert_eq!(ds.acknowledged_frame_id, 7, "the client is alive");
        ds.note_ack(7, 2.0, NOW);
        assert!((ds.rtt_floor_ms.unwrap() - 18.0).abs() <= 5.0);
    }

    #[test]
    fn a_hold_rounded_past_a_loopback_round_trip_still_counts() {
        let mut ds = state(&[(3, 0.2)]);
        ds.note_ack(3, 1.0, NOW);
        assert_eq!(ds.rtt_floor_ms, Some(0.0));
    }

    /// The gate's reach into the socket and encoder:
    /// a browser answers a ping once everything written before it arrived, at once, or once a
    /// path holding the stream lets it through.
    #[derive(Default)]
    struct Fake {
        holding: bool,
        held: Vec<u64>,
        next_ping: u64,
        answered: f64,
        pending: Vec<u64>,
        heard_at: Option<f64>,
        idrs: usize,
        now: f64,
        waiting: usize,
        left_out: usize,
        held_back: f64,
        resyncs: Vec<bool>,
    }

    impl Fake {
        fn hold(&mut self, holding: bool) {
            self.holding = holding;
            if !holding {
                for counter in std::mem::take(&mut self.held) {
                    self.pending.retain(|c| *c != counter);
                    self.answered = self.answered.max(self.now);
                }
            }
        }
    }

    impl GateEffects for Fake {
        fn request_idr(&mut self, _cause: KeyFrameCause) {
            self.idrs += 1;
        }
        fn relay_ungate(&mut self, resync: bool) -> bool {
            self.resyncs.push(resync);
            false
        }
        fn relay_hold_sync(&mut self) {}
        fn ping_behind(&mut self) -> u64 {
            let counter = self.next_ping;
            self.next_ping += 1;
            if self.holding {
                self.held.push(counter);
                self.pending.push(counter);
            } else {
                self.answered = self.answered.max(self.now);
            }
            counter
        }
        fn ping_outstanding(&self, counter: u64) -> bool {
            self.next_ping <= counter || self.pending.contains(&counter)
        }
        fn answered(&self) -> f64 {
            self.answered
        }
        fn gauge_sample(&mut self) {}
        fn heard_at(&self) -> Option<f64> {
            self.heard_at
        }
        fn waiting_frames(&self) -> usize {
            self.waiting
        }
        fn left_out_frames(&self) -> usize {
            self.left_out
        }
        fn held_back(&self) -> f64 {
            self.held_back
        }
    }

    const FPS: f64 = 60.0;
    const FLOOR_MS: f64 = 30.0;
    const INTERVAL: f64 = BACKPRESSURE_CHECK_INTERVAL_S;

    /// Whether the gate is open after each check, the n-th check seeing `script[n]` ms of
    /// stream standing in flight past the floor. Acks standing still over the allowance are
    /// held by `page`: "path" holds the stream, pings and all; "silent" is the page's thread
    /// stalled; "heartbeat" a client that keeps sending but acks nothing new.
    fn gate_states(script: &[f64], steered: bool, acks_moving: bool, page: &str) -> Vec<bool> {
        let mut link = DisplayLink::new();
        link.acknowledged_frame_id = 100;
        link.last_sent_frame_id = 100;
        link.has_sent_any_frame = true;
        link.rtt_floor_ms = Some(FLOOR_MS);
        let mut fake = Fake {
            now: 1000.0,
            ..Default::default()
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered,
            interval_s: INTERVAL,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut clock = 1000.0;
        let mut seen = Vec::new();
        for ms in script {
            clock += INTERVAL;
            fake.now = clock;
            let in_flight = ((FLOOR_MS + ms) / 1000.0 * FPS).round() as usize;
            link.acked_sent_at = Some(clock - 1.0);
            link.sent_timestamps = (0..in_flight)
                .map(|i| (101 + i as u16, clock - 0.9 + i as f64 / 1000.0, 20000))
                .collect();
            link.last_sent_frame_id = 100 + in_flight as u16;
            link.acked_at = if acks_moving { clock } else { clock - 1.0 };
            let held = !acks_moving && *ms > BACKPRESSURE_ALLOWED_DESYNC_MS;
            fake.hold(held && page == "path");
            fake.heard_at = Some(if held && page == "silent" {
                clock - 1.0
            } else {
                clock
            });
            link.backpressure_tick("primary", input, clock, &mut fake);
            seen.push(link.backpressure_enabled);
        }
        seen
    }

    /// `gate_states` for a steered display whose path is late and paced: two frames past the
    /// floor are in flight at every check, acked as they arrive, and the n-th check finds
    /// `script[n]` ms of stream waiting with the relay.
    fn gate_states_paced(script: &[f64]) -> Vec<bool> {
        let mut link = DisplayLink::new();
        link.acknowledged_frame_id = 100;
        link.last_sent_frame_id = 100;
        link.has_sent_any_frame = true;
        link.rtt_floor_ms = Some(FLOOR_MS);
        let mut fake = Fake {
            now: 1000.0,
            ..Default::default()
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered: true,
            interval_s: INTERVAL,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut clock = 1000.0;
        let mut seen = Vec::new();
        for ms in script {
            clock += INTERVAL;
            fake.now = clock;
            let in_flight = (FLOOR_MS / 1000.0 * FPS).round() as usize + 2;
            link.acked_sent_at = Some(clock - 1.0);
            link.sent_timestamps = (0..in_flight)
                .map(|i| (101 + i as u16, clock - 0.9 + i as f64 / 1000.0, 20000))
                .collect();
            link.last_sent_frame_id = 100 + in_flight as u16;
            link.acked_at = clock;
            fake.heard_at = Some(clock);
            fake.waiting = (ms / 1000.0 * FPS).round() as usize;
            link.backpressure_tick("primary", input, clock, &mut fake);
            seen.push(link.backpressure_enabled);
        }
        seen
    }

    /// `gate_states` for a steered display whose acks keep coming, each `back_ms` late on
    /// its way back by the page's stamps: every check finds `ms` of stream sent past the
    /// newest acked frame and the floor.
    fn gate_states_held_back(ms: f64, back_ms: f64, checks: usize) -> Vec<bool> {
        let mut link = DisplayLink::new();
        link.acknowledged_frame_id = 100;
        link.last_sent_frame_id = 100;
        link.has_sent_any_frame = true;
        link.rtt_floor_ms = Some(FLOOR_MS);
        let mut fake = Fake {
            now: 1000.0,
            held_back: back_ms / 1000.0,
            ..Default::default()
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered: true,
            interval_s: INTERVAL,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut clock = 1000.0;
        let mut seen = Vec::new();
        for _ in 0..checks {
            clock += INTERVAL;
            fake.now = clock;
            let in_flight = ((FLOOR_MS + ms) / 1000.0 * FPS).round() as usize;
            link.acked_sent_at = Some(clock - 2.0);
            link.sent_timestamps = (0..in_flight)
                .map(|i| (101 + i as u16, clock - 1.9 + i as f64 / 1000.0, 20000))
                .collect();
            link.last_sent_frame_id = 100 + in_flight as u16;
            link.acked_at = clock;
            fake.heard_at = Some(clock);
            link.backpressure_tick("primary", input, clock, &mut fake);
            seen.push(link.backpressure_enabled);
        }
        seen
    }

    /// What the way back held an ack is none of its frame's round trip: the steer reads the
    /// path's, whatever fills the page's uplink.
    #[test]
    fn a_round_trip_is_less_what_the_way_back_held_its_ack() {
        let mut link = DisplayLink::new();
        link.note_send(1, 1000, 10.0);
        link.note_ack_held_back(1, 5.0, 0.0, 10.03);
        assert!(
            (link.smoothed_rtt - 25.0).abs() < 1e-6,
            "{}",
            link.smoothed_rtt
        );
        link.note_send(2, 1000, 11.0);
        link.note_ack_held_back(2, 5.0, 1000.0, 12.03);
        assert!(
            (link.smoothed_rtt - 25.0).abs() < 1e-6,
            "{}",
            link.smoothed_rtt
        );
        assert!(
            link.rtt_floor_ms
                .is_some_and(|floor| (floor - 25.0).abs() < 1e-6)
        );
        // A hold read longer than the ack took leaves the least round trip where it was,
        // and one read before any round trip is known takes nothing off.
        link.note_send(3, 1000, 13.0);
        link.note_ack_held_back(3, 5.0, 400.0, 13.03);
        assert!(
            link.rtt_floor_ms
                .is_some_and(|floor| (floor - 25.0).abs() < 1e-6)
        );
        let mut link = DisplayLink::new();
        link.note_send(1, 1000, 10.0);
        link.note_ack_held_back(1, 5.0, 400.0, 10.03);
        assert!(
            link.rtt_floor_ms
                .is_some_and(|floor| (floor - 25.0).abs() < 1e-6)
        );
    }

    /// Frames sent while the page's acks are held on their way back (an upload filling its
    /// uplink) have reached the page as the ones before them did: the gate stays open on
    /// what it shuts on where the same frames stand in the path, and still shuts on what
    /// the hold does not explain.
    #[test]
    fn the_gate_counts_no_frame_whose_ack_is_only_held_on_its_way_back() {
        let standing = gate_states_held_back(400.0, 0.0, 4);
        assert_eq!(&standing[..2], &[true, false], "{standing:?}");
        let held = gate_states_held_back(400.0, 300.0, 4);
        assert!(held.iter().all(|o| *o), "{held:?}");
        let both = gate_states_held_back(700.0, 300.0, 4);
        assert_eq!(&both[..2], &[true, false], "{both:?}");
    }

    /// Frames a late path's pacing keeps with the relay stand queued for the page as the ones
    /// in flight do: the gate shuts on them at the second check and lifts once they are gone.
    #[test]
    fn the_gate_counts_the_frames_a_paced_path_keeps_waiting() {
        let none = gate_states_paced(&[0.0, 0.0, 0.0]);
        assert!(none.iter().all(|o| *o), "{none:?}");
        let moment = gate_states_paced(&[0.0, 300.0, 0.0, 0.0]);
        assert!(moment.iter().all(|o| *o), "{moment:?}");
        let standing = gate_states_paced(&[0.0, 300.0, 300.0, 300.0, 0.0, 0.0]);
        assert_eq!(&standing[..3], &[true, true, false], "{standing:?}");
        assert_eq!(&standing[3..], &[false, true, true], "{standing:?}");
    }

    /// What waits with the relay behind a paced path is kept for the steer as the least of
    /// two checks on end: a backlog that stood, not one check's.
    #[test]
    fn what_waits_with_the_relay_is_the_steers_once_it_stood_through_two_checks() {
        let mut link = DisplayLink::new();
        link.acknowledged_frame_id = 100;
        link.last_sent_frame_id = 100;
        link.has_sent_any_frame = true;
        link.rtt_floor_ms = Some(FLOOR_MS);
        let mut fake = Fake {
            now: 1000.0,
            ..Default::default()
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered: true,
            interval_s: INTERVAL,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut stood = Vec::new();
        for (n, waiting) in [0usize, 6, 9, 3, 0].into_iter().enumerate() {
            let clock = 1000.0 + (n + 1) as f64 * INTERVAL;
            fake.now = clock;
            fake.waiting = waiting;
            link.acked_at = clock;
            fake.heard_at = Some(clock);
            link.backpressure_tick("primary", input, clock, &mut fake);
            stood.push((link.waiting_stood_ms / 1000.0 * FPS).round() as usize);
        }
        assert_eq!(stood, vec![0, 0, 6, 3, 0]);
    }

    /// What the relay left out of a paced path for want of room stands behind it as what
    /// waits does, to the steer; the gate has nothing of it to let go, and stays open over a
    /// run of any length.
    #[test]
    fn what_the_relay_left_out_is_the_steers_queue_and_none_of_the_gates() {
        let mut link = DisplayLink::new();
        link.acknowledged_frame_id = 100;
        link.last_sent_frame_id = 100;
        link.has_sent_any_frame = true;
        link.rtt_floor_ms = Some(FLOOR_MS);
        let mut fake = Fake {
            now: 1000.0,
            ..Default::default()
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered: true,
            interval_s: INTERVAL,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut stood = Vec::new();
        for (n, (waiting, left_out)) in [(0usize, 0usize), (1, 5), (0, 60), (1, 4), (0, 0)]
            .into_iter()
            .enumerate()
        {
            let clock = 1000.0 + (n + 1) as f64 * INTERVAL;
            fake.now = clock;
            fake.waiting = waiting;
            fake.left_out = left_out;
            link.acked_at = clock;
            fake.heard_at = Some(clock);
            link.backpressure_tick("primary", input, clock, &mut fake);
            stood.push((link.waiting_stood_ms / 1000.0 * FPS).round() as usize);
            assert!(link.backpressure_enabled, "check {n}");
        }
        assert_eq!(stood, vec![0, 0, 6, 5, 0]);
        assert_eq!(link.gate_counts.triggered, 0);
    }

    #[test]
    fn the_gate_shuts_on_a_queue_that_stands_not_on_a_moment() {
        let moment = gate_states(&[0.0, 300.0, 0.0, 0.0], true, false, "path");
        assert!(
            moment.iter().all(|o| *o),
            "a moment's hold leaves the gate open: {moment:?}"
        );
        let recurring = gate_states(&[300.0, 0.0, 300.0, 0.0, 300.0, 0.0], true, false, "path");
        assert!(recurring.iter().all(|o| *o), "{recurring:?}");
        let standing = gate_states(&[0.0, 300.0, 300.0, 300.0, 0.0, 0.0], true, true, "path");
        assert_eq!(&standing[..3], &[true, true, false], "{standing:?}");
        assert_eq!(&standing[3..], &[false, true, true], "{standing:?}");
        let hold = gate_states(
            &[0.0, 300.0, 300.0, 300.0, 300.0, 300.0, 0.0, 0.0],
            true,
            false,
            "path",
        );
        let over_checks = (PATH_HOLD_MAX_S / INTERVAL).round() as usize;
        assert!(
            hold[..=over_checks].iter().all(|o| *o) && !hold[over_checks + 1],
            "{hold:?}"
        );
        assert!(hold[hold.len() - 1], "{hold:?}");
        assert!(
            gate_states(&[100.0, 150.0, 200.0, 150.0], true, false, "path")
                .iter()
                .all(|o| *o)
        );
        let delivered = gate_states(&[0.0, 300.0, 0.0], false, true, "path");
        assert_eq!(delivered, vec![true, false, true]);
        let held = gate_states(&[0.0, 300.0, 0.0, 0.0], false, false, "path");
        assert!(held.iter().all(|o| *o), "{held:?}");
        let silent = gate_states(
            &[0.0, 300.0, 300.0, 300.0, 300.0, 300.0, 0.0, 0.0],
            true,
            false,
            "silent",
        );
        assert!(
            silent[..=over_checks].iter().all(|o| *o) && !silent[over_checks + 1],
            "{silent:?}"
        );
        let beating = gate_states(
            &[0.0, 300.0, 300.0, 300.0, 0.0, 0.0],
            true,
            false,
            "heartbeat",
        );
        assert_eq!(&beating[..3], &[true, true, false], "{beating:?}");
        let still_held = gate_states(&[0.0, 300.0, 300.0, 0.0], false, false, "path");
        assert!(still_held.iter().all(|o| *o), "{still_held:?}");
        let stuck = gate_states(
            &[0.0, 300.0, 300.0, 300.0, 300.0, 300.0, 0.0],
            false,
            false,
            "path",
        );
        assert!(
            stuck[..=over_checks].iter().all(|o| *o) && !stuck[over_checks + 1],
            "{stuck:?}"
        );
    }

    /// The gate's reach, over a stand-in link delivering frames and pings in the order they were
    /// written, each after the bytes ahead of it crossed at `rate` bytes a second (instant at 0),
    /// on a virtual clock.
    #[derive(Default)]
    struct Sim {
        rate: f64,
        free_at: f64,
        now: f64,
        next_ping: u64,
        pings: Vec<(f64, f64, u64)>,
        pending: Vec<u64>,
        answered: f64,
        idrs: usize,
        /// The requests a re-probe made.
        reprobe_idrs: u32,
    }

    impl Sim {
        fn carry(&mut self, size: usize) -> f64 {
            self.free_at = self.free_at.max(self.now)
                + if self.rate > 0.0 {
                    size as f64 / self.rate
                } else {
                    0.0
                };
            self.free_at
        }

        fn advance(&mut self, now: f64) {
            self.now = now;
            let (due, later): (Vec<_>, Vec<_>) =
                self.pings.drain(..).partition(|(at, ..)| *at <= now);
            self.pings = later;
            for (_, sent, counter) in due {
                self.pending.retain(|c| *c != counter);
                self.answered = self.answered.max(sent);
            }
        }
    }

    impl GateEffects for Sim {
        fn request_idr(&mut self, cause: KeyFrameCause) {
            self.idrs += 1;
            if cause == KeyFrameCause::Reprobe {
                self.reprobe_idrs += 1;
            }
        }
        fn relay_ungate(&mut self, _resync: bool) -> bool {
            false
        }
        fn relay_hold_sync(&mut self) {}
        fn ping_behind(&mut self) -> u64 {
            let counter = self.next_ping;
            self.next_ping += 1;
            let at = self.carry(0);
            let sent = self.now;
            self.pending.push(counter);
            self.pings.push((at, sent, counter));
            counter
        }
        fn ping_outstanding(&self, counter: u64) -> bool {
            self.next_ping <= counter || self.pending.contains(&counter)
        }
        fn answered(&self) -> f64 {
            self.answered
        }
        fn gauge_sample(&mut self) {
            self.ping_behind();
        }
        fn heard_at(&self) -> Option<f64> {
            None
        }
    }

    /// A page acking the newest frame it can use, from `freeze_at` on: `frozen` holds the ack and
    /// repeats it every second; `keygate` does so until a key frame arrives; `silent` sends
    /// nothing; `slow` acks what it received `lag` seconds ago; `live` the newest to arrive.
    struct Page {
        mode: &'static str,
        freeze_at: f64,
        lag: f64,
        usable: Option<u16>,
        frames: VecDeque<(f64, u16)>,
        recovered_at: Option<f64>,
        last_sent: (Option<u16>, f64),
    }

    impl Page {
        fn frame(&mut self, now: f64, fid: u16, key: bool) {
            let frozen = now >= self.freeze_at;
            if self.mode == "slow" {
                self.frames.push_back((now, fid));
            } else if !frozen || !["frozen", "keygate", "silent"].contains(&self.mode) {
                self.usable = Some(fid);
            } else if self.mode == "keygate" && (key || self.recovered_at.is_some()) {
                self.recovered_at.get_or_insert(now);
                self.usable = Some(fid);
            }
        }

        fn ack(&mut self, now: f64) -> Option<u16> {
            if self.mode == "silent" && now >= self.freeze_at {
                return None;
            }
            if self.mode == "slow" {
                let lag = if now >= self.freeze_at { self.lag } else { 0.0 };
                while self.frames.front().is_some_and(|f| f.0 <= now - lag) {
                    self.usable = self.frames.pop_front().map(|f| f.1);
                }
            }
            let usable = self.usable?;
            if Some(usable) != self.last_sent.0 || now - self.last_sent.1 >= 1.0 {
                self.last_sent = (Some(usable), now);
                return Some(usable);
            }
            None
        }
    }

    struct Played {
        link: DisplayLink,
        sim: Sim,
        page: Page,
        produced: u32,
        sent: u32,
        idrs_sent: u32,
        longest_closed: f64,
    }

    /// What a run's page and path do.
    #[derive(Clone, Copy)]
    struct PathPlan {
        freeze_at: f64,
        lag: f64,
        rate: f64,
        big_at: f64,
        big: usize,
        key_size: usize,
    }

    impl Default for PathPlan {
        fn default() -> Self {
            PathPlan {
                freeze_at: 1.0,
                lag: 0.0,
                rate: 0.0,
                big_at: -1.0,
                big: 0,
                key_size: 0,
            }
        }
    }

    /// Run the gate for `seconds` with the capture producing 60 frames a second. The fan-out sends
    /// a frame only while the gate is open; after every lift it sends from the key frame the lift
    /// asked for, of `key_size` bytes where given; the first frame sent `big_at` seconds in is a
    /// key frame of `big` bytes.
    fn play(mode: &'static str, seconds: f64, path: PathPlan) -> Played {
        let PathPlan {
            freeze_at,
            lag,
            rate,
            big_at,
            mut big,
            key_size,
        } = path;
        const TICK: f64 = 0.05;
        const FPS: f64 = 60.0;
        let start = 1000.0;
        let mut link = DisplayLink::new();
        let mut sim = Sim {
            rate,
            now: start,
            ..Default::default()
        };
        let mut page = Page {
            mode,
            freeze_at: start + freeze_at,
            lag,
            usable: None,
            frames: VecDeque::new(),
            recovered_at: None,
            last_sent: (None, 0.0),
        };
        let input = TickInput {
            capturing: true,
            configured_fps: FPS,
            steered: false,
            interval_s: TICK,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: false,
        };
        let mut in_flight: VecDeque<(f64, u16, bool)> = VecDeque::new();
        let (mut next_frame, mut next_tick, mut last_ack) = (start, start + TICK, 0.0);
        let (mut fid, mut produced, mut sent, mut idrs_sent, mut idrs_seen) = (0u16, 0, 0, 0, 0);
        let mut gated_since: Option<f64> = None;
        let mut longest_closed = 0.0f64;
        let mut now = start;
        while now - start < seconds {
            sim.advance(now);
            if now >= next_frame {
                next_frame += 1.0 / FPS;
                fid = fid.wrapping_add(1);
                produced += 1;
                let open = link.backpressure_enabled;
                if !open && gated_since.is_none() {
                    gated_since = Some(now);
                }
                if open && let Some(since) = gated_since.take() {
                    longest_closed = longest_closed.max(now - since);
                }
                if open {
                    let mut size = 2000;
                    let mut key = sim.idrs > idrs_seen;
                    idrs_seen = sim.idrs;
                    if big > 0 && big_at >= 0.0 && now - start >= big_at {
                        size = big;
                        key = true;
                        big = 0;
                    } else if key && key_size > 0 {
                        size = key_size;
                    }
                    let behind_it = link.note_send(fid, size, now);
                    idrs_sent += u32::from(key);
                    in_flight.push_back((sim.carry(size), fid, key));
                    if behind_it {
                        sim.gauge_sample();
                    }
                    sent += 1;
                }
            }
            while in_flight.front().is_some_and(|f| f.0 <= now) {
                if let Some((_, rfid, rkey)) = in_flight.pop_front() {
                    page.frame(now, rfid, rkey);
                }
            }
            if now - last_ack >= 0.05 {
                last_ack = now;
                if let Some(id) = page.ack(now) {
                    link.note_ack(id, 0.0, now);
                }
            }
            if now >= next_tick {
                next_tick += TICK;
                link.backpressure_tick("primary", input, now, &mut sim);
            }
            now += 0.004;
        }
        if let Some(since) = gated_since {
            longest_closed = longest_closed.max(now - since);
        }
        Played {
            link,
            sim,
            page,
            produced,
            sent,
            idrs_sent,
            longest_closed,
        }
    }

    #[test]
    fn the_wait_of_a_shut_gate_is_no_still_screen() {
        let mut link = DisplayLink::new();
        link.note_produced(10.0);
        let resumed = link.resumed_at;
        link.backpressure_enabled = false;
        link.note_produced(12.1);
        assert!(
            (link.resumed_at - resumed).abs() < f64::EPSILON,
            "it waited"
        );
        link.backpressure_enabled = true;
        link.note_produced(14.2);
        assert!(
            (link.resumed_at - 14.2).abs() < f64::EPSILON,
            "it was still"
        );
    }

    #[test]
    fn a_frame_that_waited_for_its_path_is_no_resume() {
        let mut link = DisplayLink::new();
        link.note_produced(10.0);
        let resumed = link.resumed_at;
        link.note_waiting(11.9);
        link.note_produced(12.1);
        assert!(
            (link.resumed_at - resumed).abs() < f64::EPSILON,
            "it waited"
        );
        link.note_waiting(12.3);
        link.note_produced(14.2);
        assert!(
            (link.resumed_at - 14.2).abs() < f64::EPSILON,
            "the path had room, and the screen was still"
        );
    }

    #[test]
    fn a_frozen_ack_costs_a_key_frame_per_reprobe_not_a_stream() {
        let p = play("frozen", 8.0, PathPlan::default());
        let c = p.link.gate_counts;
        assert!(c.triggered >= 1, "a frozen ack closes the gate");
        assert!(
            c.reprobed_desync >= 2 && p.sim.idrs as u32 >= c.reprobed_desync,
            "{c:?}, {} IDRs",
            p.sim.idrs
        );
        assert_eq!(
            p.sim.reprobe_idrs, c.reprobed_desync,
            "each re-probe asks for one key frame, counted as a re-probe's"
        );
        assert!(
            p.longest_closed <= STALLED_CLIENT_REPROBE_SECONDS + 4.0 * 0.05 + 0.3,
            "closed {:.2} s",
            p.longest_closed
        );
        let share = f64::from(p.sent) / f64::from(p.produced);
        assert!(
            share < 0.5 && p.idrs_sent <= c.reprobed_desync + 2,
            "{share}, {} key frames, {c:?}",
            p.idrs_sent
        );
    }

    #[test]
    fn a_page_taken_for_stalled_comes_back_on_a_key_frame() {
        // Silent for one second or five, it then acks half of what it was sent, and all.
        for (silent, resync) in [(1.0, true), (5.0, false)] {
            let mut link = DisplayLink::new();
            link.note_send(100, 2000, NOW - 1.0);
            link.note_ack(100, 0.0, NOW - 0.97);
            for id in 101..=140 {
                link.note_send(id, 2000, NOW - 1.0 + f64::from(id) / 1000.0);
            }
            link.unacked_since = Some(NOW);
            let mut fake = Fake::default();
            let input = TickInput {
                capturing: true,
                configured_fps: FPS,
                steered: false,
                interval_s: INTERVAL,
                allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
                primary: false,
            };
            let mut check = |link: &mut DisplayLink, at: f64| {
                fake.now = at;
                link.backpressure_tick("primary", input, at, &mut fake);
                (link.backpressure_enabled, fake.resyncs.clone())
            };
            check(&mut link, NOW);
            assert_eq!(check(&mut link, NOW + INTERVAL), (false, vec![]));
            assert_eq!(check(&mut link, NOW + silent), (false, vec![]));
            link.note_ack(120, 0.0, NOW + silent);
            assert_eq!(check(&mut link, NOW + silent + 0.1), (false, vec![]));
            link.note_ack(140, 0.0, NOW + silent + 0.2);
            let lifted = check(&mut link, NOW + silent + 0.3);
            assert_eq!(lifted, (true, vec![resync]), "silent for {silent} s");
        }
    }

    #[test]
    fn gate_counts_difference_into_the_events_of_one_check() {
        let before = GateCounts {
            triggered: 2,
            lifted: 1,
            ..GateCounts::default()
        };
        let after = GateCounts {
            triggered: 3,
            lifted: 1,
            reprobed_stall: 1,
            ..before
        };
        assert_eq!(
            after.since(&before),
            [
                ("triggered", 1),
                ("lifted", 0),
                ("reprobed_desync", 0),
                ("stalled", 0),
                ("reprobed_stall", 1),
            ]
        );
    }

    #[test]
    fn a_client_waiting_for_a_key_frame_recovers_on_the_first_reprobe() {
        let p = play("keygate", 8.0, PathPlan::default());
        let recovered = p.page.recovered_at.expect("recovered");
        assert!(
            recovered - 1001.0 < STALLED_CLIENT_REPROBE_SECONDS + 1.5,
            "{}",
            recovered - 1001.0
        );
        assert_eq!(
            p.link.gate_counts.reprobed_desync, 1,
            "{:?}",
            p.link.gate_counts
        );
    }

    #[test]
    fn a_slow_client_whose_acks_move_is_gated_but_never_reprobed() {
        let p = play(
            "slow",
            7.0,
            PathPlan {
                freeze_at: 2.0,
                lag: 0.6,
                ..Default::default()
            },
        );
        let c = p.link.gate_counts;
        assert!(c.triggered >= 1 && c.reprobed_desync == 0, "{c:?}");
    }

    #[test]
    fn a_key_frame_crossing_a_slow_path_is_waited_for() {
        // 700 KB over 2 Mbit/s takes 2.8 s, and nothing behind it arrives sooner.
        let p = play(
            "live",
            8.0,
            PathPlan {
                rate: 250_000.0,
                big_at: 1.0,
                big: 700_000,
                ..Default::default()
            },
        );
        let c = p.link.gate_counts;
        assert!(c.triggered >= 1, "{c:?}");
        assert!(c.reprobed_desync == 0 && c.lifted >= 1, "{c:?}");
        // Every lift's key frame takes 1.6 s, and the stream behind it fits the path.
        let p = play(
            "live",
            10.0,
            PathPlan {
                rate: 250_000.0,
                big_at: 1.0,
                big: 700_000,
                key_size: 400_000,
                ..Default::default()
            },
        );
        let c = p.link.gate_counts;
        assert!(
            c.triggered <= 1 && c.lifted >= 1,
            "a lift's own key frame does not close the gate again: {c:?}"
        );
    }

    #[test]
    fn a_repeated_ack_of_an_older_frame_leaves_the_newer_one_awaiting_its_ack() {
        // The page repeats its newest id on every tick for a second after each frame, so a
        // repeat routinely lands while the next frame is still on its way. It says the
        // client is alive, which is all the stall's clock asks, and nothing of the frame
        // still out, which the padding's pings and the idle path's probe ask after.
        let mut link = DisplayLink::new();
        link.note_send(1, 1000, NOW);
        assert!(link.awaits_ack(), "sent, and no ack yet");
        link.note_ack(1, 0.0, NOW + 0.02);
        assert!(!link.awaits_ack() && link.unacked_since.is_none());
        link.note_send(2, 1000, NOW + 0.03);
        assert!(link.awaits_ack() && link.unacked_since.is_some());
        link.note_ack(1, 30.0, NOW + 0.05);
        assert!(link.awaits_ack(), "frame 2 is still out");
        assert!(link.unacked_since.is_none(), "and the client is alive");
        link.note_ack(2, 0.0, NOW + 0.06);
        assert!(!link.awaits_ack());
    }

    #[test]
    fn a_path_rate_read_off_acks_out_of_order_is_no_rate_of_its_own() {
        // The newest ack's bytes below the oldest's (a ping's pong taken in ahead of the ack
        // of a frame sent before it): the span carried nothing, not a wrapped count.
        let acks: VecDeque<(f64, f64, u64)> = [
            (NOW, 30.0, 900_000),
            (NOW + 0.1, 30.0, 1_200_000),
            (NOW + 0.2, 30.0, 400_000),
        ]
        .into();
        // What is left is the one stretch that crossed: 300 kB in 25 ms past the floor.
        assert_eq!(path_rate(&acks, 5.0), Some(300_000.0 * 8000.0 / 25.0));
    }

    #[test]
    fn a_page_that_repeats_an_old_ack_is_not_a_stalled_client() {
        // Frames keep going out and the page, which uses none of them, repeats its last ack
        // every second: it is alive, and its gate is the desync's, never the stall's.
        let p = play("frozen", 8.0, PathPlan::default());
        let c = p.link.gate_counts;
        assert_eq!((c.stalled, c.reprobed_stall), (0, 0), "{c:?}");
        assert!(c.reprobed_desync >= 2, "{c:?}");
    }

    #[test]
    fn a_silent_client_is_the_stall_branchs() {
        let p = play("silent", 9.0, PathPlan::default());
        let c = p.link.gate_counts;
        assert_eq!(c.reprobed_desync, 0, "{c:?}");
        assert!(c.reprobed_stall >= 1, "{c:?}");
    }

    /// Frames go out and none is answered: a path holding seconds of queue returns no round
    /// trip, and the steer cuts once the oldest of them has waited past the bound, where a
    /// still screen, which sends nothing, keeps its rate.
    #[test]
    fn frames_no_ack_answers_are_cut_for_as_a_queue() {
        let mut s = Steer::new();
        let mut t = s.flat(30.0, 0.0, 6.0, None);
        let before = s.current();
        let mut id = 1000u16;
        for _ in 0..40 {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            id = id.wrapping_add(1);
            s.state.note_send(id, 25_000, t);
            s.state.page_heard_at = Some(t);
            if ((t * 2.0) - (t * 2.0).round()).abs() < 1e-6 {
                s.steer(t);
            }
        }
        assert!(s.current() < before * 0.8, "{} after {before}", s.current());
        // A stream that offers far under its target (frames a relay leaves out) is held by the
        // path all the same when nothing it sent is answered.
        let mut sparse = Steer::new();
        let mut t = sparse.flat(30.0, 0.0, 6.0, None);
        let before = sparse.current();
        for _ in 0..8 {
            t = ((t + 0.5) * 1000.0).round() / 1000.0;
            id = id.wrapping_add(1);
            sparse.state.note_send(id, 2_000, t);
            sparse.state.page_heard_at = Some(t);
            sparse.steer(t);
        }
        assert!(
            sparse.current() < before * 0.8,
            "{} after {before}",
            sparse.current()
        );
        // A page silent past two bounds while its acks are missing sits on a socket half-open:
        // held.
        let mut half_open = Steer::new();
        let mut t = half_open.flat(30.0, 0.0, 6.0, None);
        let before = half_open.current();
        half_open.state.page_heard_at = Some(t - 1.0);
        for _ in 0..8 {
            t = ((t + 0.5) * 1000.0).round() / 1000.0;
            id = id.wrapping_add(1);
            half_open.state.note_send(id, 25_000, t);
            half_open.steer(t);
        }
        assert_eq!(
            half_open.current(),
            before,
            "a half-open socket's target is held"
        );
        // Nor is a display whose page is gone (none heard at all) steered for its silence.
        let mut gone = Steer::new();
        let mut t = gone.flat(30.0, 0.0, 6.0, None);
        let before = gone.current();
        gone.state.page_heard_at = None;
        for _ in 0..8 {
            t = ((t + 0.5) * 1000.0).round() / 1000.0;
            id = id.wrapping_add(1);
            gone.state.note_send(id, 25_000, t);
            gone.steer(t);
        }
        assert_eq!(
            gone.current(),
            before,
            "a display with no page keeps its target"
        );
        let mut still = Steer::new();
        let t = still.flat(30.0, 0.0, 6.0, None);
        let kept = still.current();
        for k in 1..=4 {
            still.steer(t + f64::from(k) * 0.5);
        }
        assert_eq!(still.current(), kept, "a still screen keeps its rate");
    }

    /// The capture's encoder, as far as the steer reaches it.
    #[derive(Default)]
    struct Module {
        rates: RefCell<Vec<i64>>,
        links: RefCell<Vec<i64>>,
    }

    impl SteerTarget for Module {
        fn update_video_bitrate(&self, kbps: i64) -> Result<(), String> {
            self.rates.borrow_mut().push(kbps);
            Ok(())
        }
        fn update_link_rate(&self, kbps: i64) {
            self.links.borrow_mut().push(kbps);
        }
    }

    /// How a steer run's page acks: at what rate the path delivers (`None`, all that is sent),
    /// whether at all, a 150 ms spike at `spike_at`, every `every` x 50 ms, with the stream sending
    /// `sent_kbps` (`None`, the steer's current rate).
    #[derive(Clone, Copy)]
    struct AckPlan {
        delivered_kbps: Option<f64>,
        acks: bool,
        spike_at: Option<f64>,
        every: usize,
        sent_kbps: Option<f64>,
    }

    struct Steer {
        module: Module,
        state: DisplayLink,
        acked_bytes: f64,
        target: f64,
        pad: PadPermit,
    }

    const LO: f64 = 100.0;
    const HI: f64 = 12000.0;

    impl Steer {
        fn new() -> Steer {
            Steer {
                module: Module::default(),
                state: DisplayLink::new(),
                acked_bytes: 0.0,
                target: 4000.0,
                pad: PadPermit::default(),
            }
        }

        fn reset(&mut self) {
            self.state = DisplayLink::new();
            self.acked_bytes = 0.0;
            self.module.rates.borrow_mut().clear();
            self.target = 4000.0;
        }

        fn rates(&self) -> Vec<i64> {
            self.module.rates.borrow().clone()
        }

        fn current(&self) -> f64 {
            self.state.video_bitrate_kbps(self.target)
        }

        fn steer(&mut self, t: f64) -> SteerOutcome {
            self.state.steer_bitrate_to_link(
                "display2",
                t,
                self.target,
                (LO, HI),
                Some(&self.module),
                self.pad,
            )
        }

        /// Ack every 50 ms (every `every` x 50 ms) at `rtt_ms` with the path delivering
        /// `delivered_kbps` of the `sent_kbps` the stream sends, running the steer every half
        /// second as the backpressure loop does.
        fn run(
            &mut self,
            rtt_ms: &dyn Fn(f64) -> f64,
            start: f64,
            seconds: f64,
            plan: AckPlan,
        ) -> f64 {
            let AckPlan {
                delivered_kbps,
                acks,
                spike_at,
                every,
                sent_kbps,
            } = plan;
            let mut t = start;
            let step = 0.05;
            let mut n = 0;
            while t < start + seconds - 1e-9 {
                t = ((t + step) * 1000.0).round() / 1000.0;
                n += 1;
                let sending = sent_kbps.unwrap_or_else(|| self.current());
                self.state.sent_bytes += (sending * 125.0 * step) as u64;
                if acks && n % every == 0 {
                    let rate = delivered_kbps.unwrap_or(sending);
                    self.acked_bytes += rate * 125.0 * step;
                    let mut rtt = rtt_ms(t);
                    if spike_at.is_some_and(|s| (t - s).abs() < 1e-6) {
                        rtt += 150.0;
                    }
                    self.state.note_round_trip(rtt, self.acked_bytes as u64, t);
                }
                if ((t * 2.0) - (t * 2.0).round()).abs() < 1e-6 {
                    self.steer(t);
                }
            }
            t
        }

        fn flat(&mut self, rtt: f64, start: f64, seconds: f64, delivered: Option<f64>) -> f64 {
            self.run(
                &|_| rtt,
                start,
                seconds,
                AckPlan {
                    delivered_kbps: delivered,
                    acks: true,
                    spike_at: None,
                    every: 1,
                    sent_kbps: None,
                },
            )
        }
    }

    /// A display's link and the owner's relay as far as padding goes: what the probe asked,
    /// until when, and every ask.
    struct Probed {
        module: Module,
        state: DisplayLink,
        pad: PadPermit,
        acked_bytes: f64,
        pad_bps: f64,
        pad_until: f64,
        calls: Vec<f64>,
    }

    impl Probed {
        fn new(announced: bool) -> Probed {
            Probed {
                module: Module::default(),
                state: DisplayLink::new(),
                pad: PadPermit {
                    announced,
                    streaming: true,
                    back_s: 0.0,
                    paced: false,
                },
                acked_bytes: 0.0,
                pad_bps: 0.0,
                pad_until: 0.0,
                calls: Vec::new(),
            }
        }

        fn current(&self) -> f64 {
            self.state.video_bitrate_kbps(4000.0)
        }

        /// Every 50 ms the stream sends `sent_kbps` (by default the rate in force), the relay
        /// the padding it was asked for, and the path delivers it all (or `path_kbps`) acked
        /// at `rtt_ms`; the steer runs every half second.
        fn run(
            &mut self,
            rtt_ms: f64,
            start: f64,
            seconds: f64,
            sent_kbps: Option<f64>,
            path_kbps: Option<f64>,
        ) -> f64 {
            let (mut t, step) = (start, 0.05);
            while t < start + seconds - 1e-9 {
                t = ((t + step) * 1000.0).round() / 1000.0;
                let sending = sent_kbps.unwrap_or_else(|| self.current());
                let pad = if t < self.pad_until {
                    self.pad_bps / 1000.0
                } else {
                    0.0
                };
                self.state.sent_bytes += ((sending + pad) * 125.0 * step) as u64;
                self.state.pad_bytes += (pad * 125.0 * step) as u64;
                let delivered = path_kbps.map_or(sending + pad, |p| (sending + pad).min(p));
                self.acked_bytes += delivered * 125.0 * step;
                if sending + pad > 0.0 {
                    self.state
                        .note_round_trip(rtt_ms, self.acked_bytes as u64, t);
                }
                if ((t * 2.0) - (t * 2.0).round()).abs() < 1e-6 {
                    let outcome = self.state.steer_bitrate_to_link(
                        "display",
                        t,
                        4000.0,
                        (LO, HI),
                        Some(&self.module),
                        self.pad,
                    );
                    if let Some(bps) = outcome.pad_bps {
                        self.calls.push(bps);
                        self.pad_bps = bps;
                        self.pad_until = t + 2.0 * BACKPRESSURE_CHECK_INTERVAL_S;
                    }
                }
            }
            t
        }

        /// Five clean seconds over a path of `path_kbps`, then half a second of queue.
        fn cut(&mut self, path_kbps: f64) -> f64 {
            let t = self.run(20.0, 0.0, 5.0, None, Some(path_kbps));
            self.run(320.0, t, 0.5, None, Some(path_kbps))
        }
    }

    #[test]
    fn a_still_screen_under_a_cut_target_is_padded_to_test_its_path() {
        let mut p = Probed::new(true);
        let t = p.cut(3000.0);
        let cut = p.current();
        assert!(cut < 3000.0, "a queue cuts the target: {cut}");
        assert!(
            !p.calls.is_empty() && p.calls.iter().all(|c| *c == 0.0),
            "and nothing pads while the steer holds it: {:?}",
            p.calls
        );
        let t = p.run(20.0, t, 2.0, Some(100.0), None);
        assert!(
            p.pad_bps > 0.0 && (p.pad_bps + 100_000.0 - p.current() * 1000.0).abs() < 50_000.0,
            "past the hold, a still screen's trickle is padded up to the target: {} {}",
            p.pad_bps,
            p.current()
        );
        let t = p.run(20.0, t, 1.0, Some(100.0), None);
        assert!(
            p.current() > cut,
            "the target climbs on what the padded path carries"
        );
        p.run(20.0, t, 12.0, Some(100.0), None);
        assert_eq!(p.current(), 4000.0, "back to the ceiling");
        assert_eq!(p.pad_bps, 0.0, "where the padding stops");

        let mut p = Probed::new(true);
        let t = p.cut(2500.0);
        let t = p.run(20.0, t, 3.0, Some(100.0), Some(2500.0));
        let before = p.current();
        assert!(
            p.pad_bps > 0.0,
            "a path slower than the ceiling is padded too"
        );
        let t = p.run(200.0, t, 1.0, Some(100.0), Some(2500.0));
        assert_eq!(
            p.pad_bps, 0.0,
            "its queue on a padded tick stops the padding"
        );
        assert!(p.current() < before, "and backs the target off");
        let quiet_from = t;
        let t = p.run(20.0, t, PathProbe::QUIET_S - 2.0, Some(100.0), Some(2500.0));
        assert!(
            p.pad_bps == 0.0 && t - quiet_from < PathProbe::QUIET_S,
            "nothing pads again for QUIET_S"
        );
        let t = p.run(20.0, t, 6.0, Some(100.0), Some(2500.0));
        assert!(
            p.calls.iter().rev().take(8).all(|c| *c == 0.0),
            "nor the probe due after it, the first since the rate it read, skipped: {:?}",
            &p.calls[p.calls.len().saturating_sub(8)..]
        );
        p.run(20.0, t, 2.0 * PathProbe::QUIET_S, Some(100.0), Some(2500.0));
        assert!(
            p.calls.iter().rev().take(8).any(|c| *c > 0.0),
            "after which a probe pads again: {:?}",
            &p.calls[p.calls.len().saturating_sub(8)..]
        );

        let mut p = Probed::new(true);
        let t = p.cut(3000.0);
        p.run(20.0, t, 2.0, Some(0.0), None);
        assert!(
            p.pad_bps > 0.0,
            "a screen that sends nothing, with nothing in flight, is padded too"
        );

        let mut p = Probed::new(false);
        let t = p.cut(3000.0);
        let cut = p.current();
        p.run(20.0, t, 10.0, Some(100.0), None);
        assert!(
            p.calls.is_empty(),
            "a page that never announced _pad,1 is never padded"
        );
        assert!(
            cut < p.current() && p.current() <= 3000.0,
            "its target climbs on the trickle no further than the capacity the path last showed: {cut} {}",
            p.current()
        );
    }

    #[test]
    fn a_still_screen_is_not_padded_while_a_frame_awaits_its_ack() {
        // The screen goes still with its last frame on its way, and the page repeats the
        // ack of the frame before it, as it does on every tick for a second: it is alive,
        // which clears the stall's clock, and the path is not idle, so nothing pads it.
        let mut p = Probed::new(true);
        let t = p.cut(3000.0);
        p.state.note_send(7, 1000, t);
        p.state.note_ack(7, 0.0, t + 0.01);
        p.state.note_send(8, 1000, t + 0.02);
        p.state.note_ack(7, 30.0, t + 0.04);
        assert!(p.state.unacked_since.is_none() && p.state.awaits_ack());
        let t = p.run(20.0, t + 0.05, 2.0, Some(0.0), None);
        assert!(
            p.pad_bps == 0.0 && p.calls.iter().all(|c| *c == 0.0),
            "{:?}",
            p.calls
        );
        // Its ack in, the path stands idle and is padded to test it.
        p.state.note_ack(8, 0.0, t);
        p.run(20.0, t, 2.0, Some(0.0), None);
        assert!(p.pad_bps > 0.0, "{:?}", p.calls);
    }

    #[test]
    fn the_queue_a_stream_opens_with_is_read_against_the_opening_pings_round_trip() {
        // 12 Mbit/s from the first frame into a path of 3 whose own round trip is 20 ms: the
        // first acked frame has stood in the queue as long as every one after it.
        let opened = |ping_ms: Option<f64>| {
            let mut s = Steer::new();
            s.target = HI;
            if let Some(rtt_ms) = ping_ms {
                s.state.seed_floor(rtt_ms, 0.0);
            }
            s.flat(400.0, 0.0, 0.5, Some(3000.0));
            s
        };
        let s = opened(Some(20.0));
        assert!(
            s.current() < 3000.0,
            "cut to what the path delivers: {:?}",
            s.rates()
        );
        assert_eq!(
            opened(None).current(),
            HI,
            "a floor of the frames alone takes the queue for the path"
        );
        // A frame that crossed sooner than the ping did is still the floor.
        let mut s = Steer::new();
        s.state.seed_floor(80.0, 0.0);
        s.flat(30.0, 0.0, 1.0, None);
        assert_eq!(s.state.rtt_floor_ms, Some(30.0));
    }

    #[test]
    fn late_first_acks_of_a_stream_that_sent_little_are_no_queue() {
        // A still screen's first frames, acked 110 ms late by a page that is still loading.
        for frames in [1, 4] {
            let mut s = Steer::new();
            s.state.seed_floor(10.0, 0.0);
            for n in 1..=frames {
                s.state.sent_bytes += 200;
                let bytes = s.state.sent_bytes;
                s.state
                    .note_round_trip(110.0, bytes, 0.2 + 0.05 * f64::from(n));
            }
            s.steer(0.5);
            assert!(s.current() >= 4000.0, "{frames} acked: {:?}", s.rates());
        }
        // With more on its way, the few bytes of such a frame still say nothing of what the path
        // delivers.
        let mut s = Steer::new();
        s.state.seed_floor(10.0, 0.0);
        s.state.note_round_trip(110.0, 200, 0.2);
        s.state.sent_bytes = 60_000;
        s.steer(0.5);
        assert!(s.current() > 2000.0, "{:?}", s.rates());
    }

    #[test]
    fn the_key_frame_a_stream_opens_with_is_a_queue_only_on_a_path_under_its_rate() {
        // 120 kB, the one frame of a stream of 18.5 Mbit/s acked by the first tick, on a path
        // whose own round trip is 20 ms.
        let opened = |path_kbps: f64| {
            let mut s = Steer::new();
            s.target = 30_000.0;
            s.state.link_kbps = Some(18_500.0);
            s.state.seed_floor(20.0, 0.0);
            s.state.sent_bytes = (18_500.0 * 125.0 * 0.5) as u64;
            let crossing_ms = 120_000.0 * 8.0 / path_kbps;
            s.state
                .note_round_trip(20.0 + crossing_ms, 120_000, crossing_ms / 1000.0);
            s.steer(0.5);
            s.current()
        };
        assert!(opened(20_000.0) >= 18_500.0, "{}", opened(20_000.0));
        let cut = opened(3000.0);
        assert!(
            (1000.0..3000.0).contains(&cut),
            "to what the path delivered the frame at: {cut}"
        );
        // One that crosses hardly over the floor says nothing of the rate the next tick's queue
        // is cut to.
        let mut s = Steer::new();
        s.target = HI;
        s.state.seed_floor(20.0, 0.0);
        s.state.note_round_trip(20.1, 120_000, 0.4);
        s.steer(0.5);
        s.acked_bytes = 120_000.0;
        // 12 Mbit/s into 3: every second acked stands 750 ms further back.
        s.run(
            &|t| 20.0 + 750.0 * (t - 0.5),
            0.5,
            0.5,
            AckPlan {
                delivered_kbps: Some(3000.0),
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(s.current() < 3000.0, "{:?}", s.rates());
    }

    #[test]
    fn stream_that_stands_with_the_relay_behind_a_paced_path_is_a_queue_to_the_steer() {
        // The round trips stand 30 ms over the floor, under what the steer takes for a
        // queue: the writer's pacing keeps the path to its bound, and what the stream sends
        // over that waits with the relay. Read as the queue it is, it cuts the target to
        // what the path delivers; left unread it would stand until the gate let it go.
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
        let t = s.flat(50.0, t, 2.0, Some(3000.0));
        assert!(s.rates().is_empty(), "{:?}", s.rates());
        s.state.waiting_stood_ms = 100.0;
        s.flat(50.0, t, 0.5, Some(3000.0));
        assert!(
            s.current() < 3000.0 && s.current() > 2000.0,
            "{:?}",
            s.rates()
        );
    }

    fn plan(sent_kbps: f64, delivered_kbps: f64, every: usize) -> AckPlan {
        AckPlan {
            delivered_kbps: Some(delivered_kbps),
            acks: true,
            spike_at: None,
            every,
            sent_kbps: Some(sent_kbps),
        }
    }

    #[test]
    fn a_cut_for_what_one_lost_segment_held_is_taken_back() {
        // A desktop sends 300 kbit/s of its 4000. A lost segment holds what follows it: a tenth
        // is acked in half a second, and two checks count frames left out behind it. The cut
        // lands on what was acked. A tick later the round trips say what the path is: at the
        // floor the target is back with the capacity it had, and what still counts then cuts
        // nothing more. Where they stand, the cut does.
        for (after_ms, after_kbps, back) in [(20.0, 6000.0, true), (320.0, 300.0, false)] {
            let mut s = Steer::new();
            s.target = 8000.0;
            s.state.link_kbps = Some(4000.0);
            let t = s.run(&|_| 20.0, 0.0, 10.0, plan(300.0, 300.0, 1));
            let t = s.run(&|_| 20.0, t, 0.5, plan(300.0, 30.0, 1));
            let capacity = s.state.link_steer.as_ref().unwrap().capacity_kbps;
            s.state.waiting_ms = 300.0;
            s.state.waiting_stood_ms = 300.0;
            let t = s.run(&|_| 20.0, t, 0.5, plan(300.0, 300.0, 10));
            let cut = s.current();
            assert!(cut < 1000.0, "{:?}", s.rates());
            // Nothing is acked for a check: it says nothing.
            let quiet = AckPlan {
                acks: false,
                ..plan(300.0, 300.0, 1)
            };
            let t = s.run(&|_| 20.0, t, 0.5, quiet);
            assert_eq!(s.current(), cut, "{:?}", s.rates());
            let t = s.run(&|_| after_ms, t, 0.5, plan(300.0, after_kbps, 1));
            if !back {
                assert!(s.current() <= cut, "{:?}", s.rates());
                continue;
            }
            assert_eq!(s.current(), 4000.0, "{:?}", s.rates());
            let steer = s.state.link_steer.as_ref().unwrap();
            assert_eq!(steer.capacity_kbps, capacity);
            assert_eq!((s.state.waiting_ms, s.state.waiting_stood_ms), (0.0, 0.0));
            s.run(&|_| 20.0, t, 2.0, plan(300.0, 300.0, 1));
            assert_eq!(s.current(), 4000.0, "{:?}", s.rates());
        }
    }

    #[test]
    fn a_cut_for_round_trips_that_rose_behind_one_lost_segment_is_taken_back() {
        // The tick falls as the held frames come through: three acks, each later than the last,
        // behind some at the floor. On a narrow path the next ones stand as long.
        for (after_ms, back) in [(20.0, true), (320.0, false)] {
            let mut s = Steer::new();
            let mut t = s.run(&|_| 20.0, 0.0, 10.0, plan(300.0, 300.0, 1));
            t = s.run(&|_| 20.0, t, 0.5, plan(300.0, 30.0, 1));
            s.run(
                &|at| 20.0 + 1500.0 * (at - t - 0.3).max(0.0),
                t,
                0.5,
                plan(300.0, 30.0, 1),
            );
            let cut = s.current();
            assert!(cut < 1000.0, "{:?}", s.rates());
            s.run(&|_| after_ms, t + 0.5, 0.5, plan(300.0, 300.0, 1));
            assert_eq!(s.current() == 4000.0, back, "{after_ms}: {:?}", s.rates());
        }
    }

    #[test]
    fn a_cut_that_comes_again_is_not_taken_back() {
        // One held segment after another: the first cut is taken back, the next one stands.
        let mut s = Steer::new();
        let mut t = s.run(&|_| 20.0, 0.0, 10.0, plan(300.0, 300.0, 1));
        for _ in 0..4 {
            t = s.run(&|_| 20.0, t, 0.5, plan(300.0, 30.0, 1));
            s.state.waiting_stood_ms = 300.0;
            t = s.run(&|_| 20.0, t, 0.5, plan(300.0, 300.0, 10));
        }
        let rates = s.rates();
        assert_eq!(rates[1], 4000, "{rates:?}");
        assert_eq!(rates.iter().filter(|r| **r == 4000).count(), 1, "{rates:?}");
    }

    /// A line and what crosses it beside the stream.
    struct Line<'a> {
        /// What it carries of the stream, in kbps, and trains, where a hop lets a burst by.
        carries_kbps: f64,
        crosses_kbps: f64,
        /// Another flow's queue on it, in ms, which costs the stream a segment as it overflows.
        others_ms: &'a dyn Fn(f64) -> f64,
        /// What the desktop's screen asks for, in kbps.
        content_kbps: &'a dyn Fn(f64) -> f64,
        /// Whether the kernel tells of its round trip.
        told: bool,
    }

    /// What the steer made of a line: the target each half second, how many trains asked the line,
    /// and how often the target rose to over twice what it was at once.
    #[derive(Default)]
    struct Steered {
        targets: Vec<f64>,
        asked: usize,
        given_back: usize,
    }

    fn over_a_line(s: &mut Steer, start: f64, seconds: f64, line: &Line) -> (f64, Steered) {
        let (mut t, mut own_kbit, mut held_kbit) = (start, 0.0f64, 0.0);
        let (mut train, mut steered) = (None::<(f64, usize)>, Steered::default());
        s.pad.announced = true;
        s.pad.streaming = true;
        while t < start + seconds - 1e-9 {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            let others_ms = (line.others_ms)(t);
            let sent = (line.content_kbps)(t).min(s.current()) + s.state.link_padding / 1000.0;
            let before = own_kbit;
            own_kbit = (before + (sent - line.carries_kbps) * 0.05).max(0.0);
            let mut through_kbit = sent * 0.05 + before - own_kbit;
            if others_ms > 150.0 && sent > 1000.0 {
                held_kbit += through_kbit * 0.9;
                through_kbit *= 0.1;
            } else {
                through_kbit += std::mem::take(&mut held_kbit);
            }
            s.state.sent_bytes += (sent * 6.25) as u64;
            s.state.pad_bytes += (s.state.link_padding / 1000.0 * 6.25) as u64;
            s.acked_bytes += through_kbit * 125.0;
            let rtt_ms = 20.0 + others_ms + own_kbit / line.carries_kbps * 1000.0;
            s.state.note_round_trip(rtt_ms, s.acked_bytes as u64, t);
            if let Some((_, bytes)) = train.take_if(|(at, _)| t >= *at) {
                let slower = if others_ms > 0.0 { 5.0 } else { 1.0 };
                let span_s = bytes as f64 / 125.0 / line.crosses_kbps * slower;
                let next = (s.state.link_trains).answered(
                    bytes,
                    span_s.max(0.001),
                    rtt_ms / 1000.0,
                    Some(0.02),
                );
                train = next.map(|bytes| (t + rtt_ms / 1000.0, bytes));
            }
            // A hop that lets a burst by drops what is past its rate, and queues none of it.
            let drops = line.crosses_kbps > line.carries_kbps;
            let round_trip = RoundTrip {
                ms: if drops { 20.0 + others_ms } else { rtt_ms },
                least_ms: 20.0,
            };
            s.state.note_kernel_rtt(line.told.then_some(round_trip), t);
            let was = s.current();
            s.state.answer_owed(t);
            if s.state.sounding.land_due || (t * 2.0).fract() < 1e-6 {
                let owed = s.state.owed.asked();
                let outcome = s.steer(t);
                let asks = s.state.owed.asked();
                steered.asked += usize::from(asks && !owed);
                train = (outcome.train.map(|bytes| (t + rtt_ms / 1000.0, bytes))).or(train);
                steered.targets.push(s.current());
            }
            steered.given_back += usize::from(s.current() > 2.0 * was);
        }
        (t, steered)
    }

    /// A quiet desktop on which a page of text opens for a second every 4 s.
    fn pages(t: f64) -> f64 {
        if t % 4.0 < 1.0 { 5000.0 } else { 300.0 }
    }

    const WIDE: Line = Line {
        carries_kbps: 50_000.0,
        crosses_kbps: 50_000.0,
        others_ms: &|_| 0.0,
        content_kbps: &pages,
        told: false,
    };

    #[test]
    fn a_cut_behind_another_flows_queue_is_given_back_once_the_path_says_it_carries_the_rate() {
        // Another device loads a piece of a film every 5 s, which fills a wide line's queue for
        // most of a second: under the quiet desktop, and under pages as they open.
        let film = |t: f64| match t % 5.0 {
            into if into < 0.9 => into * 250.0,
            _ => 0.0,
        };
        for told in [false, true] {
            let mut s = Steer::new();
            s.target = 8000.0;
            let (t, _) = over_a_line(&mut s, 0.0, 10.0, &WIDE);
            let beside = Line {
                others_ms: &film,
                told,
                ..WIDE
            };
            let (_, steered) = over_a_line(&mut s, t, 60.0, &beside);
            let cuts = steered.targets.windows(2).filter(|w| w[1] < w[0]).count();
            let low = (steered.targets.iter())
                .filter(|kbps| **kbps < 4000.0)
                .count();
            assert!(
                cuts >= 6 && steered.given_back >= 4,
                "{:?}",
                steered.targets
            );
            assert!(4 * low < steered.targets.len(), "{:?}", steered.targets);
        }
    }

    #[test]
    fn a_line_that_narrowed_is_asked_ever_less_and_never_given_more_than_it_carries() {
        for kbps in [250.0, 500.0, 1000.0, 3000.0] {
            let mut s = Steer::new();
            s.target = 8000.0;
            let (t, _) = over_a_line(&mut s, 0.0, 10.0, &WIDE);
            let narrow = Line {
                carries_kbps: kbps,
                crosses_kbps: kbps,
                ..WIDE
            };
            let (t, first) = over_a_line(&mut s, t, 60.0, &narrow);
            let (_, then) = over_a_line(&mut s, t, 60.0, &narrow);
            assert!(first.asked >= 1, "{kbps}: never asked");
            assert!(
                first.asked <= 7 && then.asked <= 3,
                "{kbps}: {} {}",
                first.asked,
                then.asked
            );
            let most = then.targets.iter().copied().fold(0.0, f64::max);
            assert!(most <= 1.5 * kbps, "{kbps}: {most} {:?}", first.targets);
        }
    }

    #[test]
    fn a_hop_that_lets_a_burst_by_is_soon_not_believed() {
        // It answers for a rate it does not carry. Under a stream that fills what a cut left it
        // the next queue is the path's word, and one that asks for little is given the rate back
        // ever later.
        let moving = |t: f64| if t % 7.0 < 4.0 { 7000.0 } else { 100.0 };
        for (content_kbps, most) in [(&moving as &dyn Fn(f64) -> f64, 2), (&pages, 3)] {
            for kbps in [1000.0, 3000.0] {
                let mut s = Steer::new();
                s.target = 8000.0;
                let wide = Line {
                    content_kbps,
                    ..WIDE
                };
                let (t, _) = over_a_line(&mut s, 0.0, 10.0, &wide);
                let metered = Line {
                    carries_kbps: kbps,
                    ..wide
                };
                let (_, steered) = over_a_line(&mut s, t, 120.0, &metered);
                assert!(
                    steered.given_back <= most,
                    "{kbps}: {} {:?}",
                    steered.given_back,
                    steered.targets
                );
            }
        }
    }

    #[test]
    fn a_hop_on_which_the_kernel_saw_no_queue_is_owed_nothing() {
        for kbps in [1000.0, 3000.0, 6000.0] {
            let mut s = Steer::new();
            s.target = 8000.0;
            let (t, _) = over_a_line(&mut s, 0.0, 10.0, &WIDE);
            let metered = Line {
                carries_kbps: kbps,
                content_kbps: &|t| if t % 7.0 < 4.0 { 7000.0 } else { 100.0 },
                told: true,
                ..WIDE
            };
            let (_, steered) = over_a_line(&mut s, t, 120.0, &metered);
            let targets = &steered.targets;
            let least = targets.iter().copied().fold(f64::INFINITY, f64::min);
            assert!(least < 0.95 * 8000.0, "{kbps}: never cut {targets:?}");
            assert_eq!((steered.asked, steered.given_back), (0, 0), "{targets:?}");
        }
    }

    #[test]
    fn the_kernel_tells_of_a_queue_on_the_pages_own_path_alone() {
        // The page's least round trip, the kernel's, and how far the kernel's has risen, in ms.
        for (floor_ms, least_ms, over_ms, queued) in [
            (51.0, 50.0, 6.0, Some(false)),
            (51.0, 50.0, 150.0, Some(true)),
            (8.0, 6.0, 3.0, Some(false)),
            // A proxy beside the server, for a page far off and for a near one, and one half way.
            (51.0, 0.1, 0.0, None),
            (12.0, 0.1, 0.0, None),
            (100.0, 60.0, 0.0, None),
        ] {
            let mut link = DisplayLink::new();
            link.rtt_floor_ms = Some(floor_ms);
            assert_eq!(link.queued(), None, "nothing measured");
            for (at, ms) in [
                (10.0, least_ms),
                (10.5, least_ms + over_ms),
                (11.0, least_ms),
            ] {
                link.note_kernel_rtt(Some(RoundTrip { ms, least_ms }), at);
            }
            assert_eq!(link.queued(), queued, "{floor_ms} {least_ms} {over_ms}");
            link.note_kernel_rtt(
                Some(RoundTrip {
                    ms: least_ms,
                    least_ms,
                }),
                13.0,
            );
            let since = queued.map(|_| false);
            assert_eq!(link.queued(), since, "of the last two seconds");
        }
    }

    #[test]
    fn a_path_is_not_asked_while_something_else_would_hold_the_train() {
        for (back_s, paced, asked) in [(0.0, false, true), (0.1, false, false), (0.0, true, false)]
        {
            let mut s = Steer::new();
            s.pad = PadPermit {
                announced: true,
                streaming: true,
                back_s,
                paced,
            };
            let t = s.run(&|_| 20.0, 0.0, 10.0, plan(300.0, 300.0, 1));
            let t = s.run(&|at| 20.0 + 400.0 * (at - t), t, 1.0, plan(300.0, 200.0, 1));
            assert!(
                s.current() < 1000.0 && s.state.owed.is_some(),
                "{:?}",
                s.rates()
            );
            s.run(&|_| 20.0, t, 1.0, plan(100.0, 100.0, 1));
            let sent = s.state.owed.asked();
            assert_eq!(sent, asked, "{back_s} {paced}");
        }
    }

    #[test]
    fn the_cut_of_a_stream_that_fills_its_path_is_not_taken_back() {
        // The writer's pacing keeps a narrow path's round trips inside the allowance, and the
        // cut is what clears the rest.
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
        s.state.waiting_stood_ms = 100.0;
        let t = s.flat(50.0, t, 0.5, Some(3000.0));
        let cut = s.current();
        assert!(cut < 3000.0, "{:?}", s.rates());
        s.flat(20.0, t, 0.5, Some(3000.0));
        assert_eq!(s.current(), cut, "{:?}", s.rates());
    }

    #[test]
    fn acks_read_at_one_instant_read_the_rate_they_would_have_read_as_they_came() {
        // Half a second of a stream of 2550 kbit/s in ten acks: as they come, and where the
        // first five, or all, wait behind a hole on their way back and are read microseconds
        // apart.
        let rates = [1, 5, 10].map(|held| {
            let mut s = Steer::new();
            s.target = 8000.0;
            let t = s.run(&|_| 50.0, 0.0, 10.0, plan(2550.0, 2550.0, 1));
            s.state.link_kbps = Some(3000.0);
            for n in 1..=10 {
                s.state.sent_bytes += 15_937;
                s.acked_bytes += 15_937.0;
                let at = t + 0.05 * f64::from(n.max(held)) - 1e-6 * f64::from(10 - n);
                s.state.note_round_trip(50.0, s.acked_bytes as u64, at);
            }
            s.steer(t + 0.5);
            s.current()
        });
        assert!(rates[0] < 8000.0, "{rates:?}");
        assert_eq!(rates, [rates[0]; 3]);
    }

    #[test]
    fn a_stream_that_keeps_asking_a_path_for_twice_what_it_carries_is_cut() {
        // A hop that polices leaves no queue: 3000 kbit/s of the 8000 come through at the floor,
        // and the relay leaves out the rest. No cut where it does for two checks alone, where
        // nothing is left out, or where the stream makes a part of the target, over half or not.
        for (sent_kbps, left_out_bps, checks, cut) in [
            (3000.0, 5_000_000.0, 6, true),
            (3000.0, 5_000_000.0, 2, false),
            (3000.0, 0.0, 6, false),
            (180.0, 5_000_000.0, 6, false),
            (180.0, 100_000.0, 6, false),
        ] {
            let mut s = Steer::new();
            s.target = 8000.0;
            s.state.link_kbps = Some(8000.0);
            let mut t = s.run(&|_| 50.0, 0.0, 10.0, plan(sent_kbps, sent_kbps, 1));
            for _ in 0..checks {
                s.state.left_out_bps = left_out_bps;
                s.state.waiting_ms = 600.0;
                s.state.waiting_stood_ms = 600.0;
                t = s.run(&|_| 50.0, t, 0.5, plan(sent_kbps, sent_kbps, 1));
            }
            let what = format!("{sent_kbps} {left_out_bps} {checks}: {:?}", s.rates());
            assert_eq!(s.current() < 4000.0, cut, "{what}");
        }
    }

    #[test]
    fn a_queue_the_link_knows_for_anothers_does_not_cut_the_rate() {
        for (others_ms, cut) in [(150.0, false), (0.0, true)] {
            let mut s = Steer::new();
            let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
            s.state.path_known.others_ms = others_ms;
            s.flat(170.0, t, 3.0, Some(3000.0));
            assert_eq!(!s.rates().is_empty(), cut, "{:?}", s.rates());
        }
    }

    #[test]
    fn a_link_that_holds_itself_to_a_rate_is_asked_for_that() {
        // The frames it leaves behind make no queue, and the round trips read clean.
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
        s.state.path_known.holds_to_bps = Some(2_000_000.0);
        let t = s.flat(20.0, t, 2.0, Some(2000.0));
        assert_eq!(s.current(), 2000.0 * CongestionSteer::HEADROOM);
        // Nor for less, where frames wait for their turn under that rate.
        let t = s.flat(120.0, t, 5.0, Some(1200.0));
        assert_eq!(s.current(), 2000.0 * CongestionSteer::HEADROOM);
        s.state.path_known.holds_to_bps = None;
        s.flat(20.0, t, 30.0, Some(4000.0));
        assert!(s.current() > 2000.0, "{:?}", s.rates());
    }

    #[test]
    fn a_quiet_streams_cut_is_taken_back_though_no_more_comes_through_after() {
        // A still desktop's 300 kbit/s come through while the round trips rise behind a held
        // segment. Cut to less than that, it can send no more to say the path has room.
        let mut s = Steer::new();
        let t = s.run(&|_| 20.0, 0.0, 10.0, plan(300.0, 300.0, 1));
        let rises = |at: f64| 20.0 + 1500.0 * (at - t - 0.3).max(0.0);
        let t = s.run(&rises, t, 0.5, plan(300.0, 300.0, 1));
        let cut = s.current();
        assert!(cut < 300.0, "{:?}", s.rates());
        s.run(&|_| 20.0, t, 0.5, plan(cut, cut, 1));
        assert_eq!(s.current(), 4000.0, "{:?}", s.rates());
    }

    #[test]
    fn the_cut_of_a_stream_the_relay_leaves_out_is_not_taken_back() {
        // The same target as below where the writer paces the path: only what it has room for is
        // sent, and what the relay left out says what the stream asks.
        for (left_out_bps, back) in [(7_000_000.0, false), (0.0, true)] {
            let mut s = Steer::new();
            s.target = 10_000.0;
            s.state.link_kbps = Some(10_000.0);
            let t = s.run(&|_| 20.0, 0.0, 10.0, plan(3000.0, 3000.0, 1));
            s.state.left_out_bps = left_out_bps;
            let rises = |at: f64| 20.0 + 1500.0 * (at - t - 0.3).max(0.0);
            let t = s.run(&rises, t, 0.5, plan(3000.0, 3000.0, 1));
            let cut = s.current();
            assert!(cut < 3000.0, "{:?}", s.rates());
            s.state.left_out_bps = 0.0;
            s.run(&|_| 20.0, t, 0.5, plan(cut, cut, 1));
            assert_eq!(s.current() == 10_000.0, back, "{:?}", s.rates());
        }
    }

    #[test]
    fn the_cut_of_a_target_far_past_a_full_path_is_not_taken_back() {
        // A target of 10000 on a path of 3000: what comes through is little of the target, as a
        // quiet stream's is. They rise behind it, and are at the floor once the cut is in.
        let mut s = Steer::new();
        s.target = 10_000.0;
        s.state.link_kbps = Some(10_000.0);
        let t = s.run(&|_| 20.0, 0.0, 10.0, plan(3000.0, 3000.0, 1));
        s.state.link_kbps = Some(10_000.0);
        let t = s.run(
            &|at| 20.0 + 300.0 * (at - t),
            t,
            0.5,
            plan(10_000.0, 3000.0, 1),
        );
        let cut = s.current();
        assert!(cut < 3000.0, "{:?}", s.rates());
        s.run(&|_| 20.0, t, 0.5, plan(cut, cut, 1));
        assert!(s.current() < 4000.0, "{:?}", s.rates());
    }

    #[test]
    fn a_path_the_writer_paces_delivers_the_steer_no_more_than_its_gauge_reads() {
        // The same standing stream, on a path that has just narrowed to half: the frames
        // acked over the window still tell of 3000, and the cut would be to the headroom
        // of that, over the path. The writer's gauge reads 1500 a stamp apart, and the cut
        // is to the headroom of what the path delivers now.
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
        let t = s.flat(50.0, t, 2.0, Some(3000.0));
        s.state.waiting_stood_ms = 100.0;
        s.state.paced_bps = Some(1_500_000.0);
        s.flat(50.0, t, 0.5, Some(3000.0));
        assert!(
            s.current() <= 1500.0 * CongestionSteer::HEADROOM + 1.0 && s.current() >= 700.0,
            "{:?}",
            s.rates()
        );
    }

    #[test]
    fn a_queued_window_backs_off_then_settles_then_climbs() {
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 10.0, Some(3000.0));
        assert!(
            s.rates().is_empty() && s.current() == 4000.0,
            "a round trip at its floor leaves the target alone"
        );
        assert_eq!(
            s.module.links.borrow().clone(),
            vec![HI as i64],
            "a path too fast to tell lets the cleanup run at the most allowed"
        );
        let t = s.run(
            &|_| 20.0,
            t,
            2.0,
            AckPlan {
                delivered_kbps: Some(3000.0),
                acks: true,
                spike_at: Some(t + 0.3),
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "one key frame's burst inside a window moves nothing"
        );
        let t = s.flat(320.0, t, 0.5, Some(3000.0));
        assert_eq!(
            s.rates(),
            vec![2400],
            "the first queued window backs off to the headroom, less what drains its backlog"
        );
        assert_eq!(s.current(), 2400.0);
        let t = s.flat(250.0, t, 0.5, Some(3000.0));
        assert_eq!(
            s.rates(),
            vec![2400],
            "a window while that queue drains cuts nothing more"
        );
        let t = s.flat(20.0, t, 1.0, Some(3000.0));
        assert_eq!(
            s.rates(),
            vec![2400, 2550],
            "the drain over, the rate settles at the headroom"
        );
        s.flat(20.0, t, 12.0, None);
        let rates = s.rates();
        assert!(
            rates.len() > 2
                && rates[1..].windows(2).all(|w| w[1] > w[0])
                && *rates.last().unwrap() == 4000,
            "{rates:?}"
        );
    }

    #[test]
    fn a_gated_display_is_measured_by_what_its_path_carried() {
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.state.backpressure_enabled = false;
        s.run(
            &|_| 20.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: None,
                acks: false,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "a gated display whose path carried what was sent moves nothing"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        let t = s.run(
            &|_| 20.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 10,
                sent_kbps: None,
            },
        );
        s.state.backpressure_enabled = false;
        s.run(
            &|_| 20.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: None,
                acks: false,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(s.rates().is_empty(), "nor after a window of a single ack");

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        let t = s.flat(20.0, t, 0.5, Some(1000.0));
        s.module.rates.borrow_mut().clear();
        s.state.backpressure_enabled = false;
        s.run(
            &|_| 20.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: None,
                acks: false,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        let rates = s.rates();
        assert!(
            !rates.is_empty() && *rates.last().unwrap() < 4000,
            "a quarter carried counts as a queue of unknown depth: {rates:?}"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, Some(3000.0));
        s.state.backpressure_enabled = false;
        s.flat(220.0, t, 0.5, Some(3000.0));
        assert_eq!(
            s.rates(),
            vec![2550],
            "frames from before the gate shut still arriving are measured"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, Some(3000.0));
        let start = t;
        s.run(
            &|at| {
                if at < start + 0.1 {
                    20.0
                } else {
                    20.0 + (at - start - 0.1) * 500.0
                }
            },
            t,
            0.5,
            AckPlan {
                delivered_kbps: Some(3000.0),
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert_eq!(
            s.rates(),
            vec![2550],
            "a queue still building reads as one before the window stands"
        );
    }

    /// A small deterministic generator for the jitter scripts.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % 1_000_000) as f64 / 1_000_000.0
        }
        fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
            lo + (hi - lo) * self.next()
        }
    }

    #[test]
    fn jitter_and_retransmissions_never_read_as_a_queue() {
        let mut s = Steer::new();
        let rng = Rc::new(RefCell::new(Rng(1)));
        let r = rng.clone();
        let t = s.run(
            &move |_| {
                let mut g = r.borrow_mut();
                20.0 + g.uniform(0.0, 40.0) + g.uniform(0.0, 40.0)
            },
            0.0,
            600.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "round trips a Wi-Fi hop spreads over 80 ms are not a queue: {:?}",
            s.rates()
        );
        let r = rng.clone();
        s.run(
            &move |at| {
                let mut g = r.borrow_mut();
                20.0 + g.uniform(0.0, 40.0) + g.uniform(0.0, 40.0) + (at - t - 0.5).max(0.0) * 300.0
            },
            t,
            2.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            !s.rates().is_empty(),
            "while a queue building past that jitter still reads as one"
        );

        s.reset();
        let r = rng.clone();
        s.run(
            &move |_| {
                let mut g = r.borrow_mut();
                20.0 + g.uniform(0.0, 40.0) + g.uniform(0.0, 40.0)
            },
            0.0,
            600.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 5,
                sent_kbps: None,
            },
        );
        assert!(s.rates().is_empty(), "nor two acks a window");

        s.reset();
        let r = rng;
        s.run(
            &move |_| {
                let mut g = r.borrow_mut();
                let base = 100.0 + g.uniform(0.0, 2.0);
                base + if g.next() < 0.1 { 125.0 } else { 0.0 }
            },
            0.0,
            600.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "nor a lossy path's late round trips: {:?}",
            s.rates()
        );
    }

    #[test]
    fn moments_and_bursts_move_nothing_while_an_encoder_over_its_target_does() {
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.state.backpressure_enabled = false;
        s.flat(20.0, t, 0.5, None);
        assert!(
            s.rates().is_empty(),
            "a gate shut on a moment's delay backs nothing off"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        let start = t;
        s.run(
            &move |at| 150.0 - (at - start) * 60.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: Some(4500.0),
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "frames held back and delivered together, faster than the rate, are not a queue"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.flat(120.0, t, 0.5, Some(4500.0));
        assert_eq!(
            s.rates(),
            vec![3825],
            "a queue behind an encoder running over its target reads as one"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        let start = t;
        s.run(
            &move |at| {
                if at < start + 0.25 {
                    20.0
                } else {
                    (190.0 - (at - start - 0.25) * 800.0).max(20.0)
                }
            },
            t,
            0.5,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert!(
            s.rates().is_empty(),
            "the frames behind a key frame's burst arrive ever sooner"
        );
    }

    #[test]
    fn a_key_frame_closing_a_window_behind_jitter_is_lone() {
        let mut s = Steer::new();
        s.target = 8000.0;
        let (mut t, mut sent) = (0.0f64, 0u64);
        for i in 0..200 {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            let big = i % 100 == 50;
            sent += 1250 + if big { 100_000 } else { 0 };
            s.state.sent_bytes = sent;
            s.state.note_round_trip(
                20.0 + f64::from(i % 3) + if big { 16.0 } else { 0.0 },
                sent,
                t,
            );
            if i % 10 == 9 {
                s.steer(t);
            }
        }
        for rtt in [20.0, 21.0, 22.0] {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            sent += 1250;
            s.state.sent_bytes = sent;
            s.state.note_round_trip(rtt, sent, t);
        }
        sent += 350_000;
        s.state.sent_bytes = sent;
        t = ((t + 0.3) * 1000.0).round() / 1000.0;
        s.state.note_round_trip(177.0, sent, t);
        s.steer(t);
        assert!(
            s.rates().is_empty(),
            "a restart's key frame acked last in a window moves nothing: {:?}",
            s.rates()
        );
    }

    #[test]
    fn a_restarted_stream_is_measured_from_its_restart() {
        let mut s = Steer::new();
        s.target = 8000.0;
        let (mut t, mut sent) = (0.0f64, 0u64);
        for i in 0..200 {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            sent += 1250;
            s.state.sent_bytes = sent;
            s.state.note_round_trip(20.0 + f64::from(i % 3), sent, t);
            if i % 10 == 9 {
                s.steer(t);
            }
        }
        for rtt in [20.0, 21.0, 22.0] {
            t = ((t + 0.05) * 1000.0).round() / 1000.0;
            sent += 1250;
            s.state.sent_bytes = sent;
            s.state.note_round_trip(rtt, sent, t);
        }
        t = ((t + 6.0) * 1000.0).round() / 1000.0;
        s.state.start_link_window(t);
        sent += 80_000;
        let key = sent;
        sent += 250_000;
        s.state.sent_bytes = sent;
        t = ((t + 0.3) * 1000.0).round() / 1000.0;
        s.state.note_round_trip(177.0, key, t);
        t = ((t + 0.14) * 1000.0).round() / 1000.0;
        s.state.note_round_trip(317.0, key + 89_000, t);
        s.steer(t);
        assert!(s.rates().iter().all(|r| *r > 2000), "{:?}", s.rates());
    }

    #[test]
    fn windows_with_nothing_acked_trickles_and_takeovers() {
        let mut s = Steer::new();
        let t = s.flat(20.0, 0.0, 5.0, None);
        let t = s.flat(120.0, t, 0.5, Some(3000.0));
        let n = s.rates().len();
        s.run(
            &|_| 20.0,
            t,
            10.0,
            AckPlan {
                delivered_kbps: None,
                acks: false,
                spike_at: None,
                every: 1,
                sent_kbps: None,
            },
        );
        assert_eq!(
            s.rates().len(),
            n,
            "windows with nothing acked move nothing"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.state.gate_moved_at = t + 0.1;
        s.flat(320.0, t, 0.5, Some(1000.0));
        assert_eq!(
            s.rates(),
            vec![3200],
            "a stall's late acks, the gate shut meanwhile, back off from what the path just delivered"
        );

        s.reset();
        let t = s.run(
            &|_| 20.0,
            0.0,
            5.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(200.0),
            },
        );
        let t = s.run(
            &|_| 170.0,
            t,
            0.45,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(200.0),
            },
        );
        s.state.sent_bytes += 100_000;
        s.run(
            &|_| 170.0,
            t,
            0.05,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(200.0),
            },
        );
        assert!(
            s.rates().is_empty(),
            "a path grown longer under a trickle cuts nothing when motion starts"
        );

        s.reset();
        let t = s.run(
            &|_| 20.0,
            0.0,
            5.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(40.0),
            },
        );
        s.run(
            &|_| 320.0,
            t,
            1.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(40.0),
            },
        );
        assert!(
            s.rates().is_empty(),
            "a still screen's trickle moves nothing on a queue"
        );

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.state.gate_moved_at = t + 0.2;
        s.run(
            &|_| 320.0,
            t,
            0.5,
            AckPlan {
                delivered_kbps: Some(3000.0),
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(0.0),
            },
        );
        assert_eq!(
            s.rates(),
            vec![3200],
            "a tick the gate held part of is not taken for a trickle"
        );

        s.reset();
        let t = s.flat(2.0, 0.0, 5.0, None);
        s.state.forget_path();
        s.flat(60.0, t, 5.0, None);
        assert!(
            s.rates().is_empty(),
            "a page taking the display over measures its own path"
        );
        s.reset();
        let t = s.flat(2.0, 0.0, 5.0, None);
        s.flat(60.0, t, 1.0, None);
        assert!(
            !s.rates().is_empty(),
            "where the old path's floor stayed, that round trip read as one"
        );
    }

    /// Frames of a budget each at `fps`, every one acked once its bytes crossed a path of
    /// `path_kbps` behind whatever is still queued, the steer running every half second.
    fn frames_at(s: &mut Steer, fps: f64, path_kbps: f64, start: f64, seconds: f64) {
        let (mut t, mut free, mut tick) = (start, start, start);
        let step = 1.0 / fps;
        while t < start + seconds - 1e-9 {
            t = ((t + step) * 10000.0).round() / 10000.0;
            let budget = s.current() * 125.0 / fps;
            s.state.sent_bytes += budget as u64;
            s.acked_bytes += budget;
            free = free.max(t) + budget * 8.0 / (path_kbps * 1000.0);
            s.state
                .note_round_trip(20.0 + (free - t) * 1000.0, s.acked_bytes as u64, free);
            if free >= tick + 0.5 {
                tick = free;
                s.steer(free);
            }
        }
    }

    #[test]
    fn completed_delivery_includes_the_first_completed_frame() {
        let acks = VecDeque::from([(20.0, 20.0, 1000), (20.5, 20.0, 1500), (21.0, 20.0, 3000)]);
        assert_eq!(completed_delivery_bps(&acks, 20.0), Some(16_000.0));
        assert_eq!(
            completed_delivery_bps(
                &VecDeque::from([(20.5, 20.0, 1500), (21.0, 20.0, 3000)]),
                20.0
            ),
            None,
            "without an anchor there is no whole span to infer from"
        );
        assert_eq!(completed_delivery_bps(&acks, 21.0), None);
        let first = VecDeque::from([(0.5, 20.0, 1000)]);
        assert_eq!(completed_delivery_bps(&first, 0.0), Some(16_000.0));
    }

    #[test]
    fn low_frame_rates_over_a_path_a_little_faster_move_nothing() {
        let mut s = Steer::new();
        let t = s.run(
            &|_| 20.0,
            0.0,
            5.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(40.0),
            },
        );
        frames_at(&mut s, 8.0, 5000.0, t, 15.0);
        assert!(s.rates().is_empty(), "{:?}", s.rates());
        assert_eq!(
            s.module.links.borrow().last(),
            Some(&4500),
            "the cleanup may run at most of what that path carries"
        );
        s.reset();
        let t = s.run(
            &|_| 20.0,
            0.0,
            5.0,
            AckPlan {
                delivered_kbps: None,
                acks: true,
                spike_at: None,
                every: 1,
                sent_kbps: Some(40.0),
            },
        );
        frames_at(&mut s, 8.0, 3200.0, t, 5.0);
        let rates = s.rates();
        assert!(
            !rates.is_empty() && rates[0] < 3200,
            "over a path slower than the rate their queue backs the rate off: {rates:?}"
        );
    }

    /// A path giving the stream `share_kbps` through a queue of its own, behind `cross_ms` of
    /// queue other traffic keeps standing; the end time and the floor each second.
    fn shared_path(
        s: &mut Steer,
        queue_kbit: &mut f64,
        start: f64,
        seconds: f64,
        share_kbps: f64,
        content_kbps: f64,
        cross_ms: f64,
    ) -> (f64, Vec<f64>) {
        let mut t = start;
        let mut floors = Vec::new();
        while t < start + seconds - 1e-9 {
            let offered = content_kbps.min(s.current());
            let before = *queue_kbit;
            *queue_kbit = (before + (offered - share_kbps) * 0.05).max(0.0);
            let delivered = offered + (before - *queue_kbit) / 0.05;
            let rtt = 20.0 + cross_ms + *queue_kbit / share_kbps * 1000.0;
            t = s.run(
                &|_| rtt,
                t,
                0.05,
                AckPlan {
                    delivered_kbps: Some(delivered),
                    acks: true,
                    spike_at: None,
                    every: 1,
                    sent_kbps: Some(offered),
                },
            );
            if (t - t.round()).abs() < 1e-6 {
                floors.push(s.state.rtt_floor_ms.unwrap_or(0.0));
            }
        }
        (t, floors)
    }

    /// While a queue other traffic keeps holds the floor raised the steer learns no wall, as a
    /// stream climbing for its share needs; once the floor falls back the share is over.
    #[test]
    fn a_floor_other_traffic_raised_holds_no_wall_until_it_falls() {
        let mut s = Steer::new();
        let mut q = 0.0;
        let (mut t, _) = shared_path(&mut s, &mut q, 0.0, 30.0, 1000.0, 1500.0, 0.0);
        let mut walled = 0;
        let mut raised = false;
        for _ in 0..60 {
            let (next, floors) = shared_path(&mut s, &mut q, t, 1.0, 300.0, 1500.0, 65.0);
            t = next;
            if floors.last().is_some_and(|f| *f > 80.0) {
                raised = true;
                assert!(s.state.link_shared_from_ms.is_some_and(|from| from < 25.0));
                walled += usize::from(
                    s.state
                        .link_steer
                        .as_ref()
                        .is_some_and(|steer| steer.wall_kbps().is_some()),
                );
            }
        }
        assert!(raised && walled == 0, "{raised} {walled}");
        let (_, floors) = shared_path(&mut s, &mut q, t, 2.0, 300.0, 1500.0, 0.0);
        assert!(
            floors[0] < 25.0 && s.state.link_shared_from_ms.is_none(),
            "{floors:?}"
        );
    }

    /// A queue other traffic keeps standing becomes the floor of a stream it cut to under half
    /// what the path delivered (the other flow took most of it), and the stream keeps its share;
    /// one that learned its path's wall and keeps the path rides the wall through it, the floor
    /// where it was.
    #[test]
    fn a_queue_other_traffic_keeps_standing_becomes_the_floor() {
        let mut walled = Steer::new();
        let mut walled_q = 0.0;
        let (t, _) = shared_path(&mut walled, &mut walled_q, 0.0, 30.0, 1000.0, 1500.0, 0.0);
        assert!(
            walled
                .state
                .link_steer
                .as_ref()
                .is_some_and(|steer| steer.wall_kbps().is_some())
        );
        let cuts = walled.rates().len();
        let (_, floors) = shared_path(&mut walled, &mut walled_q, t, 60.0, 1000.0, 1500.0, 65.0);
        let late: Vec<i64> = walled.rates()[cuts..]
            .iter()
            .rev()
            .take(10)
            .copied()
            .collect();
        assert!(
            floors.iter().all(|f| *f < 25.0)
                && *late.iter().min().unwrap() >= 900
                && walled.current() >= 900.0,
            "{late:?} {} {floors:?}",
            walled.current()
        );
        let mut s = Steer::new();
        let mut q = 0.0;
        let (t, _) = shared_path(&mut s, &mut q, 0.0, 30.0, 1000.0, 1500.0, 0.0);
        let cuts = s.rates().len();
        let (t, floors) = shared_path(&mut s, &mut q, t, 60.0, 300.0, 1500.0, 65.0);
        eprintln!(
            "RATES {:?} {} {:?}",
            &s.rates()[cuts..],
            s.current(),
            floors
        );
        let settled = floors.iter().position(|f| *f > 80.0);
        assert!(
            settled.is_some_and(|i| i <= 10) && (85.0..=90.0).contains(floors.last().unwrap()),
            "{settled:?} {floors:?}"
        );
        let rates = s.rates();
        let late: Vec<i64> = rates[cuts..].iter().rev().take(10).copied().collect();
        assert!(
            !late.is_empty() && *late.iter().min().unwrap() > 200 && s.current() > 250.0,
            "{late:?} {}",
            s.current()
        );
        let (_, floors) = shared_path(&mut s, &mut q, t, 2.0, 300.0, 1500.0, 0.0);
        assert!(
            floors[0] < 25.0,
            "a lower round trip lowers the floor again at once: {floors:?}"
        );

        for busy_kbps in [3000.0, 12000.0] {
            s.reset();
            let mut q = 0.0;
            let (t, _) = shared_path(&mut s, &mut q, 0.0, 10.0, 1000.0, 500.0, 0.0);
            let (_, floors) = shared_path(&mut s, &mut q, t, 120.0, 1000.0, busy_kbps, 0.0);
            let max_floor = floors.iter().copied().fold(0.0, f64::max);
            assert!(
                !s.rates().is_empty() && max_floor < 25.0,
                "a stream filling a slow path by itself never moves the floor: {max_floor}"
            );
        }

        s.reset();
        let mut q = 0.0;
        let (t, _) = shared_path(&mut s, &mut q, 0.0, 30.0, 3000.0, 12000.0, 0.0);
        let (_, floors) = shared_path(&mut s, &mut q, t, 120.0, 3000.0, 12000.0, 65.0);
        let max_floor = floors.iter().copied().fold(0.0, f64::max);
        assert!(
            max_floor < 25.0 && s.current() > 1500.0,
            "a stream held at its share under another flow's queue never moves the floor: {max_floor} {}",
            s.current()
        );
    }

    #[test]
    fn a_display_steered_up_reports_the_rate_it_runs_at_and_the_cut_names_the_loops_lateness() {
        let mut s = Steer::new();
        s.state.link_kbps = Some(1000.0);
        s.flat(20.0, 0.0, 20.0, None);
        assert_eq!(s.rates().last(), Some(&4000));
        assert_eq!(s.current(), 4000.0);

        s.reset();
        let t = s.flat(20.0, 0.0, 5.0, None);
        s.state.loop_late_ms = 120.0;
        s.flat(320.0, t, 0.5, Some(3000.0));
        assert_eq!(s.rates().len(), 1, "{:?}", s.rates());
    }

    #[test]
    fn a_burst_over_a_trickle_backs_off_from_what_the_path_carried_through_it() {
        let mut s = Steer::new();
        s.target = 8000.0;
        let (mut t, mut sent) = (0.0f64, 0u64);
        for i in 0..100 {
            t = ((t + 0.1) * 1000.0).round() / 1000.0;
            sent += 2500;
            s.state.sent_bytes = sent;
            s.state.note_round_trip(145.0 + f64::from(i % 2), sent, t);
            if i % 5 == 4 {
                s.steer(t);
            }
        }
        for _ in 0..2 {
            t = ((t + 0.1) * 1000.0).round() / 1000.0;
            sent += 2500;
            s.state.sent_bytes = sent;
            s.state.note_round_trip(145.0, sent, t);
        }
        let burst_at = t;
        s.state.sent_bytes = sent + 6 * 60_000;
        for k in 1..6 {
            sent += 60_000;
            s.state.note_round_trip(
                145.0 + 48.0 * f64::from(k),
                sent,
                ((burst_at + 0.048 * f64::from(k)) * 1000.0).round() / 1000.0,
            );
        }
        s.steer(((burst_at + 0.25) * 1000.0).round() / 1000.0);
        let rates = s.rates();
        assert!(
            rates.iter().all(|&r| r >= 6000),
            "the burst's queue is measured against what the path carried through it, near 10 Mbit/s, not the trickle's 0.2: {rates:?}"
        );
    }

    #[test]
    fn the_steer_keeps_a_cruise_and_a_queued_target_through_the_tick() {
        // A clean WebSockets tick past a backlog's drain restores the cruise.
        let mut steer = CongestionSteer::default();
        let current = steer.target(crate::ws::steer::tests::tick_of(
            [6000.0, 6000.0, 1000.0, 5_000_000.0, 0.0, 0.0],
            [Some(0.5), Some(6_000_000.0), None, None],
        ));
        let module = Module::default();
        let mut state = DisplayLink::new();
        state.link_kbps = Some(current);
        state.link_tick_at = Some(0.8);
        state.rtt_floor_ms = Some(20.0);
        state.link_acks = (1..=10)
            .map(|i| {
                (
                    0.8 + f64::from(i) * 0.05,
                    20.0,
                    (f64::from(i) * 0.05 * 5_000_000.0 / 8.0) as u64,
                )
            })
            .collect();
        state.link_jitter_ms = Some(0.0);
        state.link_steer = Some(steer);
        state.sent_bytes = 375_000;
        state.link_tick_sent = Some(0);
        state.steer_bitrate_to_link(
            "primary",
            1.3,
            6000.0,
            (1000.0, 12000.0),
            Some(&module),
            PadPermit::default(),
        );
        assert_eq!(state.link_kbps, Some(4250.0));
        assert_eq!(module.rates.borrow().clone(), vec![4250]);

        // A queued target is kept through the settle.
        let mut steer = CongestionSteer::default();
        let value = steer.target(crate::ws::steer::tests::tick_of(
            [6000.0, 6000.0, 1000.0, 2_121_025.0, 351.0 / 596.0, 31.0],
            [Some(0.186_666_666_666_667_42), None, None, None],
        ));
        assert_eq!(value.round(), 1803.0);
        let module = Module::default();
        let mut state = DisplayLink::new();
        state.link_kbps = Some(1803.0);
        state.link_tick_at = Some(31.5);
        state.sent_bytes = (0.5 * 1_797_770.0 / 8.0) as u64;
        state.link_tick_sent = Some(0);
        state.rtt_floor_ms = Some(20.0);
        state.link_acks = (1..=10)
            .map(|i| {
                (
                    31.5 + f64::from(i) * 0.05,
                    208.416_666_666_665_12,
                    (f64::from(i) * 0.05 * 1_797_770.0 / 8.0) as u64,
                )
            })
            .collect();
        state.link_jitter_ms = Some(0.0);
        state.link_steer = Some(steer);
        state.steer_bitrate_to_link(
            "primary",
            32.0,
            6000.0,
            (1000.0, 12000.0),
            Some(&module),
            PadPermit::default(),
        );
        assert_eq!(state.link_kbps, Some(1803.0));
        assert!(module.rates.borrow().is_empty());
    }

    /// A delta frame sent in several messages counts whole toward the largest the link has
    /// sent, for its window and the next, and a capped CRF display's ceiling is that frame on
    /// every frame of its rate, from the start rate up, within the configured one and never
    /// under the rate the link holds.
    #[test]
    fn a_peaks_ceiling_is_its_largest_frame_every_frame() {
        let mut link = DisplayLink::new();
        assert_eq!(link.peak_ceiling(1_000_000.0, 60.0), START_KBPS);
        link.note_frame(1, 30_000, false, 0.0);
        link.note_frame(1, 37_000, false, 0.001);
        link.note_frame(2, 5_000, false, 0.017);
        link.note_frame(3, 900_000, true, 0.033);
        assert_eq!(
            link.largest_frame(),
            67_000,
            "a key frame counts for nothing"
        );
        assert_eq!(link.peak_ceiling(1_000_000.0, 60.0), 32_160.0);
        assert_eq!(link.peak_ceiling(1_000_000.0, 30.0), 16_080.0);
        assert_eq!(link.peak_ceiling(20_000.0, 60.0), 20_000.0);
        link.link_kbps = Some(50_000.0);
        assert_eq!(link.peak_ceiling(1_000_000.0, 60.0), 50_000.0);
        link.link_kbps = None;
        link.note_frame(4, 1_000, false, FRAME_WINDOW_S);
        assert_eq!(
            link.largest_frame(),
            67_000,
            "kept through the window after its own"
        );
        link.note_frame(5, 1_000, false, 2.0 * FRAME_WINDOW_S);
        assert_eq!(link.largest_frame(), 1_000);
    }

    /// A capped CRF display on a still screen is sounded as far as its ceiling and no further:
    /// over a path that queues nothing its peak lands on the ceiling its largest frame sets,
    /// 32 Mbit/s for 67 kB at 60 frames a second, with the padding never past `TOP` of it, and
    /// once a larger frame has raised the ceiling the next probe starts with no quiet to wait
    /// out and lands the peak there.
    #[test]
    fn a_still_crf_screen_is_sounded_as_far_as_its_peaks_ceiling() {
        let module = Module::default();
        let mut link = DisplayLink::new();
        link.link_kbps = Some(START_KBPS);
        link.capped = true;
        link.note_frame(1, 67_000, false, 0.0);
        let pad = PadPermit {
            announced: true,
            streaming: true,
            back_s: 0.0,
            paced: false,
        };
        let (mut acked, mut pad_bps) = (0.0, 0.0);
        let most = std::cell::Cell::new(0.0f64);
        let mut run = |link: &mut DisplayLink, start: f64, seconds: f64| {
            let (mut t, step) = (start, 0.05);
            while t < start + seconds - 1e-9 {
                t = ((t + step) * 1000.0).round() / 1000.0;
                let sent = (100_000.0 + pad_bps) / 8.0 * step;
                link.sent_bytes += sent as u64;
                link.pad_bytes += (pad_bps / 8.0 * step) as u64;
                acked += sent;
                link.note_round_trip(20.0, acked as u64, t);
                if ((t * 2.0) - (t * 2.0).round()).abs() < 1e-6 {
                    let ceiling = link.peak_ceiling(1_000_000.0, 60.0);
                    let outcome = link.steer_bitrate_to_link(
                        "display",
                        t,
                        ceiling,
                        (LO, 1_000_000.0),
                        Some(&module),
                        pad,
                    );
                    if let Some(bps) = outcome.pad_bps {
                        pad_bps = bps;
                        most.set(most.get().max(bps));
                    }
                }
            }
            t
        };
        let t = run(&mut link, 0.0, 14.0);
        assert_eq!(link.link_kbps, Some(32_160.0), "{:?}", module.rates);
        assert!(most.get() <= sounding::TOP * 32_160_000.0, "{most:?}");
        link.note_frame(2, 255_000, false, t);
        run(&mut link, t, 10.0);
        assert_eq!(link.link_kbps, Some(122_400.0), "{:?}", module.rates);
        assert!(most.get() <= sounding::TOP * 122_400_000.0, "{most:?}");
    }

    #[test]
    fn the_client_fps_estimate_follows_healthy_acks() {
        let mut link = DisplayLink::new();
        assert_eq!(link.estimate_client_fps(10, 60.0, 0.0), 60.0);
        assert_eq!(link.estimate_client_fps(20, 60.0, 0.1), 60.0, "too soon");
        let est = link.estimate_client_fps(25, 60.0, 0.5);
        assert!((est - (0.4 * 30.0 + 0.6 * 60.0)).abs() < 1e-9);
        link.backpressure_enabled = false;
        assert_eq!(
            link.estimate_client_fps(26, 60.0, 1.0),
            est,
            "held while throttled"
        );
    }
}
