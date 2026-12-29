/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Bounded video delivery for one (client, display) pair, and the frames every page holds.
//!
//! The fan-out offers every encoded chunk synchronously and never awaits a socket; each
//! relay's own task drains its backlog. One slow client can therefore neither pace the other
//! clients nor back frames up into the shared pipeline: past its byte budget
//! (`VIDEO_RELAY_BUDGET_SECONDS` of stream at the configured bitrate) it drops its backlog.
//! Key frames are exempt from the budget (part of one is useless), so the true bound is the
//! budget plus one key frame burst. That budget is the only bound on a slow client: a send
//! waits for as long as its socket keeps draining, and only a socket that stops draining
//! costs the client its connection (`Client::send_live`). A send also waits while the path
//! is late and still delivering what it was handed (`Client::send_bulk`, `ws::flight`), so
//! the frames a narrowed path cannot take wait here, where the owner's gate counts them and
//! lets them go, and not in the path ahead of everything written after them. Where the
//! frames name what they predict from (below), they do not wait either: while the owner's
//! writer paces, a frame goes only as the path has room for it (`Flight::would_clear`), and
//! what arrives meanwhile is left out as a run the encoder predicts past, so the owner is
//! sent the frame rate its path carries, each frame the newest there was, whatever its
//! encoder made of the rate the steer asked for (software H.264 at its coarsest makes a
//! moving 720p frame of noise 12 KiB, at any target). An encoder that keeps one reference
//! cannot predict past a run and would answer each with a key frame, which at its coarsest
//! takes the path longer than the next run lasts: a software one takes its own depth at the
//! first run it is told of instead (`RelayHost::relay_lost`), one left out on the paced path
//! being told as that path's though the path lapsed before the tell, as it may in a gate or
//! while the run waits (`Inner::lost_paced`). A deeper encoder holds only so many frames,
//! and a run that waits out a key frame's crossing on a narrow path outlasts them; so a run
//! that reaches `VIDEO_RELAY_REACH_FRAMES` with no room is told at once, where the encoder
//! predicts past it (`RelayHost::predicts_past`), and the frame predicting past it goes
//! whatever the room, as the frame a `frame_num` wrap falls on does, one at a time, the next
//! such frame waiting until the page counted the last: where the writer sends it behind what
//! is in flight (`goes_past_room`), the newest message there being no more than the path
//! holds on time, and its own crossing at the rate the path delivers is shorter than a run
//! takes to reach its reach. Behind a key frame the path does not hold on time, the writer
//! keeps the frame until the page counted the key frame whole, and the run behind it is past
//! its reach by then; a frame that large would leave the run behind it past its reach all
//! the same. Either is left out, and the run waits for room as any other, as does a run that
//! reaches its reach while the last such frame has not crossed. In a cascade, where each run
//! is answered with a key frame, one such frame goes in each `FLIGHT_SETTLE_S`: one that
//! does not bridge has the next key frame written behind it, where the flight's settle
//! counts only key frames written alone, the reading that ends a cascade
//! (`Flight::note_stamp`); the others wait for room and are told then, as on any page
//! (`Inner::cascade_holds`). A run of a cascade whose frame before it the encoder no longer
//! holds (`RelayHost::holds_before`), answered with a key frame whenever it is told, is told
//! once nothing is in flight, not with room behind a key frame, so that key frame too goes
//! out alone, or once its recovery window has passed (`VIDEO_RELAY_LOST_RECOVERY_SECONDS`);
//! one it still predicts past is told as ever. What is left out stands behind the path to
//! the steer as what waits does (`left_out_frames`), and keeps the writer pacing (`Waiting`)
//! until the stream fits.
//!
//! A frame that refines a still screen is not left out but not coded: the encoder asks before each
//! (`VideoRelay::cleanup_room`), and codes it where a page has room (`cleanup_goes`). Left out at
//! 60 a second on a path that lost 3 % of its segments, such frames ran past the encoder's
//! references within a round trip or two, and the key frame that answered them, coarse at the cut
//! rate, crossed no sooner than the next run was as long: a still page of text fell from 47 dB to
//! 20 and stayed there.
//!
//! Nor does a software session code a frame of a screen in motion for a path that has no room for
//! it: the capture asks before it reads the screen (`VideoRelay::frame_room`), waits, and then reads
//! the newest there is, and the frame coded on the relay's word goes. At 3840x2160 software H.264
//! keeps five references, and a page of 4:4:4 text that is flung comes to 390 kB a frame at its
//! coarsest: 20 Mbit/s took six a second of the fifteen coded, and runs as long as the references
//! were left out, each answered with a key frame larger still. A page whose messages go apart is not
//! waited for: beside short stalls of its path the picture stood still for seconds. No page is
//! while `FRAMES_WAIT` in `server` is off.
//!
//! Where the encoder names the frame each one predicts from (a whole-frame session; the wire
//! header's last field), a page that does not own its display is served as a selective
//! forwarding unit serves a receiver on a narrow link: one stream for every page, each sent
//! what its link carries. A delta frame finding `VIDEO_RELAY_ROOM_FRAMES` of the page's frames
//! still on their way out of this host (`frames_ahead`), or its queue `VIDEO_RELAY_LAG_SECONDS`
//! past the path's round trip (`lag`, read end to end from a ping written behind the frames),
//! is left out, which opens a run; the frames predicting from it are held back, and once the
//! page has room the encoder is told the run's first frame is lost to it (`RelayHost::relay_lost`,
//! the client's own `LOST_FRAME`). Its next frame predicts from the last frame the page was
//! sent and goes out, so the page keeps a frame rate its link carries and the shared stream
//! carries no key frame for it. A run past `VIDEO_RELAY_REACH_FRAMES` is reported without
//! waiting for room, while the encoder still holds the frame to predict from. Only a run the
//! encoder has not predicted past in `VIDEO_RELAY_LOST_RECOVERY_SECONDS` falls back to the
//! key frame gate; elsewhere a drop skips ahead to the next key frame.
//!
//! Each frame a relay writes is one its page holds (`CommonFrames`, joined at a key frame and
//! left at the gate and at a `REQUEST_KEYFRAME` of the page's the server takes), and the
//! display's encoder is told of each frame every page holds. An encoder that keeps long-term
//! references then pins the newest such anchor, so a run of any depth is predicted past on its
//! report, and flags an anchor predicting from such a frame (`FRAME_ANCHOR`), which every page
//! decodes: it goes to a page without room as a key frame does, unless the page is too far
//! behind for one, and ends the page's run.
//!
//! The read of the page's queue moves its floor onto a least round trip that stood
//! `VIDEO_RELAY_LAG_SECONDS` or more past it through `VIDEO_RELAY_SETTLE_SECONDS` of pongs (a
//! queue other traffic keeps standing on the page's path, or a route onto a longer one), and a
//! lower round trip takes it back down; a queue of the page's own drains within that span while
//! the relay leaves its frames out, so it never settles there.
//!
//! The owner's relay also writes the padding its display's path probe asks for
//! (`set_padding`): `0x07` chunks of `PAD_STEP_S` of the probe's rate, written only while no
//! frame waits and the writer paces nothing (`ws::flight`), so a frame waits behind one chunk at most, each counted in what the display
//! sent (`RelayHost::note_padding`), with a ping behind a chunk every `PAD_PING_S` while no frame
//! awaits its ack, whose pong acks the bytes sent through it for the steer and for the path's
//! sounding (`ws::sounding`), which reads a queue building on a still screen from the pongs
//! alone. Forty milliseconds keep the pings the uplink clock holds (`PENDING_MAX`) over a
//! second of queue. A train (`send_train`) is one such chunk between two pings, whose pongs come
//! back as far apart as the path spread it (`ws::trains`).
//!
//! Reference-chain safety is tracked per stripe row (the header's `stripe_y`): one capture
//! frame can mix IDR and delta stripes, so after any drop a row's delta chunks stay gated
//! until that row's own IDR arrives. JPEG chunks have no reference chain: never gated, and a
//! drop only costs a repaint request. A fresh relay starts fully gated, so a joining client
//! waits for a key frame instead of decoding mid-GOP garbage.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use log::info;
use parking_lot::Mutex;
use pixelflux::CodedFrame;
use tokio::sync::Notify;

use crate::core::DisplayId;
use crate::display::capture::{CommonFrames, FRAME_ANCHOR, FRAME_NUM_WRAP, LOST_FRAME_MEMORY};
use crate::ws::client::{BulkPacing, Client, ClientId, Frame, Waiting};
use crate::ws::flight::FLIGHT_SETTLE_S;
use crate::ws::link::{DisplayLink, RTT_SAMPLE_SANE_MAX_MS};
use crate::ws::now;
use crate::ws::protocol::{OPCODE_PADDING, OPCODE_VIDEO, splice_chop};
use crate::ws::steer::ConnectionVerdict;

/// Per-client video backlog bound as seconds of stream at the configured bitrate, floored so
/// low-bitrate streams still absorb transport jitter.
pub const VIDEO_RELAY_BUDGET_SECONDS: f64 = 2.0;
pub const VIDEO_RELAY_BUDGET_MIN_BYTES: usize = 4 * 1024 * 1024;
/// Floor between one relay's key frame re-requests while gated: pixelflux collapses concurrent
/// requests into one flag, so this only bounds the IDR bitrate a hopeless client can add.
pub const VIDEO_RELAY_SYNC_FLOOR_SECONDS: f64 = 1.0;
/// How long a relay holds back a client's frames that predict from frames it dropped, waiting
/// for the encoder to predict past them, before it asks for a key frame instead; the page's
/// own decode gate waits as long.
pub const VIDEO_RELAY_LOST_RECOVERY_SECONDS: f64 = 1.0;
/// A page that does not own its display is sent a delta frame only while fewer than this many
/// of its frames are still on their way out of this host, and while the oldest ping written
/// behind its frames has gone unanswered no longer than the round trip and this lag.
pub const VIDEO_RELAY_ROOM_FRAMES: usize = 3;
pub const VIDEO_RELAY_LAG_SECONDS: f64 = 0.1;
pub const VIDEO_RELAY_PING_SECONDS: f64 = 0.05;
/// How long a page's least round trip stands `VIDEO_RELAY_LAG_SECONDS` past its floor before it
/// becomes the floor.
pub const VIDEO_RELAY_SETTLE_SECONDS: f64 = 3.0;
/// Padding: the stretch of the probe's rate one chunk carries, how often a chunk has a ping
/// behind it, and the chunk's bounds in bytes.
pub const PAD_STEP_S: f64 = 0.02;
pub const PAD_PING_S: f64 = 0.04;
/// The least two pongs come back apart, for the train between them.
pub const TRAIN_TICK_S: f64 = 0.001;
pub const PAD_CHUNK_MIN: usize = 1200;
pub const PAD_CHUNK_MAX: usize = 256 * 1024;

/// The largest padding chunk; each chunk is a slice of it.
static PADDING: LazyLock<Bytes> = LazyLock::new(|| {
    let mut chunk = vec![0u8; PAD_CHUNK_MAX];
    chunk[0] = OPCODE_PADDING;
    Bytes::from(chunk)
});
/// Frames a run may span before the encoder is told without waiting for the page's room.
pub const VIDEO_RELAY_REACH_FRAMES: u32 = 5;
/// A page this far behind is too far to be answered without room: it waits for a key frame.
pub const VIDEO_RELAY_FAR_FRAMES: usize = 12;
pub const VIDEO_RELAY_FAR_SECONDS: f64 = 1.0;
/// How long a run may wait for the page's room where the encoder pins an anchor every page holds.
pub const VIDEO_RELAY_ANCHORED_RECOVERY_SECONDS: f64 = 4.0;
/// An anchor goes to a page without room only while its queue stands under this past the round trip.
pub const VIDEO_RELAY_ANCHOR_SECONDS: f64 = 0.25;
/// The display's owner is sent a delta frame while its writer paces its path (`ws::flight`),
/// or did within this long, only as the path has room for it with none of its frames still
/// on their way out of this host: a pacing that lets up between two frames is one stretch.
pub const VIDEO_RELAY_PACED_SECONDS: f64 = 0.1;
/// How long after one of the owner's frames was left out its writer is told that frames
/// wait (`Waiting`): what a paced path has no room for is left out, not queued, and the
/// path is paced until its stream fits it for this long.
pub const VIDEO_RELAY_LEFT_OUT_SECONDS: f64 = 0.25;
/// How many of the frames a relay sent it remembers, as far back as a frame may predict from.
pub const VIDEO_RELAY_SENT_MEMORY: usize = 4096;
/// How many frames ahead of a possible `frame_num` wrap an open run is reported.
pub const VIDEO_RELAY_WRAP_LEAD: u32 = 2;
/// H.264's id in the wire header's codec nibble.
pub const WIRE_H264: u8 = 1;
/// Bytes of the video wire header.
const VIDEO_HEADER_LEN: usize = 12;

/// One encoded chunk as the fan-out offers it: the stripe's bytes shared with the encoder's
/// buffer, header included.
#[derive(Clone, Debug)]
pub struct RelayItem {
    pub data: Bytes,
    /// Optional serialized Y-X banded chop mask captured atomically with this frame.
    pub chop: Option<Bytes>,
    /// The low sixteen bits of pixelflux's frame counter, as the wire and the acks carry it.
    pub frame_id: u16,
    /// When the frame was captured, `CLOCK_MONOTONIC` nanoseconds, zero where unstamped.
    pub capture_ns: i64,
    /// When its encode started, on the same clock.
    pub encode_start_ns: i64,
    /// When its encode ended, on the same clock.
    pub encode_end_ns: i64,
}

/// The fields of a `0x04` header a relay reads.
#[derive(Clone, Copy, Debug)]
struct VideoHeader {
    key: bool,
    anchor: bool,
    codec: u8,
    frame_id: u16,
    row: u16,
    reference: u16,
}

fn video_header(data: &[u8]) -> Option<VideoHeader> {
    if data.len() < VIDEO_HEADER_LEN || data[0] != OPCODE_VIDEO {
        return None;
    }
    Some(VideoHeader {
        key: data[1] & 0x0F == 0x01,
        anchor: data[1] & FRAME_ANCHOR != 0,
        codec: data[1] >> 4,
        frame_id: u16::from_be_bytes([data[2], data[3]]),
        row: u16::from_be_bytes([data[4], data[5]]),
        reference: u16::from_be_bytes([data[10], data[11]]),
    })
}

/// What became of a page's run of frames left out: the `event` label of the
/// `websockets_relay_runs` metric. Every run opens once and ends at most once, as one of the
/// last three.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunEvent {
    /// A frame left out opened a run.
    Opened,
    /// The encoder was told of the run's first frame (`RelayHost::relay_lost`).
    Reported,
    /// A frame predicting past the run reached the page and ended it.
    PredictedPast,
    /// The run waited out its recovery window; the page waits for a key frame.
    TimedOut,
    /// A key frame, the byte budget, or the fan-out's lag ended the run.
    Reset,
}

impl RunEvent {
    /// The metric label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Reported => "reported",
            Self::PredictedPast => "predicted_past",
            Self::TimedOut => "timed_out",
            Self::Reset => "reset",
        }
    }
}

/// What a relay needs from the server it serves.
pub trait RelayHost: Send + Sync {
    /// Whether `client` is the page that owns `display_id`.
    fn owns_display(&self, client: ClientId, display_id: &str) -> bool;

    /// Whether the display's encoder predicts past a run of `VIDEO_RELAY_REACH_FRAMES` with a
    /// delta frame: an x264 session whose buffer holds the run, the frame before it and the
    /// one the encoder is coding as it is told (`holds_before`). One that keeps one reference,
    /// or whose level holds fewer frames at its size (five at 3840x2160 and 60 fps), answers
    /// it with a key frame.
    fn predicts_past(&self, display_id: &str) -> bool {
        self.holds_before(display_id, VIDEO_RELAY_REACH_FRAMES + 1)
    }

    /// Whether the display's encoder, told of a run of `run` frames as it codes the frame after
    /// them, still holds the frame before the run to predict past it from: an x264 session
    /// whose buffer holds the run and that frame. Where it does not, the run is answered with
    /// a key frame whenever it is told.
    fn holds_before(&self, display_id: &str, run: u32) -> bool;

    /// The time between the display's frames, in seconds: its capture's frame rate's.
    fn frame_interval(&self, display_id: &str) -> f64;

    /// Tell the encoder a relay left `frame_id` and the frames after it out, as the client's
    /// own `LOST_FRAME` would; a run past its `reach` is taken as a key frame request is (once
    /// a second from a page that does not own the display). A run left out on its owner's
    /// paced path (`paced`, though the path lapsed since) has an encoder that keeps one
    /// reference take its own depth instead, reopening on the key frame that ends the run.
    /// False when refused.
    fn relay_lost(
        &self,
        client: ClientId,
        display_id: &str,
        frame_id: u16,
        reach: bool,
        paced: bool,
    ) -> bool;

    /// Run `f` over the display's common frames (`held`: written to the socket, else handed
    /// to a relay's queue), which tell the encoder themselves of a frame every page holds.
    fn with_common_frames(
        &self,
        display_id: &str,
        held: bool,
        f: &mut dyn FnMut(&mut CommonFrames<ClientId>),
    );

    /// A frame is being handed to the socket: stamped for the display's owner (`note_send`)
    /// and timed for the stats. Whether a ping is to be written behind the frame.
    fn note_send(&self, client: ClientId, display_id: &str, item: &RelayItem) -> bool;

    /// The page's connection verdict changed; it is told `CONNECTION poor` or `CONNECTION ok`.
    fn connection_verdict(&self, client: ClientId, poor: bool);

    /// The relay's socket died: the client leaves the registry.
    fn socket_died(&self, client: ClientId);

    /// The relay's drain task ended; the host forgets the relay where it still lists this one.
    fn relay_finished(&self, display_id: &str, relay: &Arc<VideoRelay>);

    /// Count a run `event` of a page of `display_id`.
    fn relay_run(&self, display_id: &str, event: RunEvent);

    /// A padding chunk of `size` bytes is being written: counted in what the display sent
    /// (`sent_bytes`, and `pad_bytes` apart), with the link it was counted in and the bytes
    /// sent through it; `None`, and nothing written, where `client` no longer owns the display
    /// or its gate is shut.
    fn note_padding(
        &self,
        client: ClientId,
        display_id: &str,
        size: usize,
    ) -> Option<(Arc<Mutex<DisplayLink>>, u64)>;

    /// A train of padding of `size` bytes is being written: the link it reads for, on the terms
    /// of `note_padding` but counted in nothing the display sent. The next frame's ack would
    /// claim its bytes, and beside the ack of the frame before read a rate the path never
    /// carried.
    fn train_link(
        &self,
        client: ClientId,
        display_id: &str,
        size: usize,
    ) -> Option<Arc<Mutex<DisplayLink>>>;
}

/// What a page that asks for its stream again (`START_VIDEO`) holds of it
/// (`VideoRelay::page_holds`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageHolds {
    /// Every frame sent since its last key frame, and none was left out: a page that hears nothing
    /// looks at a still screen, or at a queue on its path, and a key frame would add nothing.
    All,
    /// All but a run left out from this frame on, which nothing told the encoder of: the frame that
    /// would have is one the still screen never sent.
    AllBut(u16),
    /// Nothing it can go on from, or something it said it lost: it needs a key frame.
    Nothing,
}

/// What a relay answers the encoder before a frame of a still screen's cleanup
/// (`VideoRelay::cleanup_room`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupWord {
    /// The frame goes out at once.
    Room,
    /// The path has no room: the frame would be left out, as part of a run the encoder still
    /// predicts past.
    Full,
    /// The path has no room and its run is at the encoder's reach: one more frame left out and
    /// the run is answered with a key frame, for every page of the display.
    Reached,
}

/// Whether a cleanup frame is coded, by the word of each page's relay: where any page has room
/// for it, so none waits for a slower one, unless a slower one's run is at the encoder's reach,
/// which its room ends, or its recovery window. A display no page streams codes as ever.
pub fn cleanup_goes(words: impl IntoIterator<Item = CleanupWord>) -> bool {
    let mut words = words.into_iter().peekable();
    if words.peek().is_none() {
        return true;
    }
    let mut room = false;
    for word in words {
        match word {
            CleanupWord::Room => room = true,
            CleanupWord::Full => {}
            CleanupWord::Reached => return false,
        }
    }
    room
}

struct Inner {
    backlog: VecDeque<RelayItem>,
    backlog_bytes: usize,
    live_rows: HashSet<u16>,
    stopped: bool,
    next_sync_req: f64,
    verdict: ConnectionVerdict,
    sent: VecDeque<u16>,
    sent_set: HashSet<u16>,
    lost_run: u32,
    /// When each of the owner's frames was left out for want of room on a paced path, over
    /// the last second, its bytes, and whether the path was read late rather than only being
    /// opened: what is left out then is a queue.
    left_out: VecDeque<(f64, usize, bool)>,
    lost_since: f64,
    lost_first: Option<u16>,
    lost_told: bool,
    /// The open run was told on a paced path with no room (`repair`): the frame predicting
    /// past it goes whatever the room, where the writer sends it behind what is in flight
    /// and it crosses in time (`goes_past_room`).
    lost_early: bool,
    /// The last frame sent so to the owner's paced path while the page has not counted it:
    /// the next waits for it.
    forced: Option<u16>,
    /// The last run ended on a key frame, not on a frame predicting past it: the key frames of
    /// a cascade, each answering the run behind the last.
    cascade: bool,
    /// When a frame was last forced past a run in a cascade (`forward`).
    cascade_forced: Option<f64>,
    /// When the encoder was last told the path has room for a cleanup frame
    /// (`VideoRelay::cleanup_room`): the next frame is that one, and goes though the path turned
    /// late as it was coded, one before it is still on its way out of this host, or it came out
    /// larger than the one asked about.
    granted: Option<f64>,
    /// The last frame offered, whether it went or not (`VideoRelay::frame_room`).
    offered: Option<u16>,
    /// The words given for a frame captured now (`VideoRelay::frame_room`), each the frame it comes
    /// after: that frame goes, though the path has not quite cleared by then.
    told_room: VecDeque<u16>,
    /// The last frames captured on a word (`told_room`), which a gate that closes lets go.
    on_word: VecDeque<u16>,
    /// The open run, in a cascade and past the encoder's references, waits to be told until
    /// nothing is in flight (`repair`).
    alone_wait: bool,
    /// The open run was left out while its owner's path was paced (`repair`, the gate's
    /// `flush_for_gate`): it is told as that path's whenever it is told, though the path
    /// lapsed since, as it may while the run waits for nothing in flight or a gate drops it.
    lost_paced: bool,
    since_key: u32,
    numbered: bool,
    written: u64,
    marks: VecDeque<u64>,
    gauged: bool,
    pinged: f64,
    pongs: u64,
    rtt_floor: Option<f64>,
    /// The least round trip that stood past the floor through the settle span, and the
    /// round trips of that span, `(time, seconds)`.
    settled_floor: Option<f64>,
    recent_rtts: VecDeque<(f64, f64)>,
    anchored: bool,
    tracked: bool,
    gated: bool,
    lost_gated: bool,
    /// The page was told to start its decoders over, or asked for a key frame, since the last key
    /// frame it was sent.
    wants_key: bool,
    /// The oldest frame the page said it lost (`LOST_FRAME`) since the last frame it was sent that
    /// decodes without it.
    page_lost: Option<u16>,
    /// The padding the display's steer asks of this relay, until `pad_until`; when the next
    /// chunk is due, and when one last had a ping behind it.
    pad_bps: f64,
    pad_until: f64,
    pad_next: f64,
    pad_pinged: f64,
    /// The bytes of a train of padding to write once no frame waits (`send_train`).
    train: Option<usize>,
}

impl Inner {
    /// The bytes of the padding chunk due at `now`, or none.
    fn padding_due(&mut self, now: f64) -> Option<usize> {
        if self.pad_bps <= 0.0 || now >= self.pad_until || now < self.pad_next {
            return None;
        }
        self.pad_next = (self.pad_next + PAD_STEP_S).max(now - PAD_STEP_S);
        Some(((self.pad_bps * PAD_STEP_S / 8.0) as usize).clamp(PAD_CHUNK_MIN, PAD_CHUNK_MAX))
    }

    /// The frame `frame_id` is in the relay's hands: whether it was captured on the relay's word
    /// (`told_room`), which it takes.
    fn offer(&mut self, frame_id: u16) -> bool {
        self.offered = Some(frame_id);
        let word = self
            .told_room
            .iter()
            .position(|after| (1..0x8000).contains(&frame_id.wrapping_sub(*after)));
        let word = word.is_some_and(|i| self.told_room.remove(i).is_some());
        if word {
            // One waits here and two are to be coded at the most.
            while self.on_word.len() > 2 {
                self.on_word.pop_front();
            }
            self.on_word.push_back(frame_id);
        }
        word
    }

    fn remember_sent(&mut self, frame_id: u16) {
        if self.sent_set.insert(frame_id) {
            self.sent.push_back(frame_id);
        }
        while self.sent.len() > VIDEO_RELAY_SENT_MEMORY {
            if let Some(old) = self.sent.pop_front() {
                self.sent_set.remove(&old);
            }
        }
    }

    fn forget_sent(&mut self, frame_id: u16) {
        if self.sent_set.remove(&frame_id) {
            self.sent.retain(|f| *f != frame_id);
        }
    }

    fn clear_sent(&mut self) {
        self.sent.clear();
        self.sent_set.clear();
    }

    /// Count a frame lost to this client, starting a run where none is open; whether it
    /// opened one.
    fn lose(&mut self, frame_id: u16, now: f64) -> bool {
        self.lost_run += 1;
        if self.lost_first.is_none() {
            self.lost_first = Some(frame_id);
            self.lost_since = now;
            self.lost_told = false;
            return true;
        }
        false
    }

    /// Note one of the owner's frames, of `size` bytes, left out at `now` for want of room on a
    /// paced path. One left out while the path is only being opened is stream the encoder made, and
    /// no queue: nothing was read of what the path carries.
    fn left_out(&mut self, size: usize, now: f64, pacing: &BulkPacing) {
        self.left_out_since(now, 1.0);
        self.left_out.push_back((now, size, !pacing.opening));
    }

    /// How many of the owner's frames were left out within `span` seconds before `now`.
    fn left_out_since(&mut self, now: f64, span: f64) -> usize {
        while (self.left_out.front()).is_some_and(|(at, ..)| now - at > 1.0) {
            self.left_out.pop_front();
        }
        self.left_out
            .iter()
            .filter(|(at, _, queued)| *queued && now - at <= span)
            .count()
    }

    /// Whether a frame predicting past a run stays from going past the room for now: in a
    /// cascade, one went within `FLIGHT_SETTLE_S`. One forced behind a cascade's key frame
    /// that does not bridge has the next key frame written behind it, where the flight's
    /// settle counts only frames written alone (`Flight::note_stamp`), the one reading that
    /// ends a cascade on a narrow path; one in each settle span leaves it the others.
    fn cascade_holds(&self, now: f64) -> bool {
        self.cascade
            && self
                .cascade_forced
                .is_some_and(|at| now - at < FLIGHT_SETTLE_S)
    }

    /// The run is over: the encoder predicted past it, or a key frame came. Whether one was
    /// open.
    fn end_lost(&mut self) -> bool {
        let open = self.lost_first.is_some();
        self.lost_run = 0;
        self.lost_first = None;
        self.lost_since = 0.0;
        self.lost_told = false;
        self.lost_early = false;
        self.lost_gated = false;
        self.alone_wait = false;
        self.lost_paced = false;
        open
    }
}

/// Whether the frame predicting past a run told with no room goes to the owner's paced path
/// all the same, at a display's frame `interval` (`VideoRelay::forward`): the writer sends it
/// behind what is in flight (`BulkPacing::takes`), the newest message there being no more
/// than the path holds on time, and its own crossing at the rate the path delivers
/// (`BulkPacing::crossing`) is shorter than `VIDEO_RELAY_REACH_FRAMES` frame intervals. Older
/// messages in flight are counted first, so the writer takes the frame as they are, behind
/// the newest. A newest message the path does not hold on time, a key frame on a narrow path,
/// keeps the frame until the page counted it whole: the run behind the frame passes its reach
/// meanwhile and is answered with a key frame, and the frame goes out alone once the path is
/// empty, its round trip the path's least, which starts the flight's reading of a longer way
/// round over (`Flight::note_stamp`), the one reading that ends a run of key frames on such a
/// path. A frame that takes longer to cross than a run takes to reach its reach leaves the run
/// behind it past its reach all the same. Before a stamp has given a newly paced path a rate,
/// what it holds is unknown and the frame goes unless the newest message in flight is a key
/// frame; with no rate to tell the frame's own crossing by, that bound is not read.
pub(crate) fn goes_past_room(pacing: &BulkPacing, interval: f64) -> bool {
    pacing.takes
        && pacing
            .crossing
            .is_none_or(|crossing| crossing < f64::from(VIDEO_RELAY_REACH_FRAMES) * interval)
}

/// Bounded video delivery for one (client, display) pair.
pub struct VideoRelay {
    host: Arc<dyn RelayHost>,
    pub display_id: DisplayId,
    pub client: Arc<Client>,
    pub budget: usize,
    inner: Mutex<Inner>,
    wake: Notify,
}

impl VideoRelay {
    /// A relay for `client` on `display_id` with the skip-ahead `budget`.
    pub fn new(
        host: Arc<dyn RelayHost>,
        display_id: &str,
        client: Arc<Client>,
        budget: usize,
    ) -> Arc<VideoRelay> {
        Arc::new(VideoRelay {
            host,
            display_id: display_id.to_string(),
            client,
            budget,
            inner: Mutex::new(Inner {
                backlog: VecDeque::new(),
                backlog_bytes: 0,
                live_rows: HashSet::new(),
                stopped: false,
                next_sync_req: 0.0,
                verdict: ConnectionVerdict::new(),
                sent: VecDeque::new(),
                sent_set: HashSet::new(),
                lost_run: 0,
                left_out: VecDeque::new(),
                lost_since: 0.0,
                lost_first: None,
                lost_told: false,
                lost_early: false,
                forced: None,
                cascade: false,
                cascade_forced: None,
                granted: None,
                offered: None,
                told_room: VecDeque::new(),
                on_word: VecDeque::new(),
                alone_wait: false,
                lost_paced: false,
                since_key: 0,
                numbered: false,
                written: 0,
                marks: VecDeque::new(),
                gauged: false,
                pinged: 0.0,
                pongs: 0,
                rtt_floor: None,
                settled_floor: None,
                recent_rtts: VecDeque::new(),
                anchored: false,
                tracked: false,
                gated: false,
                lost_gated: false,
                wants_key: false,
                page_lost: None,
                pad_bps: 0.0,
                pad_until: 0.0,
                pad_next: 0.0,
                pad_pinged: 0.0,
                train: None,
            }),
            wake: Notify::new(),
        })
    }

    /// Start the drain task.
    pub fn start(self: &Arc<Self>) {
        let relay = self.clone();
        tokio::spawn(async move { relay.run().await });
    }

    /// Judge windows of `window_s` instead of the default, for the suites that shorten them.
    pub fn set_verdict_window(&self, window_s: f64) {
        self.inner.lock().verdict = ConnectionVerdict::with_window(window_s);
    }

    /// Count one chunk offered or held back and `missed` chunks that will not reach this
    /// client, telling its page when its connection verdict changes.
    fn judge(&self, inner: &mut Inner, missed: u64) {
        if let Some(poor) = inner.verdict.note(1, missed, now()) {
            self.host.connection_verdict(self.client.id, poor);
        }
    }

    /// Graceful: an in-flight send completes; canceling mid-frame would tear the framing on a
    /// socket that stays open for control.
    pub fn stop(&self) {
        {
            let mut inner = self.inner.lock();
            inner.stopped = true;
            inner.backlog.clear();
            inner.backlog_bytes = 0;
        }
        self.leave_common();
        self.wake.notify_one();
    }

    pub fn stopped(&self) -> bool {
        self.inner.lock().stopped
    }

    /// The page asked for a key frame: its decoder holds nothing it was sent, so the page holds
    /// no frame in common until it holds a key frame again.
    pub fn await_key_frame(&self) {
        self.leave_common();
    }

    fn leave_common(&self) {
        let client = self.client.id;
        for held in [false, true] {
            self.host
                .with_common_frames(&self.display_id, held, &mut |common| common.leave(&client));
        }
    }

    fn join_common(&self) {
        let client = self.client.id;
        for held in [false, true] {
            self.host
                .with_common_frames(&self.display_id, held, &mut |common| common.join(client));
        }
    }

    /// This client holds a video frame its relay wrote, or where not `held` was handed one its
    /// relay queued: a key frame, or a delta naming the one it predicts from, which this relay
    /// sends only where the client holds that one.
    fn hold(&self, inner: &Inner, data: &[u8], held: bool) {
        let Some(header) = video_header(data) else {
            return;
        };
        if inner.live_rows.contains(&header.row)
            && (header.key || header.reference != header.frame_id)
        {
            let client = self.client.id;
            self.host
                .with_common_frames(&self.display_id, held, &mut |common| {
                    common.hold(&client, header.frame_id, header.key)
                });
        }
    }

    /// ACK backpressure engaged: drop the undrained backlog and `item`, the chunk held back.
    /// A delivering client of a tracked stream keeps its rows: the frames dropped open a run,
    /// and once the gate lifts it resumes on the frame predicting past it (`ungate`). An
    /// anchor predicting from a frame the client was sent still goes, and so do the frames
    /// captured on the relay's word before it closed (`frame_room`), three at the most and none
    /// after them: dropped, they and what the encoder made of them would be a run as long as a
    /// software encoder's references at 3840x2160. Otherwise every row is
    /// gated, so the client resumes only at the IDR the lift requests. The chunks count against
    /// the connection unless `counted` is false (a stalled client is no judge of its link).
    pub fn flush_for_gate(&self, counted: bool, item: Option<RelayItem>) {
        // Read before this relay's lock is taken, as in `offer`.
        let paced = self.client.paced_within(VIDEO_RELAY_PACED_SECONDS);
        self.flush_for_gate_paced(counted, item, paced)
    }

    /// [`Self::flush_for_gate`] with the word of the client's writer: whether it paces the
    /// path, on which the run the gate opens or extends is the owner's paced path's.
    fn flush_for_gate_paced(&self, counted: bool, item: Option<RelayItem>, paced: bool) {
        let paced = paced && self.host.owns_display(self.client.id, &self.display_id);
        let mut inner = self.inner.lock();
        let at = now();
        let backlog_len = inner.backlog.len();
        let mut items: Vec<(RelayItem, bool)> =
            inner.backlog.drain(..).map(|i| (i, false)).collect();
        if let Some(item) = item {
            if let Some(header) = video_header(&item.data) {
                inner.offer(header.frame_id);
            }
            items.push((item, true));
        }
        let dropped_key = items
            .iter()
            .any(|(i, _)| video_header(&i.data).is_some_and(|h| h.key));
        if counted && inner.tracked && (inner.gated || !inner.live_rows.is_empty()) && !dropped_key
        {
            inner.gated = true;
            let mut kept = Vec::new();
            for (it, is_item) in items {
                let Some(header) = video_header(&it.data) else {
                    continue;
                };
                if (header.anchor || inner.on_word.contains(&header.frame_id))
                    && header.reference != header.frame_id
                    && inner.sent_set.contains(&header.reference)
                {
                    if is_item {
                        inner.remember_sent(header.frame_id);
                        self.hold(&inner, &it.data, false);
                    }
                    // A run from before it is over; one after it (the anchor still queued from
                    // an earlier flush) stands.
                    if let Some(first) = inner.lost_first {
                        let diff = header.frame_id.wrapping_sub(first);
                        if diff > 0 && diff < 32768 {
                            inner.end_lost();
                            inner.cascade = false;
                            self.count(RunEvent::PredictedPast);
                        }
                    }
                    kept.push(it);
                    continue;
                }
                inner.forget_sent(header.frame_id);
                self.lose(&mut inner, header.frame_id, at);
                if paced {
                    inner.lost_paced = true;
                }
            }
            // The chunk held back counts whether or not one was handed in, as the backlog does.
            let missed = (1 + backlog_len).saturating_sub(kept.len()) as u64;
            self.judge(&mut inner, missed);
            inner.backlog_bytes = kept.iter().map(|i| i.data.len()).sum();
            inner.backlog.extend(kept);
            if !inner.backlog.is_empty() {
                self.wake.notify_one();
            }
            return;
        }
        if counted {
            self.judge(&mut inner, 1 + backlog_len as u64);
        }
        inner.gated = false;
        if !items.is_empty() || !inner.live_rows.is_empty() {
            inner.backlog_bytes = 0;
            inner.live_rows.clear();
            drop(inner);
            self.leave_common();
        }
    }

    /// The gate lifted: whether this client, whose acks caught up (`resync`), resumes on its
    /// own, on the frame predicting past the run its gate opened, or on the next where none
    /// was dropped. Otherwise every row waits for the IDR the lift asks for.
    pub fn ungate(&self, resync: bool) -> bool {
        let mut inner = self.inner.lock();
        let gated = std::mem::replace(&mut inner.gated, false);
        if resync && inner.tracked && !inner.live_rows.is_empty() {
            if inner.lost_first.is_some() {
                inner.lost_since = now();
                inner.lost_gated = true;
            }
            return true;
        }
        if gated {
            inner.live_rows.clear();
            drop(inner);
            self.leave_common();
        }
        false
    }

    /// A key frame for every row is already asked for (the gate's lift): the deltas dropped
    /// until it arrives ask for no other within the sync floor.
    pub fn hold_sync(&self) {
        self.inner.lock().next_sync_req = now() + VIDEO_RELAY_SYNC_FLOOR_SECONDS;
    }

    /// Whether a key frame for this client is asked for within the sync floor, by the relay's
    /// own dropped deltas or `hold_sync`.
    pub fn sync_pending(&self) -> bool {
        now() < self.inner.lock().next_sync_req
    }

    fn want_sync(inner: &mut Inner) -> bool {
        let at = now();
        if at >= inner.next_sync_req {
            inner.next_sync_req = at + VIDEO_RELAY_SYNC_FLOOR_SECONDS;
            return true;
        }
        false
    }

    /// This client's frames still on their way out of this host: those queued here, and those
    /// handed to its socket whose last byte it has not sent.
    fn frames_ahead(&self, inner: &mut Inner) -> usize {
        if !inner.marks.is_empty() {
            match self.client.write_backlog() {
                None => inner.marks.clear(),
                Some(unsent) => {
                    while let Some(mark) = inner.marks.front() {
                        if inner.written.saturating_sub(*mark) as i64 >= unsent {
                            inner.marks.pop_front();
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        inner.backlog.len() + inner.marks.len()
    }

    /// How long the oldest ping written behind this client's frames has gone unanswered past
    /// the path's round trip: the queue ahead of it on the path.
    fn lag(&self, inner: &mut Inner) -> f64 {
        let at = now();
        let mut uplink = self.client.uplink.lock();
        if uplink.seq != inner.pongs
            && let Some(rtt_us) = uplink.rtt_us
        {
            inner.pongs = uplink.seq;
            let rtt = rtt_us as f64 / 1e6;
            let floor = uplink.observe_floor(rtt_us, at) as f64 / 1e6;
            inner.rtt_floor = Some(floor);
            self.settle_floor(inner, rtt, floor, at);
        }
        if let (Some(settled), Some(floor)) = (inner.settled_floor, inner.rtt_floor) {
            inner.rtt_floor = Some(floor.max(settled));
        }
        let Some(floor) = inner.rtt_floor else {
            return 0.0;
        };
        match uplink.oldest_unanswered() {
            None => 0.0,
            Some(oldest) => (at - oldest - floor).max(0.0),
        }
    }

    /// Fold a pong's round trip `rtt` into the settle span over the clock's `floor`, moving the
    /// settled floor onto a least round trip that stood past it through the span, or down to a
    /// lower round trip.
    fn settle_floor(&self, inner: &mut Inner, rtt: f64, floor: f64, at: f64) {
        let recent = &mut inner.recent_rtts;
        recent.push_back((at, rtt));
        while recent
            .front()
            .is_some_and(|(t, _)| at - t > VIDEO_RELAY_SETTLE_SECONDS)
        {
            recent.pop_front();
        }
        if inner.settled_floor.is_some_and(|settled| rtt < settled) {
            inner.settled_floor = Some(rtt.max(floor));
        }
        let least = recent.iter().map(|(_, r)| *r).fold(f64::INFINITY, f64::min);
        let current = floor.max(inner.settled_floor.unwrap_or(0.0));
        let span = recent.front().map_or(0.0, |(t, _)| at - t);
        if span >= VIDEO_RELAY_SETTLE_SECONDS * 0.9 && least - current >= VIDEO_RELAY_LAG_SECONDS {
            info!(target: "ws", "Video relay[{}] for {}: round trip floor {:.0} -> {:.0} ms (a queue on its path not its own)",
                self.display_id, self.client.remote, current * 1000.0, least * 1000.0);
            inner.settled_floor = Some(least);
        }
    }

    fn room(&self, inner: &mut Inner) -> bool {
        self.frames_ahead(inner) < VIDEO_RELAY_ROOM_FRAMES
            && self.lag(inner) < VIDEO_RELAY_LAG_SECONDS
    }

    fn anchor_room(&self, inner: &mut Inner) -> bool {
        !self.far(inner) && self.lag(inner) < VIDEO_RELAY_ANCHOR_SECONDS
    }

    fn far(&self, inner: &mut Inner) -> bool {
        self.frames_ahead(inner) >= VIDEO_RELAY_FAR_FRAMES
            || self.lag(inner) >= VIDEO_RELAY_FAR_SECONDS
    }

    /// Whether a delta frame of `size` bytes naming the frame it predicts from goes to this client; `None`
    /// where only a key frame brings the client back. `pacing` is the word of the client's
    /// writer (`Client::bulk_pacing`), read before this relay's lock was taken; `word` says the
    /// frame was captured on this relay's (`frame_room`).
    fn forward(
        &self,
        inner: &mut Inner,
        header: &VideoHeader,
        size: usize,
        pacing: BulkPacing,
        word: bool,
    ) -> Option<bool> {
        let &VideoHeader {
            frame_id,
            reference,
            anchor,
            ..
        } = header;
        let at = now();
        let kept = inner.numbered && inner.since_key.is_multiple_of(FRAME_NUM_WRAP);
        // The owner's path is steered, and while it is on time every frame goes. While its
        // writer paces it, a frame goes only as the path has room for it, none still on
        // its way out of this host: what arrives meanwhile is left out as a run, as for
        // any page without room, and the frame that goes once there is room is the newest
        // there is. Queued here instead, each would go out as old as the queue, behind a
        // path that takes them one at a time.
        let owner = self.host.owns_display(self.client.id, &self.display_id);
        let paced = owner && pacing.paced;
        let granted = inner
            .granted
            .take()
            .is_some_and(|granted| at - granted <= VIDEO_RELAY_PACED_SECONDS);
        let granted = granted || word;
        let room = paced.then(|| granted || (pacing.room && self.frames_ahead(inner) == 0));
        // The frame a `frame_num` wrap falls on goes whatever the room, as to any page.
        let full = room == Some(false) && !kept;
        // So does the frame predicting past a run told with no room, one at a time: the
        // next waits until the page counted the last, or a frame written after it.
        if let (Some(forced), Some(counted)) = (inner.forced, pacing.counted)
            && counted.wrapping_sub(forced) < 0x8000
        {
            inner.forced = None;
        }
        let forcible = paced && inner.forced.is_none() && !inner.cascade_holds(at);
        if !inner.sent_set.contains(&reference) {
            if paced {
                inner.left_out(size, at, &pacing);
            }
            self.lose(inner, frame_id, at);
            return self.repair(inner, room, forcible, paced.then_some(&pacing));
        }
        if inner.lost_first.is_some() {
            let forced = full
                && inner.lost_early
                && forcible
                && goes_past_room(&pacing, self.host.frame_interval(&self.display_id));
            if (!anchor || kept || self.anchor_room(inner)) && (!full || forced) {
                if forced {
                    inner.forced = Some(frame_id);
                    if inner.cascade {
                        inner.cascade_forced = Some(at);
                    }
                }
                inner.end_lost();
                inner.cascade = false;
                self.count(RunEvent::PredictedPast);
                return Some(true);
            }
            if paced {
                inner.left_out(size, at, &pacing);
            }
            inner.lost_first = Some(frame_id);
            inner.lost_told = false;
            inner.lost_early = false;
            inner.lose(frame_id, at);
            return self.repair(inner, room, forcible, paced.then_some(&pacing));
        }
        if full {
            inner.left_out(size, at, &pacing);
            self.lose(inner, frame_id, at);
            return self.repair(inner, room, forcible, paced.then_some(&pacing));
        }
        if owner {
            return Some(true);
        }
        inner.gauged = true;
        if anchor && self.anchor_room(inner) {
            return Some(true);
        }
        if !kept && !self.room(inner) {
            self.lose(inner, frame_id, at);
            return self.repair(inner, None, false, None);
        }
        Some(true)
    }

    /// [`Inner::lose`], counting the run it opens.
    fn lose(&self, inner: &mut Inner, frame_id: u16, at: f64) {
        if inner.lose(frame_id, at) {
            self.count(RunEvent::Opened);
        }
    }

    /// [`Inner::end_lost`] for `event`, counted where a run was open.
    fn end_run(&self, inner: &mut Inner, event: RunEvent) {
        if inner.end_lost() {
            self.count(event);
        }
    }

    /// The page starts its decoders over, or asked for a key frame: until one is sent it has
    /// nothing to go on from (`page_holds`).
    pub fn note_wants_key(&self) {
        self.inner.lock().wants_key = true;
    }

    /// The page let `frame_id` go undecoded, whether or not the encoder is told; whether it lacked
    /// nothing until then.
    pub fn note_page_lost(&self, frame_id: u16) -> bool {
        let mut inner = self.inner.lock();
        let first = inner.page_lost.is_none();
        if inner
            .page_lost
            .is_none_or(|lost| frame_id.wrapping_sub(lost) >= 0x8000)
        {
            inner.page_lost = Some(frame_id);
        }
        first
    }

    /// Whether the page lost a frame nothing it was sent since goes past.
    pub fn page_lacks(&self) -> bool {
        self.inner.lock().page_lost.is_some()
    }

    /// What the page holds of its stream, as it asks for it again. A run named here
    /// (`PageHolds::AllBut`) counts as told: a page that asks again with nothing having come of it
    /// needs a key frame.
    pub fn page_holds(&self) -> PageHolds {
        let mut inner = self.inner.lock();
        if inner.stopped
            || inner.gated
            || inner.wants_key
            || inner.page_lost.is_some()
            || inner.live_rows.is_empty()
        {
            return PageHolds::Nothing;
        }
        let Some(first) = inner.lost_first else {
            return PageHolds::All;
        };
        if inner.lost_told {
            return if now() - inner.lost_since > VIDEO_RELAY_LOST_RECOVERY_SECONDS {
                PageHolds::Nothing
            } else {
                PageHolds::All
            };
        }
        inner.lost_told = true;
        inner.lost_since = now();
        self.count(RunEvent::Reported);
        PageHolds::AllBut(first)
    }

    /// Whether this client's path takes a frame of `len` bytes of a still screen's cleanup now,
    /// asked before the encoder codes it (`CaptureSettings::cleanup_room`). A `gated` owner is
    /// sent nothing, so it has none. The frame coded on this word goes whatever it came to
    /// (`Inner::granted`).
    pub fn cleanup_room(&self, len: usize, gated: bool) -> CleanupWord {
        // Read before this relay's lock is taken, as in `run`.
        let pacing = self.client.bulk_pacing(VIDEO_RELAY_PACED_SECONDS, len);
        let owner = self.host.owns_display(self.client.id, &self.display_id);
        let mut inner = self.inner.lock();
        let room = if gated {
            false
        } else if owner {
            let ahead = self.frames_ahead(&mut inner);
            if pacing.paced {
                pacing.room && ahead == 0
            } else {
                ahead < VIDEO_RELAY_ROOM_FRAMES
            }
        } else {
            !inner.tracked || self.room(&mut inner)
        };
        if room {
            inner.granted = Some(now());
            CleanupWord::Room
        } else if inner.lost_run >= VIDEO_RELAY_REACH_FRAMES
            && now() - inner.lost_since <= VIDEO_RELAY_LOST_RECOVERY_SECONDS
        {
            CleanupWord::Reached
        } else {
            CleanupWord::Full
        }
    }

    /// Whether a frame like `last`, captured now, finds room on this page's path once it is coded
    /// (`CaptureSettings::frame_room`), those after `last` that are not coded yet going ahead of
    /// it. The frame captured on this word goes (`Inner::told_room`), and is counted in
    /// what must clear for the next. A `gated` owner is sent nothing, so it has none. A page whose
    /// messages go apart is not waited for, and no word is given: its frames find room or are left
    /// out once coded.
    pub fn frame_room(&self, last: CodedFrame, gated: bool) -> bool {
        if self.client.sends_apart() {
            return true;
        }
        if gated {
            return false;
        }
        let owner = self.host.owns_display(self.client.id, &self.display_id);
        let mut inner = self.inner.lock();
        if !inner.tracked || inner.live_rows.is_empty() {
            return true;
        }
        if !owner {
            return self.room(&mut inner);
        }
        // Not handed over yet: what it leaves of the path is not known.
        if inner
            .offered
            .is_some_and(|id| id.wrapping_sub(last.frame_id) >= 0x8000)
        {
            return false;
        }
        let queued = inner.backlog_bytes + last.ahead * last.bytes;
        let took = (last.ahead + 1) as f64 * last.took;
        let room = self.client.clears_after(last.bytes, queued, took);
        // The words of those still to come stand; with none to come, none is owed one.
        let after = last.frame_id.wrapping_add(last.ahead as u16);
        if last.ahead > 0 {
            inner.told_room.retain(|id| *id != after);
        } else {
            inner.told_room.clear();
        }
        if room {
            inner.told_room.push_back(after);
        }
        room
    }

    fn count(&self, event: RunEvent) {
        self.host.relay_run(&self.display_id, event);
    }

    /// A frame of the open run was held back: tell the encoder of the run's first frame once
    /// the client has room for the frame predicting past it, or sooner where waiting would
    /// cost a key frame. `Some(false)` while the run waits; `None` once it has waited out its
    /// recovery window. `owner` is whether the display's owner has room on its paced path
    /// (`forward`), `None` for any other page and for the owner on time: a paced path is
    /// asked for nothing while it has no room, neither the frame predicting past a run nor
    /// a key frame, either of which would wait as the frames left out would have, and its
    /// run's window opens as the encoder is told, as a run the gate opened has its window
    /// from the lift (`ungate`): it waited for room, not for the encoder. A run of
    /// `VIDEO_RELAY_REACH_FRAMES` is told all the same where the frame predicting past it may
    /// go whatever the room (`forcible`), while the encoder still holds the frame to predict
    /// from and predicts past it (`RelayHost::predicts_past`): a run that waited for a key
    /// frame to cross outlasts the encoder's references, and is answered with another key
    /// frame. A run past its reach, or one an encoder would answer with a key frame, waits
    /// for room as any other: a key frame asked for then would wait as the run's frames did.
    /// A run left out on the paced path is told as that path's whenever it is told
    /// (`Inner::lost_paced`), so an encoder keeping one reference takes its own depth though
    /// the path lapsed while the run waited.
    fn repair(
        &self,
        inner: &mut Inner,
        owner: Option<bool>,
        forcible: bool,
        pacing: Option<&BulkPacing>,
    ) -> Option<bool> {
        if owner.is_some() {
            inner.lost_paced = true;
        }
        if owner == Some(false) {
            if forcible
                && !inner.lost_told
                && inner.lost_run == VIDEO_RELAY_REACH_FRAMES
                && self.host.predicts_past(&self.display_id)
                && let Some(first) = inner.lost_first
            {
                inner.lost_told =
                    self.host
                        .relay_lost(self.client.id, &self.display_id, first, true, true);
                if inner.lost_told {
                    self.count(RunEvent::Reported);
                    inner.lost_since = now();
                    inner.lost_early = true;
                }
            }
            return Some(false);
        }
        let limit = if inner.anchored && !inner.lost_gated {
            VIDEO_RELAY_ANCHORED_RECOVERY_SECONDS
        } else {
            VIDEO_RELAY_LOST_RECOVERY_SECONDS
        };
        let waited = owner == Some(true) && !inner.lost_told;
        if now() - inner.lost_since > limit && !waited {
            return None;
        }
        // In a cascade, a run whose frame before it the encoder no longer holds is answered with
        // a key frame whenever it is told (`RelayHost::holds_before`); told behind a key frame
        // in flight, that key frame would be written behind it, where the flight's settle
        // counts only frames written alone, the one reading that ends a cascade
        // (`Flight::note_stamp`). It is told once nothing is, or once its recovery window has
        // passed since its first frame or the lift, as long as the page's own decode gate
        // waits: a page that stops counting would keep the flight full for good. One the
        // encoder still predicts past is told as ever.
        if waited
            && inner.cascade
            && !self.host.holds_before(&self.display_id, inner.lost_run)
            && let Some(pacing) = pacing
            && !pacing.empty
            && (pacing.key_out || inner.alone_wait)
        {
            let waiting = now() - inner.lost_since;
            if waiting <= VIDEO_RELAY_LOST_RECOVERY_SECONDS {
                inner.alone_wait = true;
                return Some(false);
            }
            if inner.alone_wait {
                info!(target: "ws", "Video relay[{}] for {}: a run waited {:.2} s for its path to empty; told behind what is in flight",
                    self.display_id, self.client.remote, waiting);
            }
        }
        if !inner.lost_told {
            let wrap_lead = (FRAME_NUM_WRAP - inner.since_key % FRAME_NUM_WRAP) % FRAME_NUM_WRAP;
            let due = inner.lost_run >= VIDEO_RELAY_REACH_FRAMES
                || (inner.numbered && wrap_lead <= VIDEO_RELAY_WRAP_LEAD);
            if (owner == Some(true) || self.room(inner) || (due && !self.far(inner)))
                && let Some(first) = inner.lost_first
            {
                inner.lost_told = self.host.relay_lost(
                    self.client.id,
                    &self.display_id,
                    first,
                    inner.lost_run <= VIDEO_RELAY_REACH_FRAMES,
                    inner.lost_paced,
                );
                if inner.lost_told {
                    self.count(RunEvent::Reported);
                    if waited {
                        inner.lost_since = now();
                    }
                }
            }
        }
        Some(false)
    }

    /// Accept, drop, or gate one encoded chunk; whether the caller should request a key frame
    /// (data was dropped that only a sync point recovers, within the sync floor). Never awaits.
    pub fn offer(&self, item: RelayItem) -> bool {
        // Read before this relay's lock is taken, as in `run`.
        let pacing = self
            .client
            .bulk_pacing(VIDEO_RELAY_PACED_SECONDS, item.data.len());
        self.offer_paced(item, pacing)
    }

    /// [`Self::offer`] with the word of the client's writer (`Client::bulk_pacing`): whether
    /// it paces the path, whether the path has room for this frame now, and the last frame
    /// the page counted.
    fn offer_paced(&self, item: RelayItem, pacing: BulkPacing) -> bool {
        let mut inner = self.inner.lock();
        let size = item.data.len();
        let header = video_header(&item.data);
        let is_idr = header.is_some_and(|h| h.key);
        let mut dropped = false;
        let mut flushed = 0u64;
        if !is_idr && !inner.backlog.is_empty() && inner.backlog_bytes + size > self.budget {
            flushed = inner.backlog.len() as u64;
            inner.backlog.clear();
            inner.backlog_bytes = 0;
            inner.live_rows.clear();
            self.end_run(&mut inner, RunEvent::Reset);
            self.leave_common();
            dropped = true;
        }
        let mut deliver = true;
        if let Some(h) = header {
            let word = inner.offer(h.frame_id);
            if !h.key {
                inner.tracked = h.reference != h.frame_id;
            }
            if h.key {
                inner.wants_key = false;
                inner.page_lost = None;
                inner.since_key = 0;
                inner.numbered = h.codec == WIRE_H264;
                inner.anchored = false;
                inner.live_rows.insert(h.row);
                if inner.lost_first.is_some() {
                    inner.cascade = true;
                }
                self.end_run(&mut inner, RunEvent::Reset);
                inner.clear_sent();
                self.join_common();
            } else if !inner.live_rows.contains(&h.row) {
                deliver = false;
                dropped = true;
            } else if h.reference != h.frame_id {
                inner.since_key += 1;
                inner.anchored = inner.anchored || h.anchor;
                let forward = self.forward(&mut inner, &h, item.data.len(), pacing, word);
                deliver = forward == Some(true);
                if deliver
                    && let Some(lost) = inner.page_lost
                    && h.reference.wrapping_sub(lost) >= 0x8000
                {
                    inner.page_lost = None;
                }
                if forward.is_none() {
                    inner.live_rows.clear();
                    self.end_run(&mut inner, RunEvent::TimedOut);
                    self.leave_common();
                    dropped = true;
                }
            }
        }
        if deliver {
            if let Some(h) = header {
                inner.remember_sent(h.frame_id);
            }
            inner.backlog_bytes += size;
            if header.is_some() {
                self.hold(&inner, &item.data, false);
            }
            inner.backlog.push_back(item);
            self.wake.notify_one();
        }
        self.judge(&mut inner, flushed + u64::from(!deliver));
        dropped && Self::want_sync(&mut inner)
    }

    /// The fan-out itself fell behind the capture and lost frames for every relay: every row
    /// waits for the key frame the fan-out asks for.
    pub fn drop_for_lag(&self) {
        {
            let mut inner = self.inner.lock();
            inner.live_rows.clear();
            self.end_run(&mut inner, RunEvent::Reset);
        }
        self.leave_common();
    }

    /// Pad this client's stream at `bps` until `until` (`PathProbe`), in chunks written while
    /// no frame waits, or stop padding where `bps` is 0.
    pub fn set_padding(&self, bps: f64, until: f64) {
        let start = {
            let mut inner = self.inner.lock();
            let at = now();
            let start = bps > 0.0 && (inner.pad_bps <= 0.0 || at >= inner.pad_until);
            inner.pad_bps = bps.max(0.0);
            inner.pad_until = until;
            if start {
                inner.pad_next = at;
            }
            start
        };
        if start {
            self.wake.notify_one();
        }
    }

    /// Write a train of padding of `bytes` once no frame waits, whose crossing the display's
    /// trains read (`ws::trains`).
    pub fn send_train(&self, bytes: usize) {
        self.inner.lock().train = Some(bytes.clamp(PAD_CHUNK_MIN, PAD_CHUNK_MAX));
        self.wake.notify_one();
    }

    /// Write a train between two pings, whose pongs come back as far apart as the slowest hop
    /// takes to deliver the train, and ask for the run's next. False where the socket died.
    async fn write_train(self: &Arc<Self>, size: usize, waiting: &Waiting) -> bool {
        let Some(link) = self.host.train_link(self.client.id, &self.display_id, size) else {
            return true;
        };
        let ahead: Arc<Mutex<Option<(f64, f64)>>> = Arc::default();
        let first = ahead.clone();
        self.client.ping_apart_answered(Box::new(move |rtt_s| {
            *first.lock() = Some((now(), rtt_s));
        }));
        let what = format!("Padding for '{}'", self.display_id);
        if self
            .client
            .send_bulk(Frame::Binary(PADDING.slice(..size)), &what, false, waiting)
            .await
            .is_err()
        {
            return false;
        }
        let relay = Arc::downgrade(self);
        self.client.ping_apart_answered(Box::new(move |_| {
            if let (Some((at, rtt_s)), Some(relay)) = (ahead.lock().take(), relay.upgrade())
                && relay.host.owns_display(relay.client.id, &relay.display_id)
            {
                let span_s = (now() - at).max(TRAIN_TICK_S);
                let opening_s = relay.client.opening_rtt_ms().map(|ms| ms / 1000.0);
                let next = link
                    .lock()
                    .link_trains
                    .answered(size, span_s, rtt_s, opening_s);
                if let Some(bytes) = next {
                    relay.send_train(bytes);
                }
            }
        }));
        true
    }

    /// Write one padding chunk of `size` bytes to the display's owner, counted in what the
    /// display sent, with a ping behind it each `PAD_PING_S` whose pong acks the bytes sent
    /// through it for the steer. Pinged only with no frame awaiting its ack: the browser answers
    /// a ping at once and the page acks a frame on its own tick, so a ping behind an unacked
    /// frame would ack bytes past it first and the acked history would run out of order.
    /// False where the socket died.
    async fn write_padding(&self, size: usize, waiting: &Waiting) -> bool {
        let Some((link, sent_bytes)) =
            self.host
                .note_padding(self.client.id, &self.display_id, size)
        else {
            return true;
        };
        let what = format!("Padding for '{}'", self.display_id);
        if self
            .client
            .send_bulk(Frame::Binary(PADDING.slice(..size)), &what, false, waiting)
            .await
            .is_err()
        {
            return false;
        }
        let at = now();
        // Read before the relay's own lock is taken: a check takes the link's first.
        let acked = !link.lock().awaits_ack();
        let due = {
            let mut inner = self.inner.lock();
            let due = acked && at - inner.pad_pinged >= PAD_PING_S;
            if due {
                inner.pad_pinged = at;
            }
            due
        };
        if due {
            let (host, client, display_id) =
                (self.host.clone(), self.client.id, self.display_id.clone());
            self.client.ping_behind_answered(Box::new(move |rtt_s| {
                let rtt_ms = rtt_s * 1000.0;
                if host.owns_display(client, &display_id)
                    && (0.0..=RTT_SAMPLE_SANE_MAX_MS).contains(&rtt_ms)
                {
                    link.lock().note_round_trip(rtt_ms, sent_bytes, now());
                }
            }));
        }
        true
    }

    /// Drain the backlog onto the socket until stopped or the socket dies, padding the stream
    /// (`set_padding`) while it holds no frame.
    async fn run(self: Arc<Self>) {
        // What the writer asks while it holds a frame of this relay's back from a late path.
        let waiting: Waiting = {
            let relay = Arc::downgrade(&self);
            Arc::new(move || relay.upgrade().is_some_and(|r| r.waits()))
        };
        let mut masks = SentMask::default();
        loop {
            // Read before this relay's lock is taken: neither lock is taken under the other,
            // here or where the writer asks `waiting`.
            let paced = self.client.paced();
            let held = paced || self.client.opening_holds_padding();
            let (item, train, pad, wait) = {
                let mut inner = self.inner.lock();
                if inner.stopped {
                    break;
                }
                match inner.backlog.pop_front() {
                    Some(item) => {
                        inner.backlog_bytes -= item.data.len();
                        inner.written += item.data.len() as u64;
                        let written = inner.written;
                        inner.marks.push_back(written);
                        while inner.marks.len() > LOST_FRAME_MEMORY {
                            inner.marks.pop_front();
                        }
                        (Some(item), None, None, None)
                    }
                    None => {
                        let at = now();
                        // No padding goes into a path the writer paces: it would stand there
                        // ahead of the next frame, and such a path is sounded already. Into one
                        // still opened it goes as the page counts what is in flight.
                        if paced {
                            inner.train = None;
                        }
                        let train = if held { None } else { inner.train.take() };
                        let pad = if held { None } else { inner.padding_due(at) };
                        let padding =
                            inner.train.is_some() || inner.pad_bps > 0.0 && at < inner.pad_until;
                        let wait = padding.then(|| {
                            if held {
                                PAD_STEP_S
                            } else {
                                (inner.pad_next - at).max(0.0)
                            }
                        });
                        (None, train, pad, wait)
                    }
                }
            };
            if let Some(size) = train
                && !self.write_train(size, &waiting).await
            {
                self.host.socket_died(self.client.id);
                break;
            }
            if let Some(size) = pad {
                if !self.write_padding(size, &waiting).await {
                    self.host.socket_died(self.client.id);
                    break;
                }
                continue;
            }
            let Some(item) = item else {
                if train.is_some() {
                    continue;
                }
                match wait {
                    Some(wait) => {
                        let _ = tokio::time::timeout(
                            Duration::from_secs_f64(wait),
                            self.wake.notified(),
                        )
                        .await;
                    }
                    None => self.wake.notified().await,
                }
                continue;
            };
            // Stamped before the await and only for the display's owner: that is what the
            // ACK round trip measures, and the hand to the socket is where the stats read a
            // frame as sent.
            let ping_behind = self.host.note_send(self.client.id, &self.display_id, &item);
            let what = format!("Video relay for '{}'", self.display_id);
            let data = item.data;
            if self.client.take_chop_lost() {
                masks = SentMask::default();
            }
            let chop = item.chop.filter(|_| self.client.wants_chop());
            let wire = masks.attach(&data, chop, item.frame_id);
            match self
                .client
                .send_bulk(Frame::Binary(wire), &what, ping_behind, &waiting)
                .await
            {
                Ok(()) => {
                    self.client.ping_opening_frame();
                    let gauged = {
                        let inner = self.inner.lock();
                        if !inner.stopped && video_header(&data).is_some() {
                            self.hold(&inner, &data, true);
                        }
                        inner.gauged
                    };
                    if gauged {
                        let at = now();
                        let mut inner = self.inner.lock();
                        if at - inner.pinged >= VIDEO_RELAY_PING_SECONDS {
                            inner.pinged = at;
                            drop(inner);
                            self.client.ping_behind();
                        }
                    }
                }
                Err(_) => {
                    self.host.socket_died(self.client.id);
                    break;
                }
            }
        }
        self.host.relay_finished(&self.display_id, &self);
    }

    // Test hooks over the relay's state.

    /// The frame ids queued, oldest first.
    pub fn backlog_ids(&self) -> Vec<u16> {
        self.inner
            .lock()
            .backlog
            .iter()
            .map(|i| i.frame_id)
            .collect()
    }

    /// The frames waiting to be handed to the socket, a frame's chunks counted once.
    pub fn waiting_frames(&self) -> usize {
        let inner = self.inner.lock();
        let mut frames = 0;
        let mut last = None;
        for item in &inner.backlog {
            if last != Some(item.frame_id) {
                frames += 1;
                last = Some(item.frame_id);
            }
        }
        frames
    }

    pub fn backlog_len(&self) -> usize {
        self.inner.lock().backlog.len()
    }

    /// What the writer is told while it holds a frame of this relay's back from a late path
    /// (`Waiting`): frames wait here, or one of the owner's was left out for want of room
    /// within `VIDEO_RELAY_LEFT_OUT_SECONDS`, which is the same stream waiting.
    fn waits(&self) -> bool {
        let mut inner = self.inner.lock();
        !inner.backlog.is_empty() || inner.left_out_since(now(), VIDEO_RELAY_LEFT_OUT_SECONDS) > 0
    }

    /// The owner's frames left out for want of room on its paced path within `span` seconds:
    /// stream that stands behind the path as what waits here does, to the display's steer.
    /// Zero once the path has had room for `VIDEO_RELAY_LEFT_OUT_SECONDS`: what a lost segment
    /// held up is through by then, and the frames left out meanwhile stand behind nothing. Where
    /// frames go `apart` a loss holds up its own alone, and they were left out of a full path.
    pub fn left_out_frames(&self, span: f64, apart: bool) -> usize {
        let (mut inner, at) = (self.inner.lock(), now());
        if !apart && inner.left_out_since(at, VIDEO_RELAY_LEFT_OUT_SECONDS) == 0 {
            return 0;
        }
        inner.left_out_since(at, span)
    }

    /// The bytes of the owner's frames left out for want of room on its paced path within `span`
    /// seconds, up to one: what the encoder made and the path never saw.
    pub fn left_out_bytes(&self, span: f64) -> usize {
        let (inner, at) = (self.inner.lock(), now());
        let recent = inner.left_out.iter().filter(|(then, ..)| at - then <= span);
        recent.map(|(_, size, _)| size).sum()
    }

    pub fn lost_first(&self) -> Option<u16> {
        self.inner.lock().lost_first
    }

    pub fn has_live_rows(&self) -> bool {
        !self.inner.lock().live_rows.is_empty()
    }

    pub fn was_sent(&self, frame_id: u16) -> bool {
        self.inner.lock().sent_set.contains(&frame_id)
    }

    /// The queue ahead of the oldest unanswered ping, as `forward` reads it.
    pub fn current_lag(&self) -> f64 {
        let mut inner = self.inner.lock();
        self.lag(&mut inner)
    }

    /// Test hook: the round trip floor the lag is read from, and the settled one in it.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn floors(&self) -> (Option<f64>, Option<f64>) {
        let inner = self.inner.lock();
        (inner.rtt_floor, inner.settled_floor)
    }

    /// Test hook: the drain task hands the oldest `count` queued frames to the socket, which
    /// sends none yet; `unsent` grows by their bytes.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn hand(&self, count: usize, unsent: &std::sync::atomic::AtomicI64) {
        let mut inner = self.inner.lock();
        for _ in 0..count {
            let Some(item) = inner.backlog.pop_front() else {
                break;
            };
            let n = item.data.len();
            inner.backlog_bytes -= n;
            inner.written += n as u64;
            let written = inner.written;
            inner.marks.push_back(written);
            unsent.fetch_add(n as i64, std::sync::atomic::Ordering::Relaxed);
            self.hold(&inner, &item.data, true);
        }
    }

    /// Test hook: `count` frames of a thousand bytes each handed to the socket and not sent.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn full(&self, count: usize, unsent: &std::sync::atomic::AtomicI64) {
        let mut inner = self.inner.lock();
        for _ in 0..count {
            inner.written += 1000;
            let written = inner.written;
            inner.marks.push_back(written);
        }
        unsent.fetch_add(1000 * count as i64, std::sync::atomic::Ordering::Relaxed);
    }

    /// Test hook: marks standing for frames far behind.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn mark_far(&self, count: usize) {
        let mut inner = self.inner.lock();
        for i in 0..count {
            inner.marks.push_back(i as u64);
        }
    }

    /// Test hook: empty the backlog as a drain that sent at once would.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn clear_backlog(&self) {
        let mut inner = self.inner.lock();
        inner.backlog.clear();
        inner.backlog_bytes = 0;
    }
}

/// The mask a page has, so that it is sent when it changes and with each key frame.
#[derive(Default)]
struct SentMask {
    mask: Option<Bytes>,
    /// The key frame it last went with, which comes in several rows.
    key: Option<u16>,
}

impl SentMask {
    /// `data`, a frame or a stripe of one, with the frame's mask where the page needs it.
    fn attach(&mut self, data: &Bytes, chop: Option<Bytes>, frame_id: u16) -> Bytes {
        let Some(chop) = chop else {
            return data.clone();
        };
        let key = video_header(data).is_some_and(|h| h.key);
        let key = key && self.key != Some(frame_id);
        if !key && self.mask.as_ref() == Some(&chop) {
            return data.clone();
        }
        let Some(wire) = splice_chop(data, &chop) else {
            return data.clone();
        };
        self.mask = Some(chop);
        if key {
            self.key = Some(frame_id);
        }
        wire
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::ws::client::Liveness;
    use crate::ws::client::testing::{FakeSocket, Page};
    use crate::ws::clock_tests::{advance, reset_clock};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::time::Duration;

    const ROOM: usize = VIDEO_RELAY_ROOM_FRAMES;
    const REACH: u32 = VIDEO_RELAY_REACH_FRAMES;
    const FAR: usize = VIDEO_RELAY_FAR_FRAMES;
    const WRAP: u32 = FRAME_NUM_WRAP;

    /// A `0x04` chunk with the wire header the relay reads.
    fn chunk(
        frame_id: u16,
        reference: u16,
        key: bool,
        size: usize,
        row: u16,
        codec: u8,
        anchor: bool,
    ) -> RelayItem {
        let kind = (if key { 0x01u8 } else { 0x00 }) | if anchor { FRAME_ANCHOR } else { 0 };
        let mut data = vec![OPCODE_VIDEO, (codec << 4) | kind];
        data.extend_from_slice(&frame_id.to_be_bytes());
        data.extend_from_slice(&row.to_be_bytes());
        data.extend_from_slice(&[0x07, 0x80, 0x04, 0x38]);
        data.extend_from_slice(&reference.to_be_bytes());
        data.extend(std::iter::repeat_n(0u8, size));
        RelayItem {
            data: Bytes::from(data),
            chop: None,
            frame_id,
            capture_ns: 0,
            encode_start_ns: 0,
            encode_end_ns: 0,
        }
    }

    #[test]
    fn a_mask_goes_out_as_it_changes_with_whatever_goes_out_first() {
        let mut masks = SentMask::default();
        let (one, two) = (Bytes::from_static(b"one"), Bytes::from_static(b"two"));
        let carries = |wire: &Bytes| wire[1] & crate::ws::protocol::FRAME_CHOP != 0;
        // A JPEG whose top did not change: its first stripe lies lower.
        let stripe =
            |y: u8| Bytes::from(vec![crate::ws::protocol::OPCODE_JPEG, 0, 0, 5, 0, y, 9, 9]);
        assert!(carries(&masks.attach(&stripe(64), Some(one.clone()), 5)));
        assert!(!carries(&masks.attach(&stripe(128), Some(one), 5)));
        assert!(carries(&masks.attach(&stripe(128), Some(two.clone()), 6)));
        // A frame without one leaves the page the mask it has.
        assert!(!carries(&masks.attach(&stripe(0), None, 7)));
        assert!(!carries(&masks.attach(&stripe(0), Some(two.clone()), 8)));
        // Each key frame brings it, in its first row alone.
        let rows = [0, 64].map(|row| chunk(9, 9, true, 40, row, WIRE_H264, false).data);
        assert!(carries(&masks.attach(&rows[0], Some(two.clone()), 9)));
        assert!(!carries(&masks.attach(&rows[1], Some(two.clone()), 9)));
        assert!(carries(&masks.attach(&key(10).data, Some(two.clone()), 10)));
        assert!(!carries(&masks.attach(&delta(11, 10).data, Some(two), 11)));
    }

    fn delta(frame_id: u16, reference: u16) -> RelayItem {
        chunk(frame_id, reference, false, 400, 0, WIRE_H264, false)
    }

    fn key(frame_id: u16) -> RelayItem {
        chunk(frame_id, frame_id, true, 400, 0, WIRE_H264, false)
    }

    fn anchor(frame_id: u16, reference: u16) -> RelayItem {
        chunk(frame_id, reference, false, 400, 0, WIRE_H264, true)
    }

    /// A server recording the lost reports as (frame, within reach) and the frames every
    /// relay's page holds (`acked`) and was handed (`handed`).
    struct Server {
        owner: Mutex<Option<ClientId>>,
        taken: AtomicBool,
        reports: Mutex<Vec<(u16, bool)>>,
        paced_reports: Mutex<Vec<u16>>,
        acked: Arc<Mutex<Vec<u16>>>,
        handed: Arc<Mutex<Vec<u16>>>,
        /// Whether the encoder keeps one reference (`RelayHost::holds_before`), else
        /// `REFERENCES`.
        shallow: AtomicBool,
        common: Mutex<HashMap<(String, bool), CommonFrames<ClientId>>>,
        verdicts: Mutex<Vec<(ClientId, bool)>>,
        died: Mutex<Vec<ClientId>>,
        runs: Mutex<Vec<RunEvent>>,
    }

    impl Server {
        fn new(taken: bool) -> Arc<Server> {
            Arc::new(Server {
                owner: Mutex::new(None),
                taken: AtomicBool::new(taken),
                reports: Mutex::new(Vec::new()),
                paced_reports: Mutex::new(Vec::new()),
                acked: Arc::new(Mutex::new(Vec::new())),
                handed: Arc::new(Mutex::new(Vec::new())),
                shallow: AtomicBool::new(false),
                common: Mutex::new(HashMap::new()),
                verdicts: Mutex::new(Vec::new()),
                died: Mutex::new(Vec::new()),
                runs: Mutex::new(Vec::new()),
            })
        }

        fn reports(&self) -> Vec<(u16, bool)> {
            self.reports.lock().clone()
        }

        fn runs(&self) -> Vec<RunEvent> {
            self.runs.lock().clone()
        }
    }

    impl RelayHost for Server {
        fn owns_display(&self, client: ClientId, _display_id: &str) -> bool {
            *self.owner.lock() == Some(client)
        }

        fn holds_before(&self, _display_id: &str, run: u32) -> bool {
            !self.shallow.load(Ordering::Relaxed) && run < REFERENCES
        }

        fn frame_interval(&self, _display_id: &str) -> f64 {
            1.0 / 60.0
        }

        fn relay_lost(
            &self,
            _client: ClientId,
            _display_id: &str,
            frame_id: u16,
            reach: bool,
            paced: bool,
        ) -> bool {
            if !reach && !self.taken.load(Ordering::Relaxed) {
                return false;
            }
            self.reports.lock().push((frame_id, reach));
            if paced {
                self.paced_reports.lock().push(frame_id);
            }
            true
        }

        fn with_common_frames(
            &self,
            display_id: &str,
            held: bool,
            f: &mut dyn FnMut(&mut CommonFrames<ClientId>),
        ) {
            let told = if held {
                self.acked.clone()
            } else {
                self.handed.clone()
            };
            let mut common = self.common.lock();
            let entry = common
                .entry((display_id.to_string(), held))
                .or_insert_with(|| CommonFrames::new(move |frame| told.lock().push(frame)));
            f(entry);
        }

        fn note_send(&self, _client: ClientId, _display_id: &str, _item: &RelayItem) -> bool {
            false
        }

        fn connection_verdict(&self, client: ClientId, poor: bool) {
            self.verdicts.lock().push((client, poor));
        }

        fn socket_died(&self, client: ClientId) {
            self.died.lock().push(client);
        }

        fn relay_finished(&self, _display_id: &str, _relay: &Arc<VideoRelay>) {}

        fn relay_run(&self, _display_id: &str, event: RunEvent) {
            self.runs.lock().push(event);
        }

        fn note_padding(
            &self,
            _client: ClientId,
            _display_id: &str,
            _size: usize,
        ) -> Option<(Arc<Mutex<DisplayLink>>, u64)> {
            None
        }

        fn train_link(
            &self,
            _client: ClientId,
            _display_id: &str,
            _size: usize,
        ) -> Option<Arc<Mutex<DisplayLink>>> {
            None
        }
    }

    struct Rig {
        server: Arc<Server>,
        page: Page,
        relay: Arc<VideoRelay>,
    }

    impl Rig {
        fn unsent(&self) -> &AtomicI64 {
            &self.page.unsent
        }

        fn hand(&self, n: usize) {
            self.relay.hand(n, self.unsent());
        }

        fn drained(&self) {
            self.unsent().store(0, Ordering::Relaxed);
        }

        fn full(&self) {
            self.relay.full(3, self.unsent());
        }

        fn ids(&self) -> Vec<u16> {
            self.relay.backlog_ids()
        }
    }

    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);

    fn rig(owner: bool, taken: bool, budget: usize, server: Option<Arc<Server>>) -> Rig {
        let server = server.unwrap_or_else(|| Server::new(taken));
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let page = Page::new(id, "controller");
        if owner {
            *server.owner.lock() = Some(id);
        }
        let relay = VideoRelay::new(server.clone(), "primary", page.client.clone(), budget);
        Rig {
            server,
            page,
            relay,
        }
    }

    #[tokio::test]
    async fn a_page_on_a_narrow_link_is_thinned_and_resynced_without_a_key_frame() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        let mut asks = vec![r.relay.offer(key(1))];
        r.hand(1);
        asks.extend([2, 3].map(|n| r.relay.offer(delta(n, n - 1))));
        assert_eq!(r.ids(), vec![2, 3], "frames go out while the page has room");
        asks.extend([4, 5].map(|n| r.relay.offer(delta(n, n - 1))));
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![2, 3], Some(4)),
            "with {ROOM} on their way the next is left out"
        );
        assert!(
            r.server.reports().is_empty(),
            "the encoder is not told while the page has no room"
        );
        r.hand(2);
        r.drained();
        asks.push(r.relay.offer(delta(6, 5)));
        assert_eq!(
            r.server.reports(),
            vec![(4, true)],
            "once the frames ahead left, the run's first frame is reported"
        );
        asks.push(r.relay.offer(delta(7, 6)));
        assert_eq!((r.ids(), r.server.reports()), (vec![], vec![(4, true)]));
        asks.push(r.relay.offer(delta(8, 3)));
        assert_eq!(
            r.ids(),
            vec![8],
            "the frame the encoder predicted from the last one sent goes out"
        );
        asks.push(r.relay.offer(delta(9, 8)));
        assert_eq!(r.ids(), vec![8, 9]);
        assert!(!asks.iter().any(|a| *a), "without a key frame asked for");
        assert_eq!(
            r.server.runs(),
            vec![
                RunEvent::Opened,
                RunEvent::Reported,
                RunEvent::PredictedPast
            ],
            "one run, opened, reported, and predicted past"
        );
    }

    #[tokio::test]
    async fn a_run_at_the_reach_is_reported_and_answered_without_room() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        for n in 2..(2 + ROOM as u16 - 1) {
            r.relay.offer(delta(n, n - 1));
        }
        let first = 2 + ROOM as u16 - 1;
        for n in first..(first + REACH as u16 - 1) {
            r.relay.offer(delta(n, n - 1));
        }
        assert!(
            r.server.reports().is_empty(),
            "a run shorter than the reach waits for room"
        );
        r.relay
            .offer(delta(first + REACH as u16 - 1, first + REACH as u16 - 2));
        assert_eq!(r.server.reports(), vec![(first, true)]);
        let queued = r.ids();
        r.relay.offer(delta(first + REACH as u16, first - 1));
        let mut expect = queued;
        expect.push(first + REACH as u16);
        assert_eq!(
            r.ids(),
            expect,
            "the frame answering it goes out though the page has no room"
        );
    }

    #[tokio::test]
    async fn a_page_far_behind_waits_for_its_repair_to_be_taken() {
        reset_clock();
        let r = rig(false, false, 100_000, None);
        for n in 1..(1 + FAR as u16) {
            r.relay.offer(key(n));
        }
        let queued = r.relay.backlog_len();
        r.hand(queued);
        let first = 1 + FAR as u16;
        for n in first..(first + REACH as u16 + 2) {
            r.relay.offer(delta(n, n - 1));
        }
        assert!(
            r.server.reports().is_empty(),
            "a page far behind is not answered at the reach"
        );
        r.drained();
        r.relay
            .offer(delta(first + REACH as u16 + 2, first + REACH as u16 + 1));
        assert!(
            r.server.reports().is_empty(),
            "a report past the reach waits while the key-frame requests are spent"
        );
        r.server.taken.store(true, Ordering::Relaxed);
        r.relay
            .offer(delta(first + REACH as u16 + 3, first + REACH as u16 + 2));
        assert_eq!(r.server.reports(), vec![(first, false)]);
    }

    #[tokio::test]
    async fn a_frame_num_wrap_is_never_left_out() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        r.relay.offer(key(1));
        for n in 2..(WRAP as u16 - 1) {
            r.hand(1);
            r.drained();
            r.relay.offer(delta(n, n - 1));
        }
        r.hand(1);
        r.full();
        let n = WRAP as u16 - 1;
        r.relay.offer(delta(n, n - 1));
        assert_eq!(
            (r.relay.lost_first(), r.server.reports()),
            (Some(n), vec![(n, true)]),
            "reported at once, room or not"
        );
        r.relay.offer(delta(n + 1, n - 1));
        r.relay.offer(delta(n + 2, n + 1));
        let ids = r.ids();
        assert_eq!(
            (&ids[ids.len() - 2..], r.relay.lost_first()),
            (&[n + 1, n + 2][..], None)
        );
        r.relay.offer(delta(n + 3, n + 2));
        assert_eq!(
            r.relay.lost_first(),
            Some(n + 3),
            "past it a page without room is left frames again"
        );

        let r = rig(false, true, 100_000, None);
        let av1 = 4u8;
        r.relay.offer(chunk(1, 1, true, 400, 0, av1, false));
        for n in 2..=(WRAP as u16) {
            r.hand(1);
            r.drained();
            r.relay.offer(chunk(n, n - 1, false, 400, 0, av1, false));
        }
        r.hand(1);
        r.full();
        r.relay.offer(chunk(
            WRAP as u16 + 1,
            WRAP as u16,
            false,
            400,
            0,
            av1,
            false,
        ));
        assert_eq!(
            (r.relay.lost_first(), r.server.reports()),
            (Some(WRAP as u16 + 1), vec![]),
            "a codec without frame_num is not reported early"
        );
    }

    #[tokio::test]
    async fn arrival_is_read_end_to_end_from_the_pings() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        let t = now();
        r.page.client.uplink.lock().seed(1, 20_000, t - 1.0);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.drained();
        let behind = r.page.client.uplink.lock().pending_since(t - 0.3);
        r.relay.offer(delta(3, 2));
        assert_eq!(
            r.relay.lost_first(),
            Some(3),
            "a ping unanswered past the round trip leaves the page no room"
        );
        {
            let mut up = r.page.client.uplink.lock();
            up.forget(behind);
            up.seed(2, 20_000, t - 0.3);
        }
        r.relay.offer(delta(4, 3));
        assert_eq!(
            r.server.reports(),
            vec![(3, true)],
            "its pong gives the room back, and the run is reported"
        );
        {
            let mut up = r.page.client.uplink.lock();
            up.pending_since(t - 5.0);
            up.answered = t - 0.1;
        }
        assert_eq!(
            r.relay.current_lag(),
            0.0,
            "a ping older than the newest answered was lost"
        );
    }

    /// A pong every `step` for `seconds` at `rtt_ms`, each read by the relay's lag.
    fn pongs(r: &Rig, rtt_ms: f64, seconds: f64) {
        let step = 0.25;
        let mut left = seconds;
        while left > 1e-9 {
            advance(step);
            left -= step;
            {
                let mut up = r.page.client.uplink.lock();
                let (seq, answered) = (up.seq + 1, up.answered);
                up.seed(seq, (rtt_ms * 1000.0) as i64, answered);
            }
            r.relay.current_lag();
        }
    }

    #[tokio::test]
    async fn a_queue_other_traffic_keeps_standing_becomes_the_floor() {
        reset_clock();
        let close = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() < 1e-6);
        let r = rig(false, true, 100_000, None);
        pongs(&r, 145.0, 4.0);
        assert!(
            close(r.relay.floors().0, 0.145),
            "the floor is the least round trip"
        );
        pongs(&r, 295.0, VIDEO_RELAY_SETTLE_SECONDS * 0.6);
        let (floor, settled) = r.relay.floors();
        assert!(
            settled.is_none() && close(floor, 0.145),
            "a standing queue held under the settle span stays a queue: {floor:?} {settled:?}"
        );
        pongs(&r, 295.0, VIDEO_RELAY_SETTLE_SECONDS);
        let (floor, settled) = r.relay.floors();
        assert!(
            settled.is_some() && close(floor, 0.295),
            "held through it, it becomes the floor"
        );
        let behind = {
            let mut up = r.page.client.uplink.lock();
            up.answered = now() - 1.0;
            up.pending_since(now() - 0.35)
        };
        assert!(
            r.relay.current_lag() < VIDEO_RELAY_LAG_SECONDS,
            "a ping unanswered as long as that path takes is no lag"
        );
        r.page.client.uplink.lock().forget(behind);
        pongs(&r, 150.0, 1.0);
        assert!(
            close(r.relay.floors().0, 0.150),
            "a lower round trip takes the floor back down"
        );

        let r = rig(false, true, 100_000, None);
        pongs(&r, 145.0, 4.0);
        for _ in 0..4 {
            pongs(&r, 400.0, 0.75);
            pongs(&r, 170.0, 0.75);
        }
        let (floor, settled) = r.relay.floors();
        assert!(
            settled.is_none() && close(floor, 0.145),
            "a queue drained within the span never settles: {floor:?} {settled:?}"
        );
    }

    #[tokio::test]
    async fn a_run_never_predicted_past_falls_back_to_a_key_frame() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        for n in 2..(2 + ROOM as u16 + 2) {
            r.relay.offer(delta(n, n - 1));
        }
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS + 0.1);
        assert!(
            r.relay
                .offer(delta(2 + ROOM as u16 + 2, 2 + ROOM as u16 + 1)),
            "after the recovery window a held frame asks for a key frame"
        );
        r.relay.offer(delta(20, 1));
        assert_ne!(r.ids().last(), Some(&20), "the client waits for it, gated");
        r.relay.offer(key(21));
        assert_eq!(r.ids().last(), Some(&21));
        let runs = r.server.runs();
        assert_eq!(
            (
                runs.iter().filter(|e| **e == RunEvent::Opened).count(),
                runs.last()
            ),
            (1, Some(&RunEvent::TimedOut)),
            "the run ends timed out, and the key frame after it ends none: {runs:?}"
        );
    }

    #[tokio::test]
    async fn the_owner_on_time_is_never_thinned() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        for n in 2..12 {
            r.relay.offer(delta(n, n - 1));
        }
        assert_eq!(r.ids(), (2..12).collect::<Vec<u16>>());
        assert!(r.server.reports().is_empty());
        assert_eq!(r.relay.left_out_frames(1.0, false), 0);
    }

    /// The writer's word to the relay: it paces, and its path has room for a frame (`ROOMY`)
    /// or has none (`HELD`), a frame crossing it at once and the writer taking one at once,
    /// nothing counted by the page.
    const ROOMY: BulkPacing = BulkPacing {
        paced: true,
        opening: false,
        room: true,
        crossing: Some(0.0),
        takes: true,
        counted: None,
        key_out: false,
        empty: true,
    };
    const HELD: BulkPacing = BulkPacing {
        paced: true,
        opening: false,
        room: false,
        crossing: Some(0.0),
        takes: true,
        counted: None,
        key_out: false,
        empty: false,
    };

    /// A frame like the last waits to be captured while the owner's paced path would have no room
    /// for it once coded: not while the path is on time, not where the last frame is not in the
    /// relay's hands, and not where the stream names no reference to leave a frame out by.
    #[tokio::test]
    async fn a_frame_is_captured_once_its_path_has_room() {
        reset_clock();
        let last = |frame_id, took, ahead| CodedFrame {
            frame_id,
            bytes: 10_000,
            took,
            ahead,
        };
        let r = rig(true, true, 100_000, None);
        assert!(
            r.relay.frame_room(last(1, 0.0, 0), false),
            "no key frame yet"
        );
        r.relay.offer(key(1));
        r.relay.offer_paced(delta(2, 1), ROOMY);
        assert!(r.relay.frame_room(last(2, 0.0, 0), false), "on time");
        r.relay.client.pace_for_test(100_000.0);
        r.relay.inner.lock().backlog.push_back(delta(3, 2));
        r.relay.inner.lock().backlog_bytes = 20_000;
        assert!(!r.relay.frame_room(last(2, 0.1, 0), false), "20 kB stand");
        assert!(r.relay.frame_room(last(2, 0.3, 0), false), "gone by then");
        assert!(
            !r.relay.frame_room(last(2, 0.14, 1), false),
            "with the one being coded ahead of it"
        );
        assert!(r.relay.frame_room(last(2, 0.3, 1), false));
        assert!(
            !r.relay.frame_room(last(3, 0.3, 0), false),
            "3 is on its way"
        );
        assert!(!r.relay.frame_room(last(2, 0.3, 0), true), "gated");
        r.relay.inner.lock().told_room.clear();
        r.page.apart.store(true, Ordering::Relaxed);
        assert!(
            r.relay.frame_room(last(2, 0.1, 0), false) && r.relay.frame_room(last(2, 0.1, 0), true),
            "no frame waits for a link whose messages go apart"
        );
        assert!(
            r.relay.inner.lock().told_room.is_empty(),
            "nor goes on a word"
        );
        r.page.apart.store(false, Ordering::Relaxed);
        r.relay.inner.lock().tracked = false;
        assert!(r.relay.frame_room(last(2, 0.0, 0), false), "none left out");
        r.relay.inner.lock().tracked = true;
        r.relay.inner.lock().told_room.clear();
        r.relay.inner.lock().offered = Some(3);
        r.relay.inner.lock().remember_sent(3);
        r.hand(3);
        r.drained();
        assert!(r.relay.frame_room(last(3, 0.3, 0), false));
        assert!(r.relay.frame_room(last(3, 0.3, 1), false));
        assert!(r.relay.frame_room(last(3, 0.3, 2), false));
        r.relay.offer_paced(delta(5, 3), HELD);
        r.relay.offer_paced(delta(7, 5), HELD);
        r.relay.offer_paced(delta(8, 7), HELD);
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![5, 7, 8], None),
            "each captured on a word goes, whatever the ids of ticks that coded nothing"
        );
        r.relay.offer_paced(delta(9, 8), HELD);
        assert_eq!(r.relay.lost_first(), Some(9), "and none on a word used");
        r.drained();
        r.relay.inner.lock().end_lost();
        r.relay.inner.lock().backlog.clear();
        assert!(r.relay.frame_room(last(8, 0.3, 0), false));
        assert!(r.relay.frame_room(last(8, 0.3, 1), false));
        r.relay.offer_paced(delta(9, 7), HELD);
        r.relay.flush_for_gate(true, Some(delta(10, 9)));
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![9, 10], None),
            "the gate lets the two captured on a word go"
        );
        r.relay.flush_for_gate(true, Some(delta(11, 10)));
        assert_eq!(r.relay.lost_first(), Some(11), "and no other");
        r.relay.ungate(true);
        assert!(
            r.relay.frame_room(last(11, 0.3, 0), false),
            "one the gate left out is not waited for"
        );
    }

    /// The frame the encoder coded on the relay's word goes though the path turned late since; the
    /// one after it is left out as any other.
    #[tokio::test]
    async fn a_cleanup_frame_coded_on_the_relays_word_goes() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        assert_eq!(r.relay.cleanup_room(400, true), CleanupWord::Full, "gated");
        for n in 2..2 + ROOM as u16 {
            assert_eq!(r.relay.cleanup_room(400, false), CleanupWord::Room);
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![2, 3, 4], None),
            "behind one on its way out too"
        );
        assert_eq!(
            r.relay.cleanup_room(400, false),
            CleanupWord::Full,
            "but none is coded to stand in the queue of a path on time"
        );
        r.hand(ROOM);
        r.drained();
        r.relay.offer_paced(delta(5, 4), HELD);
        assert_eq!((r.ids(), r.relay.lost_first()), (vec![], Some(5)));
        assert_eq!(r.relay.cleanup_room(400, false), CleanupWord::Room);
        advance(VIDEO_RELAY_PACED_SECONDS * 2.0);
        r.relay.offer_paced(delta(6, 4), HELD);
        assert!(
            r.ids().is_empty(),
            "a word is good for the frame after it alone"
        );
    }

    /// A run at the encoder's reach stops the cleanup of every page until its page has room, or
    /// its recovery window passed.
    #[tokio::test]
    async fn a_run_at_the_encoders_reach_holds_the_cleanup_for_its_window() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        for n in 2..2 + REACH as u16 {
            assert_eq!(r.relay.cleanup_room(400, true), CleanupWord::Full);
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert_eq!(r.relay.cleanup_room(400, true), CleanupWord::Reached);
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS + 0.1);
        assert_eq!(r.relay.cleanup_room(400, true), CleanupWord::Full);
    }

    /// A page whose last frames were left out, with none after them to say so, names them as it asks
    /// for its stream; asking again once nothing came of that, it needs a key frame.
    #[tokio::test]
    async fn a_page_left_out_of_the_last_frames_names_them_once() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        assert_eq!(r.relay.page_holds(), PageHolds::Nothing);
        r.relay.offer(key(1));
        assert_eq!(r.relay.page_holds(), PageHolds::All);
        for n in 2..2 + ROOM as u16 + 1 {
            r.relay.offer(delta(n, n - 1));
        }
        let first = r.relay.lost_first().expect("a run without room");
        assert!(r.server.reports().is_empty());
        assert_eq!(r.relay.page_holds(), PageHolds::AllBut(first));
        assert_eq!(r.relay.page_holds(), PageHolds::All, "its frame is coming");
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS + 0.1);
        assert_eq!(r.relay.page_holds(), PageHolds::Nothing);
    }

    #[test]
    fn a_cleanup_frame_goes_where_any_page_has_room_and_none_is_at_its_reach() {
        use CleanupWord::{Full, Reached, Room};
        for (words, goes) in [
            (&[][..], true),
            (&[Room], true),
            (&[Full], false),
            (&[Full, Room], true),
            (&[Full, Full], false),
            (&[Room, Reached], false),
        ] {
            assert_eq!(cleanup_goes(words.iter().copied()), goes, "{words:?}");
        }
    }

    #[tokio::test]
    async fn the_owner_behind_a_paced_path_is_sent_a_frame_only_as_there_is_room() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        let mut asks = vec![r.relay.offer(key(1))];
        r.hand(1);
        r.drained();
        asks.push(r.relay.offer_paced(delta(2, 1), ROOMY));
        assert_eq!(r.ids(), vec![2], "none ahead and the writer clear: it goes");
        asks.extend([3, 4].map(|n| r.relay.offer_paced(delta(n, n - 1), ROOMY)));
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![2], Some(3)),
            "with one still on its way out the next is left out, and what predicts from it"
        );
        r.hand(1);
        r.drained();
        asks.push(r.relay.offer_paced(delta(5, 4), HELD));
        assert!(
            r.ids().is_empty() && r.server.reports().is_empty(),
            "nothing is asked of the encoder while the writer would hold the answer"
        );
        asks.push(r.relay.offer_paced(delta(6, 5), ROOMY));
        assert_eq!(
            r.server.reports(),
            vec![(3, true)],
            "once there is room the run's first frame is reported"
        );
        assert_eq!(
            *r.server.paced_reports.lock(),
            vec![3],
            "as a run of the paced path, which an encoder keeping one reference cannot predict past"
        );
        asks.push(r.relay.offer_paced(delta(7, 2), ROOMY));
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![7], None),
            "and the frame predicting from the last one sent goes out"
        );
        assert!(!asks.iter().any(|a| *a), "without a key frame asked for");
        assert_eq!(
            r.server.runs(),
            vec![
                RunEvent::Opened,
                RunEvent::Reported,
                RunEvent::PredictedPast
            ]
        );
        assert_eq!(
            r.relay.left_out_frames(1.0, false),
            4,
            "frames 3 to 6 were left out"
        );
        r.hand(1);
        r.drained();
        assert!(r.relay.waits(), "which is stream waiting, to the writer");
        advance(VIDEO_RELAY_LEFT_OUT_SECONDS + 0.01);
        assert_eq!(
            r.relay.left_out_frames(1.0, false),
            0,
            "the path has had room since"
        );
        assert_eq!(
            r.relay.left_out_frames(1.0, true),
            4,
            "which says nothing of a path where a loss holds up one frame"
        );
        assert!(!r.relay.waits(), "until none was left out for a while");
    }

    /// Frames left out while the path is being opened open a run as any other, and are no queue to
    /// the steer, which would cut the rate of a path nothing was read of, but stream that was made.
    #[tokio::test]
    async fn frames_left_out_of_a_path_being_opened_are_no_queue() {
        for (opening, queued) in [(true, 0), (false, 2)] {
            reset_clock();
            let r = rig(true, true, 100_000, None);
            r.relay.offer(key(1));
            let full = BulkPacing { opening, ..HELD };
            for n in 2..4 {
                r.relay.offer_paced(delta(n, n - 1), full);
            }
            assert_eq!((r.ids(), r.relay.lost_first()), (vec![1], Some(2)));
            assert_eq!(r.relay.left_out_frames(1.0, false), queued);
            assert!(r.relay.left_out_bytes(1.0) > 800, "made all the same");
        }
    }

    /// A window that opens over a still screen goes out at once on a path being opened that has
    /// nothing in flight, whatever its size.
    #[tokio::test]
    async fn a_large_frame_over_a_still_screen_goes_while_its_path_is_opened() {
        reset_clock();
        let r = rig(true, true, 1_000_000, None);
        let mut flight = crate::ws::flight::Flight::default();
        flight.open();
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        flight.wrote(414, now(), true, Some(1), true, false);
        advance(0.05);
        let said = crate::ws::flight::Said {
            received: 414,
            frame: 1,
            held: 0.0,
        };
        assert!(flight.note_stamp(now() + 5_000.0, said, now()));
        advance(1.0);
        let window = chunk(2, 1, false, 150_000, 0, WIRE_H264, false);
        let pacing = flight.bulk_pacing(now(), VIDEO_RELAY_PACED_SECONDS, window.data.len());
        let asked = r.relay.offer_paced(window, pacing);
        assert_eq!((asked, r.ids()), (false, vec![2]));
    }

    #[tokio::test]
    async fn a_frame_predicting_past_a_run_waits_as_any_other_for_the_paced_owners_room() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        r.relay.offer_paced(delta(3, 2), ROOMY);
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(4, 3), ROOMY);
        assert_eq!(r.server.reports(), vec![(3, true)]);
        // The path took nothing more by the time the encoder's answer came.
        r.relay.offer_paced(delta(5, 2), HELD);
        assert!(r.ids().is_empty() && r.relay.lost_first() == Some(5));
        r.relay.offer_paced(delta(6, 5), HELD);
        assert_eq!(
            r.server.reports(),
            vec![(3, true)],
            "the answer is a run of its own, reported when there is room for the next"
        );
        r.relay.offer_paced(delta(7, 6), ROOMY);
        assert_eq!(r.server.reports(), vec![(3, true), (5, true)]);
        r.relay.offer_paced(delta(8, 2), ROOMY);
        assert_eq!(r.ids(), vec![8]);
    }

    /// A run told at its reach from `first`, after a key frame at `first - 2`, and the frame
    /// predicting past it offered with `pacing`: whether it went. One left out has the run
    /// wait for room, told then as one past its reach.
    fn bridge(r: &Rig, first: u16, pacing: BulkPacing) -> bool {
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        r.relay.offer(key(first - 2));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(first - 1, first - 2), ROOMY);
        r.hand(1);
        r.drained();
        // The page has counted every frame sent before the run, a frame forced earlier among
        // them.
        let held = BulkPacing {
            counted: Some(first - 1),
            ..HELD
        };
        for n in first..first + reach {
            r.relay.offer_paced(delta(n, n - 1), held);
        }
        assert_eq!(
            r.server.reports().last(),
            Some(&(first, true)),
            "told at its reach"
        );
        let past = first + reach;
        r.relay.offer_paced(
            delta(past, first - 1),
            BulkPacing {
                counted: Some(first - 1),
                ..pacing
            },
        );
        let went = r.ids() == vec![past] && r.relay.lost_first().is_none();
        if went {
            r.hand(1);
            r.drained();
        } else {
            assert_eq!(r.relay.lost_first(), Some(past));
            r.relay.offer_paced(delta(past + 1, past), held);
            let told = r.server.reports().len();
            r.relay.offer_paced(delta(past + 2, past + 1), ROOMY);
            assert_eq!(
                r.server.reports()[told..],
                [(past, false)],
                "the run waited for room, told past its reach"
            );
        }
        went
    }

    /// A run from `first` in a cascade, the run before it from `first - 3` answered with the
    /// key frame at `first - 2`, and the frame predicting past the run offered with `pacing` once
    /// it reached its reach with no room: whether the run was told then, and whether the frame
    /// went. One left out has the run wait for room, told then as one past its reach.
    fn cascade_bridge(r: &Rig, first: u16, pacing: BulkPacing) -> (bool, bool) {
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        assert!(!r.relay.offer_paced(delta(first - 3, first - 4), HELD));
        assert_eq!(r.relay.lost_first(), Some(first - 3));
        r.relay.offer(key(first - 2));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(first - 1, first - 2), ROOMY);
        r.hand(1);
        r.drained();
        let held = BulkPacing {
            counted: Some(first - 1),
            ..HELD
        };
        for n in first..first + reach {
            r.relay.offer_paced(delta(n, n - 1), held);
        }
        let told = r.server.reports().last() == Some(&(first, true));
        let past = first + reach;
        r.relay.offer_paced(
            delta(past, first - 1),
            BulkPacing {
                counted: Some(first - 1),
                ..pacing
            },
        );
        let went = r.ids() == vec![past] && r.relay.lost_first().is_none();
        if went {
            r.hand(1);
            r.drained();
        } else {
            assert_eq!(r.relay.lost_first(), Some(past));
            r.relay.offer_paced(delta(past + 1, past), held);
            let reports = r.server.reports().len();
            r.relay.offer_paced(delta(past + 2, past + 1), ROOMY);
            assert_eq!(
                r.server.reports()[reports..],
                [(past, false)],
                "the run waited for room, told past its reach"
            );
        }
        (told, went)
    }

    /// The writer takes a frame at once behind a key frame the path holds on time, one crossing
    /// in two frame intervals.
    const TAKEN: BulkPacing = BulkPacing {
        crossing: Some(2.0 / 60.0),
        ..HELD
    };

    /// The first frame predicting past a run in a cascade goes past the room as any other: it
    /// may bridge the run, which ends the cascade.
    #[tokio::test]
    async fn the_first_frame_forced_past_a_run_in_a_cascade_goes() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        assert_eq!(
            cascade_bridge(&r, 5, TAKEN),
            (true, true),
            "the run before answered with a key frame, this one is told at its reach and the frame predicting past it goes"
        );
        assert_eq!(
            r.server
                .runs()
                .iter()
                .filter(|e| **e == RunEvent::PredictedPast)
                .count(),
            1,
            "and ends its run"
        );
    }

    /// A second frame predicting past a run in a cascade within `FLIGHT_SETTLE_S` of the first
    /// is left out: the run waits for room, as on main, and the key frame that answers it goes
    /// out alone for the flight's settle to count.
    #[tokio::test]
    async fn a_cascades_key_frames_keep_a_second_force_within_the_settle_span_from_going() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        assert_eq!(cascade_bridge(&r, 5, TAKEN), (true, true), "the first goes");
        advance(FLIGHT_SETTLE_S / 2.0);
        assert_eq!(
            cascade_bridge(&r, 20, TAKEN),
            (false, false),
            "the next in the span is not told at its reach, its frame predicting past it left out, \
             and the run told once there is room"
        );
    }

    /// The span holds only inside a cascade and only for `FLIGHT_SETTLE_S`: once a run ends on a
    /// frame predicting past it, or the span has passed, the frame predicting past a run goes
    /// past the room again.
    #[tokio::test]
    async fn a_force_goes_again_once_a_run_ends_past_it_or_the_settle_span_has_passed() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        assert_eq!(cascade_bridge(&r, 5, TAKEN), (true, true));
        assert_eq!(
            cascade_bridge(&r, 20, TAKEN),
            (false, false),
            "held in the span"
        );
        r.relay.offer_paced(delta(28, 19), ROOMY);
        assert!(
            r.ids() == vec![28] && r.relay.lost_first().is_none(),
            "a frame predicting past the run with room ends it, and the cascade"
        );
        r.hand(1);
        r.drained();
        assert!(
            bridge(&r, 40, TAKEN),
            "the next run, its key frame not answering one, has its frame forced in the span"
        );
        assert_eq!(
            cascade_bridge(&r, 60, TAKEN),
            (false, false),
            "a cascade again within the span of the last force in one"
        );
        r.relay.offer_paced(delta(68, 59), ROOMY);
        r.hand(1);
        r.drained();
        advance(FLIGHT_SETTLE_S);
        assert_eq!(
            cascade_bridge(&r, 80, TAKEN),
            (true, true),
            "past the span the frame predicting past a run in the cascade goes"
        );
    }

    /// Room for a frame behind a key frame still in flight.
    const ROOM_BEHIND_KEY: BulkPacing = BulkPacing {
        key_out: true,
        empty: false,
        ..ROOMY
    };
    /// Room, the key frame counted, a frame written behind it still in flight.
    const ROOM_BEHIND: BulkPacing = BulkPacing {
        empty: false,
        ..ROOMY
    };

    /// A run from `first` of `len` frames left out for want of room, after the key frame at
    /// `first - 2` and a delta sent behind it; that key frame answered a run before it, from
    /// `first - 3`, where `answered`.
    fn run_behind(r: &Rig, first: u16, answered: bool, len: u16) {
        if answered {
            assert!(!r.relay.offer_paced(delta(first - 3, first - 4), HELD));
        }
        r.relay.offer(key(first - 2));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(first - 1, first - 2), ROOMY);
        r.hand(1);
        r.drained();
        for n in first..first + len {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert_eq!(r.relay.lost_first(), Some(first));
    }

    /// The references of the mock's deep encoder (`Server::shallow`): x264's at 1920x1080.
    const REFERENCES: u32 = 8;

    /// In a cascade, a run whose frame before it the encoder no longer holds is answered with
    /// a key frame whenever it is told: with room behind a key frame in flight it is told only
    /// once nothing is in flight, so the key frame answering it goes out alone. An encoder that
    /// keeps one reference holds no frame before any run; a deep one, none before a run of
    /// `REFERENCES` told as it codes the frame after it.
    #[tokio::test]
    async fn a_cascades_run_the_encoder_cannot_predict_past_is_told_once_nothing_is_in_flight() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.server.shallow.store(true, Ordering::Relaxed);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        run_behind(&r, 5, true, 3);
        assert!(!r.relay.offer_paced(delta(8, 7), ROOM_BEHIND_KEY));
        assert!(
            r.server.reports().is_empty(),
            "room behind the key frame in flight: not told"
        );
        r.relay.offer_paced(delta(9, 8), ROOM_BEHIND);
        assert!(
            r.server.reports().is_empty(),
            "the key frame counted, a frame behind it still in flight: not yet"
        );
        r.relay.offer_paced(delta(10, 9), ROOMY);
        assert_eq!(
            r.server.reports(),
            vec![(5, false)],
            "nothing in flight: told, past its reach"
        );
        assert!(r.ids().is_empty(), "with nothing sent behind the tell");
        r.relay.offer(key(11));
        assert_eq!(
            (r.ids(), r.relay.lost_first()),
            (vec![11], None),
            "the key frame answering it goes out alone"
        );
        r.hand(1);
        r.drained();

        // The deep encoder: the frame forced past the run at 25 keeps the next run in the
        // cascade from an early tell (`cascade_holds`), so it grows to `REFERENCES` with the
        // frame offered with room.
        r.server.shallow.store(false, Ordering::Relaxed);
        assert_eq!(cascade_bridge(&r, 25, TAKEN), (true, true));
        let told = r.server.reports().len();
        run_behind(&r, 40, true, REFERENCES as u16 - 1);
        r.relay.offer_paced(delta(47, 46), ROOM_BEHIND_KEY);
        assert_eq!(
            r.server.reports().len(),
            told,
            "a run of REFERENCES behind the key frame: not told"
        );
        r.relay.offer_paced(delta(48, 47), ROOMY);
        assert_eq!(r.server.reports()[told..], [(40, false)]);
        r.relay.offer(key(49));
        assert_eq!(r.ids(), vec![49], "its key frame goes out alone");
    }

    /// A cascade's run waits for nothing to be in flight no longer than its recovery window,
    /// as the page's decode gate does: a page that stops counting keeps the flight full, and
    /// the run is told then, its key frame written behind what is in flight.
    #[tokio::test]
    async fn a_cascades_run_waits_for_an_empty_flight_no_longer_than_its_recovery_window() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.server.shallow.store(true, Ordering::Relaxed);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        run_behind(&r, 5, true, 3);
        r.relay.offer_paced(delta(8, 7), ROOM_BEHIND_KEY);
        let step = VIDEO_RELAY_LOST_RECOVERY_SECONDS / 4.0;
        for id in 9..12 {
            advance(step);
            r.relay.offer_paced(delta(id, id - 1), ROOM_BEHIND);
        }
        assert!(
            r.server.reports().is_empty(),
            "within its recovery window, the page counting nothing: still waiting"
        );
        advance(2.0 * step);
        assert!(!r.relay.offer_paced(delta(12, 11), ROOM_BEHIND));
        assert_eq!(
            r.server.reports(),
            vec![(5, false)],
            "past it: told, the flight still full"
        );
    }

    /// Room on a path no longer paced.
    const UNPACED: BulkPacing = BulkPacing {
        paced: false,
        ..ROOMY
    };

    /// A run left out on the paced path that waits for nothing to be in flight on an encoder
    /// keeping one reference is told as that path's though the path lapsed during the wait:
    /// the encoder takes its own depth at the tell.
    #[tokio::test]
    async fn a_run_waiting_alone_is_told_as_the_paced_paths_after_the_path_lapsed() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.server.shallow.store(true, Ordering::Relaxed);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        run_behind(&r, 5, true, 3);
        assert!(!r.relay.offer_paced(delta(8, 7), ROOM_BEHIND_KEY));
        assert!(r.server.reports().is_empty(), "waits for nothing in flight");
        r.relay.offer_paced(delta(9, 8), UNPACED);
        assert_eq!(
            r.server.reports(),
            vec![(5, true)],
            "told as the path lapsed"
        );
        assert_eq!(
            *r.server.paced_reports.lock(),
            vec![5],
            "as the paced path's, so the encoder deepens"
        );
    }

    /// The run the gate opens on the owner's paced path is that path's: told at the lift
    /// after the path lapsed during the gate, the encoder takes its own depth. A run left
    /// out on a path not paced, after a paced run ended, is not.
    #[tokio::test]
    async fn the_gates_run_on_a_paced_path_is_told_as_that_paths_at_the_lift() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        for n in 2..=3 {
            r.relay.offer(delta(n, n - 1));
        }
        r.hand(3);
        r.drained();
        for n in 4..=5 {
            r.relay.offer(delta(n, n - 1));
        }
        r.relay.flush_for_gate_paced(true, Some(delta(6, 5)), true);
        for n in 7..=8 {
            r.relay
                .flush_for_gate_paced(true, Some(delta(n, n - 1)), false);
        }
        assert_eq!(r.relay.lost_first(), Some(4));
        assert!(r.relay.ungate(true));
        r.relay.offer(delta(9, 8));
        assert_eq!(r.server.reports(), vec![(4, false)], "told at the lift");
        assert_eq!(
            *r.server.paced_reports.lock(),
            vec![4],
            "as the paced path's it was left on"
        );
        r.relay.offer(anchor(10, 1));
        assert_eq!(r.relay.lost_first(), None, "predicted past");
        r.hand(1);
        r.drained();

        r.relay
            .flush_for_gate_paced(true, Some(delta(11, 10)), false);
        assert!(r.relay.ungate(true));
        r.relay.offer(delta(12, 11));
        assert_eq!(
            r.server.reports().iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![4, 11]
        );
        assert_eq!(
            *r.server.paced_reports.lock(),
            vec![4],
            "a run left on a path not paced is not that path's"
        );
    }

    /// A run the deep encoder still predicts past is told with room as ever, a key frame in
    /// flight or not, within its reach or past it: its answer predicts past it, not a key frame
    /// to keep alone.
    #[tokio::test]
    async fn a_cascades_run_the_encoder_predicts_past_is_told_with_room_behind_a_key_frame() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        run_behind(&r, 5, true, 3);
        r.relay.offer_paced(delta(8, 7), ROOM_BEHIND_KEY);
        assert_eq!(r.server.reports(), vec![(5, true)], "told at once");
        r.relay.offer_paced(delta(9, 4), ROOMY);
        r.hand(1);
        r.drained();
        assert_eq!(r.relay.lost_first(), None);

        assert_eq!(cascade_bridge(&r, 25, TAKEN), (true, true));
        let told = r.server.reports().len();
        run_behind(&r, 40, true, REFERENCES as u16 - 2);
        r.relay.offer_paced(delta(46, 45), ROOM_BEHIND_KEY);
        assert_eq!(
            r.server.reports()[told..],
            [(40, false)],
            "a run of REFERENCES - 1, past its reach: told at once"
        );
    }

    /// Outside a cascade a run is told with room behind a key frame as before, whatever its
    /// length.
    #[tokio::test]
    async fn outside_a_cascade_a_run_is_told_with_room_behind_a_key_frame() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.server.shallow.store(true, Ordering::Relaxed);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        run_behind(&r, 5, false, 3);
        r.relay.offer_paced(delta(8, 7), ROOM_BEHIND_KEY);
        assert_eq!(r.server.reports(), vec![(5, true)]);
        r.relay.offer_paced(delta(9, 3), ROOMY);
        r.hand(1);
        r.drained();
        run_behind(&r, 20, false, VIDEO_RELAY_REACH_FRAMES as u16 + 2);
        r.relay.offer_paced(delta(27, 26), ROOM_BEHIND_KEY);
        assert_eq!(
            r.server.reports(),
            vec![(5, true), (20, false)],
            "past its reach, told at once"
        );
    }

    /// The frame predicting past a run told at its reach goes past the room where the writer
    /// sends it behind what is in flight and its own crossing is shorter than a run takes to
    /// reach its reach; a larger one is left out. Where the writer sends a frame with no rate
    /// read off the path, nothing in flight holds it back, and it goes.
    #[tokio::test]
    async fn a_frame_predicting_past_a_run_goes_past_the_room_unless_it_is_known_not_to_cross_in_time()
     {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        let crossing = |frames: f64| BulkPacing {
            crossing: Some(frames / 60.0),
            ..HELD
        };
        assert!(
            bridge(&r, 3, crossing(2.0)),
            "a frame crossing in two frame intervals goes, the path full ahead of it"
        );
        assert!(
            !bridge(&r, 20, crossing(f64::from(reach))),
            "one crossing in as long as the run behind it takes to reach its reach: left out"
        );
        let unrated = BulkPacing {
            crossing: None,
            ..HELD
        };
        assert!(
            bridge(&r, 40, unrated),
            "a frame the writer sends on a path no stamp gave a rate for goes, a key frame not the newest in flight"
        );
    }

    /// A frame the writer would keep until what is in flight is counted, behind a key frame
    /// the path does not hold on time, is left out however small: it would go only once the
    /// page counted the key frame, alone, the run behind it past its reach by then. So is one
    /// behind a key frame on a path no stamp has given a rate yet.
    #[tokio::test]
    async fn a_force_the_writer_would_hold_behind_a_key_frame_is_declined() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        let held_back = BulkPacing {
            crossing: Some(2.0 / 60.0),
            takes: false,
            ..HELD
        };
        assert!(
            !bridge(&r, 3, held_back),
            "behind a key frame the writer keeps it: left out"
        );
        let unrated = BulkPacing {
            crossing: None,
            takes: false,
            ..HELD
        };
        assert!(
            !bridge(&r, 20, unrated),
            "a key frame in flight and no rate: left out"
        );
        assert!(
            bridge(
                &r,
                40,
                BulkPacing {
                    takes: true,
                    ..held_back
                }
            ),
            "and the same frame goes where the writer sends it behind what is in flight"
        );
    }

    /// A run on the owner's paced path that reaches its reach with no room is told while the
    /// encoder still holds the frame before it, and the frame predicting past it goes whatever
    /// the room. The next run is told so only once the page counted that frame: one that
    /// reaches its reach before, and so passes it, waits for room as any other.
    #[tokio::test]
    async fn a_paced_owners_run_is_told_at_its_reach_and_one_frame_past_it_goes() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        r.hand(1);
        r.drained();
        for n in 3..2 + reach {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert!(r.server.reports().is_empty(), "a short run waits for room");
        r.relay.offer_paced(delta(2 + reach, 1 + reach), HELD);
        assert_eq!(
            (r.server.reports(), r.server.paced_reports.lock().clone()),
            (vec![(3, true)], vec![3]),
            "at its reach it is told with no room"
        );
        let past = 3 + reach;
        let asked = r.relay.offer_paced(delta(past, 2), HELD);
        assert!(
            !asked && r.ids() == vec![past] && r.relay.lost_first().is_none(),
            "and the frame predicting past it goes whatever the room: {:?}",
            r.ids()
        );
        r.hand(1);
        r.drained();

        let first = past + 1;
        for n in first..first + reach - 1 {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        let uncounted = BulkPacing {
            counted: Some(past - 1),
            ..HELD
        };
        r.relay
            .offer_paced(delta(first + reach - 1, first + reach - 2), uncounted);
        assert_eq!(
            r.server.reports().len(),
            1,
            "the next run is not told at its reach while that frame is on its way"
        );
        let counted = BulkPacing {
            counted: Some(past),
            ..HELD
        };
        r.relay
            .offer_paced(delta(first + reach, first + reach - 1), counted);
        assert_eq!(
            r.server.reports().len(),
            1,
            "nor past its reach once the page counted it"
        );
        let roomy = BulkPacing {
            counted: Some(past),
            ..ROOMY
        };
        r.relay
            .offer_paced(delta(first + reach + 1, first + reach), roomy);
        assert_eq!(
            r.server.reports().last(),
            Some(&(first, false)),
            "it is told once there is room"
        );
        // The frame a `frame_num` wrap falls on goes too, room or not, and the next run
        // starts past it.
        let after = first + reach + 3;
        r.relay.offer_paced(delta(after - 1, past), roomy);
        r.relay.offer_paced(delta(after, after - 1), roomy);
        assert_eq!(r.ids(), vec![after - 1, after]);
        r.hand(2);
        r.drained();

        for n in after + 1..after + 1 + reach {
            r.relay.offer_paced(delta(n, n - 1), counted);
        }
        assert_eq!(
            r.server.reports().last(),
            Some(&(after + 1, true)),
            "a run that reaches its reach once that frame crossed is told with no room"
        );
        r.relay
            .offer_paced(delta(after + 1 + reach, after), counted);
        assert_eq!(r.ids(), vec![after + 1 + reach]);
        assert!(
            !r.server.runs().contains(&RunEvent::TimedOut),
            "{:?}",
            r.server.runs()
        );
    }

    /// The frame sent whatever the room holds the next such frame back only until the page
    /// counted it, however far the stream runs on after: frame ids wrap.
    #[tokio::test]
    async fn a_counted_frame_past_a_run_holds_no_later_run_back() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        r.hand(1);
        r.drained();
        for n in 3..3 + reach {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        let past = 3 + reach;
        r.relay.offer_paced(delta(past, 2), HELD);
        assert_eq!(r.ids(), vec![past]);
        r.hand(1);
        r.drained();
        let counted = BulkPacing {
            counted: Some(past),
            ..ROOMY
        };
        r.relay.offer_paced(delta(past + 1, past), counted);
        r.hand(1);
        r.drained();

        let far = past + 0x8000 + 2;
        r.relay.offer(key(far));
        r.hand(1);
        r.drained();
        let since = BulkPacing {
            counted: Some(far),
            ..HELD
        };
        for n in far + 1..far + 1 + reach {
            r.relay.offer_paced(delta(n, n - 1), since);
        }
        assert_eq!(
            r.server.reports().last(),
            Some(&(far + 1, true)),
            "half the frame ids on, a run is told at its reach: {:?}",
            r.server.reports()
        );
    }

    /// Where the display's encoder keeps one reference, a run on the owner's paced path waits
    /// for room past its reach: the key frame that answers it would wait as its frames did.
    #[tokio::test]
    async fn a_paced_owners_run_waits_for_room_where_its_encoder_keeps_one_reference() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.server.shallow.store(true, Ordering::Relaxed);
        let reach = VIDEO_RELAY_REACH_FRAMES as u16;
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        r.hand(1);
        r.drained();
        for n in 3..3 + 2 * reach {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert!(r.server.reports().is_empty(), "{:?}", r.server.reports());
        r.relay
            .offer_paced(delta(3 + 2 * reach, 2 + 2 * reach), ROOMY);
        assert_eq!(r.server.reports(), vec![(3, false)], "until there is room");
    }

    #[tokio::test]
    async fn a_frame_num_wrap_makes_no_room_on_the_paced_owners_path() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        // The run passes the frame a `frame_num` wrap can fall on, which goes to a page
        // whatever its room where it can go at all: here it predicts from a frame left out.
        // The encoder, which answers nothing in this rig, was told of the run at its reach.
        for n in 3..(WRAP as u16 + 4) {
            r.relay.offer_paced(delta(n, n - 1), HELD);
        }
        assert!(
            r.ids() == vec![2] && r.server.reports() == vec![(3, true)],
            "nothing more is asked of the encoder for it: {:?}",
            r.server.reports()
        );
        r.hand(1);
        r.drained();
        r.relay
            .offer_paced(delta(WRAP as u16 + 4, WRAP as u16 + 3), ROOMY);
        assert_eq!(r.server.reports().len(), 1, "nor once the path has room");
    }

    #[tokio::test]
    async fn a_paced_owners_run_has_its_window_from_when_the_encoder_is_told() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.hand(1);
        r.drained();
        r.relay.offer_paced(delta(2, 1), ROOMY);
        let mut asks = vec![r.relay.offer_paced(delta(3, 2), ROOMY)];
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS + 1.0);
        asks.push(r.relay.offer_paced(delta(4, 3), HELD));
        assert!(
            r.relay.has_live_rows() && r.server.reports().is_empty(),
            "a run of any age waits on while the path takes nothing"
        );
        r.hand(1);
        r.drained();
        asks.push(r.relay.offer_paced(delta(5, 4), ROOMY));
        assert_eq!(
            r.server.reports(),
            vec![(3, true)],
            "and is reported once there is room"
        );
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS / 2.0);
        asks.push(r.relay.offer_paced(delta(6, 5), ROOMY));
        assert!(
            !asks.iter().any(|a| *a) && r.relay.has_live_rows(),
            "with a window of its own for the encoder to predict past it"
        );
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS);
        assert!(
            r.relay.offer_paced(delta(7, 6), ROOMY) && !r.relay.has_live_rows(),
            "past which it costs a key frame"
        );
    }

    /// What the owner's gate counts behind a paced path: the frames still with the relay,
    /// a frame's chunks (its rows) once.
    #[tokio::test]
    async fn the_frames_waiting_count_a_frames_chunks_once() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        assert_eq!(r.relay.waiting_frames(), 0);
        for row in 0..3 {
            r.relay.offer(chunk(1, 1, true, 400, row, WIRE_H264, false));
        }
        assert_eq!(r.relay.waiting_frames(), 1);
        for n in 2..5 {
            for row in 0..3 {
                r.relay
                    .offer(chunk(n, n - 1, false, 400, row, WIRE_H264, false));
            }
        }
        assert_eq!(r.relay.backlog_len(), 12);
        assert_eq!(r.relay.waiting_frames(), 4);
    }

    #[tokio::test]
    async fn the_encoder_is_told_of_each_frame_every_page_holds() {
        reset_clock();
        let o = rig(true, true, 100_000, None);
        let r = rig(false, true, 100_000, Some(o.server.clone()));
        for q in [&o, &r] {
            q.relay.offer(key(1));
        }
        assert_eq!(
            (
                o.server.handed.lock().clone(),
                o.server.acked.lock().clone()
            ),
            (vec![1], vec![])
        );
        o.hand(1);
        assert!(
            o.server.acked.lock().is_empty(),
            "a key frame one page holds is not yet common"
        );
        r.hand(1);
        assert_eq!(o.server.acked.lock().clone(), vec![1]);
        for n in 2..=3u16 {
            for q in [&o, &r] {
                q.relay.offer(delta(n, n - 1));
                q.hand(1);
                q.drained();
            }
        }
        assert_eq!(o.server.acked.lock().clone(), vec![1, 2, 3]);
        r.full();
        for n in 4..=6u16 {
            o.relay.offer(delta(n, n - 1));
            o.hand(1);
            r.relay.offer(delta(n, n - 1));
        }
        assert_eq!(
            (r.relay.lost_first(), o.server.acked.lock().clone()),
            (Some(4), vec![1, 2, 3])
        );
        assert_eq!(o.server.handed.lock().clone(), vec![1, 2, 3]);
        o.relay.offer(anchor(12, 3));
        o.hand(1);
        r.relay.offer(anchor(12, 3));
        assert_eq!(
            (r.ids().last(), r.relay.lost_first()),
            (Some(&12), None),
            "an anchor predicting from a common frame ends the run"
        );
        assert_eq!(
            (o.server.handed.lock().last(), o.server.acked.lock().last()),
            (Some(&12), Some(&3))
        );
        r.hand(1);
        assert_eq!(o.server.acked.lock().last(), Some(&12));
        for n in 13..(13 + REACH as u16 - 1) {
            o.relay.offer(delta(n, n - 1));
            r.relay.offer(delta(n, n - 1));
        }
        assert_eq!(
            (r.relay.lost_first(), r.server.reports()),
            (Some(13), vec![])
        );
        r.relay.mark_far(FAR);
        o.relay.offer(anchor(24, 12));
        r.relay.offer(anchor(24, 12));
        assert!(
            r.relay.lost_first() == Some(24) && r.ids().last() != Some(&24),
            "a page too far behind is not sent an anchor"
        );
        r.relay.offer(delta(26, 4));
        assert!(
            r.ids().last() != Some(&26) && r.relay.lost_first() == Some(24),
            "a frame predicting from one never sent is held back"
        );
        r.relay.flush_for_gate(false, None);
        o.relay.offer(delta(25, 24));
        let n = o.relay.backlog_len();
        o.hand(n);
        assert_eq!(
            o.server.acked.lock().last(),
            Some(&25),
            "a page waiting for a key frame holds no frame back"
        );
        r.relay.stop();
        o.relay.stop();
    }

    #[tokio::test]
    async fn the_frame_after_a_key_frame_is_left_out_like_any_other() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        r.relay.offer(key(1));
        r.full();
        r.relay.offer(delta(2, 1));
        assert_eq!((r.ids().last(), r.relay.lost_first()), (Some(&1), Some(2)));
    }

    #[tokio::test]
    async fn an_anchored_run_waits_longer_for_room() {
        reset_clock();
        let r = rig(false, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.drained();
        r.relay.offer(anchor(12, 2));
        r.hand(1);
        r.full();
        r.relay.mark_far(FAR);
        for n in 13..16 {
            r.relay.offer(delta(n, n - 1));
        }
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS + 0.5);
        let asked = r.relay.offer(delta(16, 15));
        assert!(
            !asked && r.relay.lost_first() == Some(13),
            "an anchored run is not answered with a key frame after a second"
        );
        advance(VIDEO_RELAY_ANCHORED_RECOVERY_SECONDS);
        assert!(r.relay.offer(delta(17, 16)), "but is past its own limit");
    }

    #[tokio::test]
    async fn the_owners_gate_opens_a_run_and_lifts_without_a_key_frame() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        for n in 2..=3 {
            r.relay.offer(delta(n, n - 1));
        }
        r.hand(3);
        r.drained();
        for n in 4..=5 {
            r.relay.offer(delta(n, n - 1));
        }
        r.relay.flush_for_gate(true, Some(delta(6, 5)));
        for n in 7..=8 {
            r.relay.flush_for_gate(true, Some(delta(n, n - 1)));
        }
        assert!(
            r.ids().is_empty()
                && r.relay.lost_first() == Some(4)
                && r.relay.has_live_rows()
                && !r.relay.was_sent(4)
        );
        assert!(
            r.server.reports().is_empty(),
            "tells the encoder nothing while it holds"
        );
        assert!(
            r.relay.ungate(true),
            "the lift, the acks caught up, needs no key frame"
        );
        let asked = r.relay.offer(delta(9, 8));
        assert!(r.server.reports() == vec![(4, false)] && !asked && r.ids().is_empty());
        assert!(
            r.server.paced_reports.lock().is_empty(),
            "a run the gate opened is no paced path's"
        );
        let asked = r.relay.offer(anchor(10, 1));
        assert!(!asked && r.ids() == vec![10] && r.relay.lost_first().is_none());

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(anchor(2, 1));
        r.hand(2);
        r.drained();
        r.relay.flush_for_gate(true, Some(delta(3, 2)));
        advance(VIDEO_RELAY_ANCHORED_RECOVERY_SECONDS + 1.0);
        assert!(r.relay.ungate(true) && !r.relay.offer(delta(4, 3)));
        assert_eq!(
            r.server.reports().iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![3]
        );
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS / 2.0);
        assert!(
            !r.relay.offer(delta(5, 4)) && r.ids().is_empty(),
            "waits for the frame predicting past it"
        );
        advance(VIDEO_RELAY_LOST_RECOVERY_SECONDS);
        assert!(
            r.relay.offer(delta(6, 5)),
            "no longer than the unanchored wait"
        );

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.relay.flush_for_gate(true, None);
        assert!(
            r.relay.ungate(true) && !r.relay.offer(delta(3, 2)) && r.ids() == vec![3],
            "a gate on which nothing was dropped resumes as it stood"
        );
    }

    #[tokio::test]
    async fn an_anchor_the_client_can_decode_passes_the_gate() {
        reset_clock();
        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        for n in 2..=3 {
            r.relay.offer(delta(n, n - 1));
        }
        r.hand(3);
        r.drained();
        r.relay.flush_for_gate(true, Some(delta(4, 3)));
        r.relay.flush_for_gate(true, Some(delta(5, 4)));
        r.relay.flush_for_gate(true, Some(anchor(6, 3)));
        assert!(r.ids() == vec![6] && r.relay.was_sent(6) && r.relay.lost_first().is_none());
        for n in 7..=8 {
            r.relay.flush_for_gate(true, Some(delta(n, n - 1)));
        }
        assert!(
            r.ids() == vec![6] && r.relay.lost_first() == Some(7) && r.server.reports().is_empty()
        );
        assert!(r.relay.ungate(true));
        let asked = r.relay.offer(delta(9, 8));
        assert!(r.server.reports().iter().map(|r| r.0).collect::<Vec<_>>() == vec![7] && !asked);
        let asked = r.relay.offer(delta(10, 6));
        assert!(!asked && r.ids() == vec![6, 10] && r.relay.lost_first().is_none());

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.drained();
        r.relay.flush_for_gate(true, Some(delta(3, 2)));
        r.relay.flush_for_gate(true, Some(anchor(4, 3)));
        assert!(
            r.ids().is_empty() && r.relay.lost_first() == Some(3),
            "an anchor predicting from a dropped frame is dropped"
        );

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.drained();
        r.relay.offer(delta(3, 2));
        r.relay.offer(anchor(4, 3));
        r.relay.flush_for_gate(true, Some(delta(5, 4)));
        assert!(
            r.ids().is_empty() && r.relay.lost_first() == Some(3),
            "as is one queued behind a frame the same flush drops"
        );

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.relay.flush_for_gate(true, Some(delta(3, 2)));
        let lifted = !r.relay.ungate(false);
        r.relay.hold_sync();
        assert!(
            lifted && !r.relay.has_live_rows() && !r.relay.offer(delta(4, 3)) && r.ids().is_empty(),
            "a re-probed client waits for the lift's key frame"
        );

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.relay.flush_for_gate(false, Some(delta(3, 2)));
        assert!(
            !r.relay.ungate(true) && !r.relay.has_live_rows(),
            "so does a stalled one"
        );

        let r = rig(true, true, 100_000, None);
        r.relay.offer(key(1));
        r.relay.offer(delta(2, 1));
        r.hand(2);
        r.relay.flush_for_gate(true, Some(delta(3, 2)));
        r.relay.flush_for_gate(true, Some(key(4)));
        assert!(
            !r.relay.ungate(true) && !r.relay.has_live_rows(),
            "and one a key frame was dropped for"
        );
    }

    #[tokio::test]
    async fn an_untracked_stream_skips_ahead_to_the_next_key_frame() {
        reset_clock();
        let r = rig(false, true, 2000, None);
        r.relay.offer(key(1));
        r.hand(1);
        let asks: Vec<bool> = (2..9u16)
            .map(|n| r.relay.offer(chunk(n, n, false, 400, 0, WIRE_H264, false)))
            .collect();
        assert!(
            asks.iter().any(|a| *a),
            "queued to its budget, then asks for a key frame"
        );
        assert!(r.server.reports().is_empty());
        r.relay.offer(chunk(9, 9, false, 400, 0, WIRE_H264, false));
        assert!(r.ids().is_empty(), "its deltas wait for that key frame");
        r.relay
            .flush_for_gate(true, Some(chunk(10, 10, false, 400, 0, WIRE_H264, false)));
        assert!(!r.relay.ungate(true));

        // The budget: a fresh relay waits for a key frame, the frames behind one queue, and a
        // client past its budget skips ahead.
        let r = rig(false, true, 250, None);
        let small = |fid: u16, key: bool| chunk(fid, fid, key, 88, 0, WIRE_H264, false);
        assert!(r.relay.offer(small(0, false)) && r.ids().is_empty());
        assert!(
            !r.relay.offer(small(1, true))
                && !r.relay.offer(small(2, false))
                && r.relay.backlog_len() == 2
        );
        r.relay.offer(small(3, false));
        assert!(
            r.ids().is_empty() && !r.relay.has_live_rows(),
            "past its budget skips ahead"
        );
        assert!(!r.relay.offer(small(4, false)) && r.ids().is_empty());
    }

    #[tokio::test]
    async fn a_lift_asks_for_one_key_frame_and_the_sync_floor_holds() {
        reset_clock();
        let r = rig(true, true, 8 * 1024 * 1024, None);
        r.relay.flush_for_gate(true, None);
        // The lift's own IDR request is the server's; the relay is told one is coming.
        r.relay.hold_sync();
        let asks: Vec<bool> = (10..13u16)
            .map(|n| r.relay.offer(delta(n, n - 1)))
            .collect();
        assert!(
            !asks.iter().any(|a| *a),
            "the deltas ahead of the key frame ask for none"
        );
        r.relay.offer(key(13));
        assert!(!r.relay.offer(delta(14, 13)) && r.relay.backlog_len() == 2);
        r.relay.flush_for_gate(true, None);
        advance(VIDEO_RELAY_SYNC_FLOOR_SECONDS + 0.1);
        assert!(
            r.relay.offer(delta(15, 14)),
            "a relay whose key frame never came asks again after the sync floor"
        );
    }

    /// A frame of `size` bytes as pixelflux frames it.
    fn wire_frame(frame_id: u16, size: usize, is_key: bool) -> RelayItem {
        let mut item = if is_key {
            key(frame_id)
        } else {
            delta(frame_id, frame_id.wrapping_sub(1))
        };
        let mut data = item.data.to_vec();
        data.resize(size, 0);
        item.data = Bytes::from(data);
        item
    }

    /// A 600 KB key frame, then a delta frame a second, into one relay over a socket taking
    /// `rate` bytes a second; whether its client was kept, and how many frames were written.
    async fn relay_run(rate: f64, seconds: f64, liveness: Liveness) -> (bool, usize) {
        let socket = FakeSocket::new(1, rate, 0, liveness);
        let server = Server::new(true);
        let relay = VideoRelay::new(
            server.clone(),
            "primary",
            socket.client.clone(),
            8 * 1024 * 1024,
        );
        relay.start();
        let start = now();
        relay.offer(wire_frame(1, 600 * 1024, true));
        let mut fid = 1;
        while now() - start < seconds {
            tokio::time::sleep(Duration::from_secs(1)).await;
            fid += 1;
            relay.offer(wire_frame(fid, 4 * 1024, false));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let kept = server.died.lock().is_empty() && !socket.client.closed();
        let frames = socket.writes.lock().len();
        relay.stop();
        socket.stop();
        (kept, frames)
    }

    #[tokio::test]
    async fn a_relay_draining_a_key_frame_for_seconds_keeps_its_client() {
        let (kept, frames) = relay_run(150.0 * 1024.0, 6.0, Liveness::default()).await;
        assert!(kept, "600 KB at 150 KB/s drains for about 4 s");
        assert!(
            frames >= 3,
            "and it goes on sending after it: {frames} frames written"
        );
    }

    #[tokio::test]
    async fn a_socket_is_judged_by_progress_not_by_time() {
        let short = Liveness {
            stall_s: 1.5,
            probe_s: 0.1,
        };
        let (kept, _) = relay_run(150.0 * 1024.0, 5.0, short).await;
        assert!(
            kept,
            "a slow socket outlasts a stall bound shorter than its drain"
        );

        let socket = FakeSocket::new(1, 0.0, 0, short);
        let server = Server::new(true);
        let relay = VideoRelay::new(
            server.clone(),
            "primary",
            socket.client.clone(),
            8 * 1024 * 1024,
        );
        relay.start();
        let start = now();
        relay.offer(wire_frame(1, 600 * 1024, true));
        while server.died.lock().is_empty() && now() - start < 8.0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let took = now() - start;
        assert!(
            !server.died.lock().is_empty() && took < 3.0,
            "a socket taking nothing is dropped, after {took:.2} s"
        );
        relay.stop();
        socket.stop();
    }

    #[tokio::test]
    async fn the_relay_judges_the_connection_over_its_windows() {
        reset_clock();
        let r = rig(false, true, 250, None);
        r.relay.set_verdict_window(0.05);
        let frame = |fid: u16, key: bool| chunk(fid, fid, key, 88, 0, WIRE_H264, false);
        let fid = std::cell::Cell::new(0u16);
        let window = |frames: u16, relay: &VideoRelay| {
            for _ in 0..frames {
                fid.set(fid.get() + 1);
                relay.offer(frame(fid.get(), true));
                relay.clear_backlog();
            }
            advance(0.05 + 0.005);
        };
        for _ in 0..3 {
            window(30, &r.relay);
        }
        assert!(
            r.server.verdicts.lock().is_empty(),
            "a client sent every chunk is told nothing"
        );
        for _ in 0..2 {
            r.relay.flush_for_gate(false, None);
            window(30, &r.relay);
        }
        assert!(
            r.server.verdicts.lock().is_empty(),
            "nor one held back as stalled"
        );
        for _ in 0..30 {
            r.relay.flush_for_gate(true, None);
        }
        advance(0.05 + 0.005);
        fid.set(fid.get() + 1);
        r.relay.offer(frame(fid.get(), true));
        assert_eq!(
            r.server.verdicts.lock().clone(),
            vec![(r.page.client.id, true)],
            "chunks the gate holds back make it poor"
        );
        window(30, &r.relay);
        window(30, &r.relay);
        assert_eq!(
            r.server.verdicts.lock().clone(),
            vec![(r.page.client.id, true), (r.page.client.id, false)]
        );
    }
}
