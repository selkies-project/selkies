/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a page may change of what its display streams, and the congestion loop that steers it.
//!
//! Every value a page sends passes the shared sanitizer, so no verb can bypass a locked or narrowed
//! range. Video keys apply to the sending display only, as each display's pipeline owns its running
//! values; audio and the clipboard policy are stream-global whichever display asserts them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use super::pipeline::MediaPipeline;
use log::{debug, info, warn};
use selkies_rtc::rtp::clock;
use selkies_rtc::rtp::pacer::CLEANUP_PACE_SHARE;
use selkies_rtc::rtp::twcc::{TWCC_QUEUE_MS, Window};
use serde_json::{Value as Json, json};

use crate::audio::red_step;
use crate::settings::{effective_cpu_encode_threading, settings, settings_mut};
use crate::webrtc::peer::{Peer, PeerTick};
use crate::webrtc::service::{State, WebRtcService, bitrate_range};
use crate::ws::owed::{Answer, Before, OwedRate};
use crate::ws::state::{DisplayState, display_settings, json_f64};
use crate::ws::steer::{
    CongestionSteer, LinkAllowance, LinkProbeTick, PathProbe, SteerTick, peak_ceiling_kbps,
};
use crate::ws::trains::{PathTrains, TrainRun, TrainTick};

/// The least and the most bytes of a train of padding (`ws::trains`): two packets, and what a
/// bottleneck's buffer of 64 kB takes with a third of it left for the packets beside them. The
/// pacer lets a frame's leading burst out at up to 63 kB.
const TRAIN_LEAST: usize = 2 * 1200;
const TRAIN_MOST: usize = 40_000;

/// Seconds of the cleanup's rate a still screen's cleanup frame comes to at most (pixelflux's
/// `cleanup_cap`).
pub const CLEANUP_FRAME_S: f64 = 0.2;
/// What RTP, FlexFEC, and retransmissions add to such a frame on the wire: each peer's pacer takes
/// such a frame into its video queue whole (`Pacer::set_frame_floor`).
pub const CLEANUP_FRAME_OVERHEAD: f64 = 1.5;
/// Between congestion ticks.
const CONGESTION_TICK: Duration = Duration::from_secs(1);
/// How often the peers' path queues are read between ticks.
const QUEUE_PROBE: Duration = Duration::from_millis(100);
/// A queue this deep, in s, standing on a peer's path runs the tick at once rather than at its
/// next second: a link that narrowed fills its queue within a fraction of one.
const EARLY_QUEUE_S: f64 = 0.15;
/// The most an early tick's projected queue reads, in s.
const EARLY_QUEUE_MAX_S: f64 = 2.0;

/// The queue an early tick acts on, in s: the one its probe read, `queue_s`, is a queue-depth old,
/// and meanwhile the stream went on at the target, `target_kbps`, the queue growing by what that sent
/// past the path's delivery, `delivered_bps`, for as long (at most `EARLY_QUEUE_MAX_S`).
fn early_queue_s(queue_s: f64, target_kbps: f64, delivered_bps: f64) -> f64 {
    let over = (target_kbps * 1000.0 - delivered_bps).max(0.0) / delivered_bps.max(1.0);
    (queue_s * (1.0 + over)).min(EARLY_QUEUE_MAX_S)
}
/// A rate cut by a queue the path showed whose bridge drops more than `FPS_SHED_SHARE` of the
/// frames for its budget (content the coarsest quantizer cannot fit to the path) lowers the
/// capture's rate by the share let through, to `FPS_FLOOR` at least (a target cut by loss alone, on
/// a path that never queued, sheds nothing): the encoder then predicts each frame from the one
/// before, where the bridge's drops leave one without long-term references nothing but a key frame
/// to code, which overshoots again. Past `FPS_MIN_FRAMES` a tick it climbs back `FPS_RISE` a tick
/// while the budget drops `FPS_KEEP_SHARE` or less, and to the configured rate once the rate is
/// back at its ceiling (`shed_step`).
const FPS_SHED_SHARE: f64 = 0.5;
const FPS_KEEP_SHARE: f64 = 0.1;
const FPS_RISE: f64 = 1.25;
const FPS_FLOOR: f64 = 2.0;
const FPS_MIN_FRAMES: u64 = 4;

/// What one peer's control tick tells its display's [`DisplayTick`], read off the tick's
/// transport-wide feedback `window` with the peer's audio taken out of it.
pub(crate) struct PeerReading<'a, H> {
    peer_id: &'a str,
    handle: &'a H,
    tick: &'a PeerTick,
    window: &'a Window,
    audio_bps: f64,
    /// What the path delivered to the video, in bit/s; 0 with no goodput read.
    video_goodput: f64,
    /// The queue standing or still building, in ms, where the window read one.
    standing: Option<f64>,
    /// How deep the queue is by the window's end, in ms.
    depth_ms: f64,
    /// Whether the peer's queue ran this tick early (`queues_crossed`).
    ran_early: bool,
}

impl<'a, H> PeerReading<'a, H> {
    /// The reading of a peer whose audio sent `audio_bps`, `early` the queue in s and what the
    /// path delivered while it stood where its queue ran the tick early: such a tick reads the
    /// window since the last, mostly from before the queue, so the path's rate is what it
    /// delivered while the queue stood.
    pub(crate) fn of(
        peer_id: &'a str,
        handle: &'a H,
        tick: &'a PeerTick,
        window: &'a Window,
        audio_bps: f64,
        early: Option<(f64, f64)>,
    ) -> Self {
        let video_goodput = if window.goodput_bps > 0 {
            (window.goodput_bps as f64 - audio_bps * (1.0 - window.loss_fraction)).max(1.0)
        } else {
            0.0
        };
        let standing = window
            .queue_ms
            .map(|q| q.max(window.queue_rising_ms.unwrap_or(0.0)));
        let mut depth_ms = window.queue_depth_ms.unwrap_or(0.0);
        let (video_goodput, standing) = match early {
            Some((queue_s, delivered)) => {
                depth_ms = depth_ms.max(queue_s * 1000.0);
                (
                    (delivered - audio_bps).max(1.0),
                    Some(standing.unwrap_or(0.0).max(queue_s * 1000.0)),
                )
            }
            None => (video_goodput, standing),
        };
        PeerReading {
            peer_id,
            handle,
            tick,
            window,
            audio_bps,
            video_goodput,
            standing,
            depth_ms,
            ran_early: early.is_some(),
        }
    }
}

/// A peer's audio rate, what its path delivered, and its RED depth and configured depth.
pub(crate) struct AudioShare<H> {
    peer_id: String,
    peer: H,
    audio_bps: f64,
    goodput_bps: f64,
    depth: Option<(usize, usize)>,
}

/// One display's peers over a congestion tick, read for its steer: the least video goodput,
/// the worst loss, the deepest queue, the most sent, and the peers to act on (`H`, their
/// handles).
pub(crate) struct DisplayTick<H> {
    goodputs: Vec<f64>,
    worst_loss: f64,
    queue_ms: Option<f64>,
    depth_ms: f64,
    sent_bps: f64,
    padding_bps: f64,
    pacer_dropped: bool,
    /// Whether a peer's queue ran this tick early (`queues_crossed`).
    early: bool,
    /// Whether a peer's path delay stands raised by another flow's queue
    /// (`Window::path_raised`).
    raised: bool,
    rooms: Vec<f64>,
    paces: Vec<f64>,
    peers: Vec<H>,
    audio: Vec<AudioShare<H>>,
}

impl<H> Default for DisplayTick<H> {
    fn default() -> Self {
        DisplayTick {
            goodputs: Vec::new(),
            worst_loss: 0.0,
            queue_ms: None,
            depth_ms: 0.0,
            sent_bps: 0.0,
            padding_bps: 0.0,
            pacer_dropped: false,
            early: false,
            raised: false,
            rooms: Vec::new(),
            paces: Vec::new(),
            peers: Vec::new(),
            audio: Vec::new(),
        }
    }
}

impl<H: Clone> DisplayTick<H> {
    /// Fold one peer's reading in.
    pub(crate) fn note(&mut self, r: &PeerReading<'_, H>) {
        if r.video_goodput > 0.0 {
            self.goodputs.push(r.video_goodput);
        }
        if r.audio_bps > 0.0 && r.window.goodput_bps > 0 {
            self.audio.push(AudioShare {
                peer_id: r.peer_id.to_string(),
                peer: r.handle.clone(),
                audio_bps: r.audio_bps,
                goodput_bps: r.window.goodput_bps as f64,
                depth: r.tick.red_depth,
            });
        }
        if let Some(room) = r.tick.room_bps {
            self.rooms.push(room);
        }
        if let Some(pace) = r.tick.pace_bps {
            self.paces.push(pace as f64);
        }
        self.peers.push(r.handle.clone());
        self.sent_bps = self
            .sent_bps
            .max((r.window.sent_bps as f64 - r.audio_bps).max(0.0));
        self.padding_bps = self.padding_bps.max(r.window.padding_bps as f64);
        self.pacer_dropped |= r.tick.video_dropped > 0;
        self.early |= r.ran_early;
        self.raised |= r.window.path_raised;
        self.worst_loss = self.worst_loss.max(r.window.loss_fraction);
        if let Some(standing) = r.standing {
            self.queue_ms = Some(self.queue_ms.unwrap_or(0.0).max(standing));
            self.depth_ms = self.depth_ms.max(r.depth_ms);
        }
    }

    /// The queue the steer reads, in s, with the stream at `current_kbps` and the path
    /// delivering `goodput_bps`: the deepest where one stood past `TWCC_QUEUE_MS`, else 0, and
    /// `None` where no peer read one. An early tick reads a queue a queue-depth old: meanwhile
    /// the stream went on at the target, and the queue grew by what that sent past the
    /// delivery for as long (`early_queue_s`).
    pub(crate) fn queue_s(&self, current_kbps: f64, goodput_bps: f64) -> Option<f64> {
        let queue_s = self.queue_ms.map(|q| {
            if q > TWCC_QUEUE_MS {
                q.max(self.depth_ms) / 1000.0
            } else {
                0.0
            }
        });
        if self.early {
            queue_s.map(|q| early_queue_s(q, current_kbps, goodput_bps))
        } else {
            queue_s
        }
    }
}

/// The payload bit/s a peer's audio sent since the last tick, from the octets it had sent then
/// and when (`before`) and the octets it has sent `now`; 0 on its first tick.
pub(crate) fn audio_rate(before: Option<(u64, f64)>, octets: u64, now: f64) -> f64 {
    match before {
        Some((sent, at)) if now > at => octets.saturating_sub(sent) as f64 * 8.0 / (now - at),
        _ => 0.0,
    }
}

/// What a display's bridge counted since `before`, its counts now `counts`: all of them where it
/// is another bridge, which a page that reloads brings, counting from nothing again.
fn counted_since(before: (u64, u64), counts: (u64, u64)) -> (u64, u64) {
    match (
        counts.0.checked_sub(before.0),
        counts.1.checked_sub(before.1),
    ) {
        (Some(over), Some(passed)) => (over, passed),
        _ => counts,
    }
}

/// One congestion tick's answer for a display's capture rate: whether its bridge dropped most of
/// the tick's frames (`over` of `over + passed`) for the budget, whatever cut it, and the rate to
/// shed to where it changes (`Some(None)` back at the configured rate). `shed` is the rate shed to
/// now, `queued` whether a queue the path showed cut the target (module constants `FPS_*`).
pub(crate) fn shed_step(
    configured: f64,
    shed: Option<f64>,
    over: u64,
    passed: u64,
    queued: bool,
    target: f64,
    ceiling: f64,
) -> (bool, Option<Option<f64>>) {
    let total = over + passed;
    let crowded = total >= FPS_MIN_FRAMES && over as f64 > FPS_SHED_SHARE * total as f64;
    if configured <= 0.0 {
        return (crowded, None);
    }
    let at_ceiling = target >= ceiling.round();
    let fps = if queued && !at_ceiling && crowded {
        Some(
            FPS_FLOOR
                .max(configured.min(shed.unwrap_or(configured) * passed as f64 / total as f64)),
        )
    } else if let Some(shed) = shed
        && (at_ceiling || over as f64 <= FPS_KEEP_SHARE * total as f64)
    {
        (!at_ceiling && shed * FPS_RISE < configured).then_some(shed * FPS_RISE)
    } else {
        return (crowded, None);
    };
    if fps == shed {
        return (crowded, None);
    }
    (crowded, Some(fps))
}

/// The keys a page's `SETTINGS` may change.
const SETTINGS_ALLOWED: [&str; 20] = [
    "rate_control_mode",
    "video_crf",
    "video_bitrate",
    "audio_bitrate",
    "framerate",
    "use_cpu",
    "cpu_encode_threading",
    "enable_binary_clipboard",
    "manual_resolution",
    "manual_width",
    "manual_height",
    "force_aligned_resolution",
    "encoder",
    "video_fullcolor",
    "video_10bit",
    "video_streaming_mode",
    "use_paint_over_quality",
    "video_lossless_still",
    "video_paintover_crf",
    "video_paintover_burst_frames",
];
/// The keys a pipeline applies live or by a restart.
const VIDEO_SETTINGS: [&str; 14] = [
    "rate_control_mode",
    "video_crf",
    "video_bitrate",
    "framerate",
    "use_cpu",
    "cpu_encode_threading",
    "encoder",
    "video_fullcolor",
    "video_10bit",
    "video_streaming_mode",
    "use_paint_over_quality",
    "video_lossless_still",
    "video_paintover_crf",
    "video_paintover_burst_frames",
];

/// A display's settings value as `SETTINGS` carries it.
fn display_value(state: &State, display: &str, key: &str) -> Json {
    display_settings(state.displays.get(display), &state.seeds)
        .get(key)
        .cloned()
        .unwrap_or(Json::Null)
}

/// Store a sanitized value on a display's entry.
fn store_on_entry(entry: &mut DisplayState, key: &str, value: &Json) {
    let as_f64 = json_f64(value).unwrap_or(0.0);
    let as_bool = value.as_bool().unwrap_or(false);
    match key {
        "encoder" => entry.encoder = value.as_str().unwrap_or(&entry.encoder).to_string(),
        "framerate" => entry.framerate = as_f64,
        "video_crf" => entry.video_crf = as_f64 as i64,
        "video_bitrate" => entry.video_bitrate = as_f64,
        "video_fullcolor" => entry.video_fullcolor = as_bool,
        "video_10bit" => entry.video_10bit = as_bool,
        "video_streaming_mode" => entry.video_streaming_mode = as_bool,
        "use_cpu" => {
            entry.use_cpu = as_bool;
            entry.use_cpu_requested = Some(as_bool);
        }
        "cpu_encode_threading" => entry.cpu_encode_threading = as_bool,
        "use_paint_over_quality" => entry.use_paint_over_quality = as_bool,
        "video_lossless_still" => entry.video_lossless_still = as_bool,
        "video_paintover_crf" => entry.video_paintover_crf = as_f64 as i64,
        "video_paintover_burst_frames" => entry.video_paintover_burst_frames = as_f64 as i64,
        "rate_control_mode" => {
            entry.rate_control_mode = value
                .as_str()
                .unwrap_or(&entry.rate_control_mode)
                .to_string();
        }
        "force_aligned_resolution" => entry.force_aligned_resolution = as_bool,
        _ => {}
    }
}

fn sanitize(key: &str, value: &Json) -> Option<Json> {
    settings().sanitize_client_setting(key, Some(value), "webrtc")
}

/// Whether a sanitized value is what a display runs with; numbers compare by value, as a sanitizer
/// may answer an integer in a float's place.
fn same_value(a: &Json, b: &Json) -> bool {
    match (json_f64(a), json_f64(b)) {
        (Some(x), Some(y)) if !a.is_boolean() && !b.is_boolean() => x == y,
        _ => a == b,
    }
}

impl WebRtcService {
    /// Whether a display's software encoder threads: its client's request, the operator's value, or
    /// what its encoder defaults to. The request is the display's own, never seeded from another's.
    pub(crate) fn cpu_encode_threading_for(&self, display: &str) -> bool {
        let st = self.st.lock();
        let Some(d) = st.displays.get(display) else {
            return st.seeds.cpu_encode_threading;
        };
        effective_cpu_encode_threading(
            &d.encoder,
            d.cpu_encode_threading_requested,
            st.seeds.cpu_encode_threading,
            st.seeds.cpu_encode_threading_provided,
        )
    }

    /// Store one video setting as the display's current value and apply it to its live pipeline. The
    /// primary's encoder is written through to the settings, since transport services re-seed from
    /// them on a mode switch. The senders take a new codec ahead of the capture restart that produces
    /// it, so no frame of one codec goes out packed as another.
    pub(crate) async fn apply_display_setting(&self, display: &str, key: &str, value: Json) {
        if !VIDEO_SETTINGS.contains(&key) {
            return;
        }
        let (before, pipeline) = {
            let mut st = self.st.lock();
            let before = display_value(&st, display, key);
            if let Some(entry) = st.displays.get_mut(display) {
                store_on_entry(entry, key, &value);
            }
            if display == "primary" {
                let seeds = &mut st.seeds;
                match key {
                    "encoder" => {
                        seeds.encoder = value.as_str().unwrap_or(&seeds.encoder).to_string();
                    }
                    "video_bitrate" => {
                        seeds.video_bitrate = json_f64(&value).unwrap_or(seeds.video_bitrate);
                    }
                    "framerate" => seeds.framerate = json_f64(&value).unwrap_or(seeds.framerate),
                    "video_fullcolor" => {
                        seeds.video_fullcolor = value.as_bool().unwrap_or(seeds.video_fullcolor);
                    }
                    "video_10bit" => {
                        seeds.video_10bit = value.as_bool().unwrap_or(seeds.video_10bit);
                    }
                    "video_lossless_still" => {
                        seeds.video_lossless_still =
                            value.as_bool().unwrap_or(seeds.video_lossless_still);
                    }
                    _ => {}
                }
            }
            (before, st.pipelines.get(display).cloned())
        };
        if key == "encoder" {
            // Where nothing chose them, the threads follow the encoder, set ahead of the capture
            // restart the new encoder takes.
            let threading = self.cpu_encode_threading_for(display);
            if let Some(entry) = self.st.lock().displays.get_mut(display) {
                entry.cpu_encode_threading = threading;
            }
            if let Some(pipeline) = &pipeline {
                pipeline
                    .apply_setting("cpu_encode_threading", &json!(threading))
                    .await;
            }
            self.engine
                .switch_display_codec(display, value.as_str().unwrap_or("h264enc"))
                .await;
        }
        let steered = self.policy.lock().congestion_control;
        let (capped, cbr_ceiling) = {
            let st = self.st.lock();
            st.displays.get(display).map_or((false, None), |d| {
                (d.capped(steered), Some(d.video_bitrate))
            })
        };
        // A capped display's peak is the steer's: the bitrate a client chose is CBR's, which a
        // display turning to CBR starts no higher than.
        if key == "video_bitrate" && capped {
            return;
        }
        if key == "rate_control_mode"
            && steered
            && !capped
            && let (Some(pipeline), Some(ceiling)) = (&pipeline, cbr_ceiling)
            && pipeline.video_bitrate() > ceiling
        {
            pipeline.set_video_bitrate(ceiling).await;
        }
        let raised = key == "video_bitrate"
            && self
                .raise_to_ceiling(display, json_f64(&before).unwrap_or(0.0))
                .await;
        if let Some(pipeline) = &pipeline
            && !raised
        {
            pipeline.apply_setting(key, &value).await;
        }
        if key == "video_bitrate"
            && json_f64(&value).unwrap_or(0.0) < json_f64(&before).unwrap_or(0.0)
        {
            self.hold_to_ceiling(display).await;
        }
        if key == "framerate"
            && !self.wayland()
            && let Some(pipeline) = &pipeline
        {
            // In the layout's turn: a pass sets its modes at the rate it read when it began. The
            // outputs run at the fastest display of the layout, this stream's rate before one.
            let _guard = self.display_lock.lock().await;
            let fps = {
                let st = self.st.lock();
                WebRtcService::fastest_framerate(&st, st.layouts.keys())
            }
            .max(pipeline.framerate());
            self.deps.display.refresh_output_mode(fps).await;
        }
        if key == "encoder" && display == "primary" {
            let mut s = settings_mut();
            s.set_str("encoder", value.as_str().unwrap_or("h264enc").to_string());
            s.encoder_client_set = true;
        }
    }

    /// Start a CBR display's stream toward a bitrate setting raised from `before` kbps, its pacers
    /// sized for it ahead of the encoder; whether the raise was one, over a stream congestion
    /// control steers to pages, which then sets the encoder's rate. Given the whole ceiling at
    /// once, the encoder codes at it for up to a second against pacers sized for the old rate, and
    /// then into a path that may carry a fraction of it.
    async fn raise_to_ceiling(&self, display: &str, before: f64) -> bool {
        let Some(pipeline) = self.pipeline(display) else {
            return false;
        };
        let (lo, hi) = bitrate_range();
        let before = before.clamp(lo, hi);
        let steered = self.policy.lock().congestion_control;
        let ceiling = self.rate_ceiling(display, steered, lo, hi);
        if ceiling <= before {
            return false;
        }
        let peers: Vec<(String, Peer)> = self
            .engine
            .peers
            .lock()
            .iter()
            .filter(|(_, p)| p.display_id == display)
            .map(|(id, p)| (id.clone(), p.peer.clone()))
            .collect();
        for (_, peer) in &peers {
            peer.set_encoder_bps((ceiling * 1000.0) as u64);
        }
        if peers.is_empty() || !steered || pipeline.rc_mode() != "cbr" {
            return false;
        }
        let owned = peers.iter().any(|(id, _)| self.peer_owns(id));
        let owners: Vec<&Peer> = peers
            .iter()
            .filter(|(id, _)| !owned || self.peer_owns(id))
            .map(|(_, p)| p)
            .collect();
        // What the least of the owners' paths delivered bursts at, where each measured it.
        let mut room = Some(f64::INFINITY);
        for peer in &owners {
            room = match (room, peer.burst().await) {
                (Some(room), Some(burst)) => Some(room.min(burst)),
                _ => None,
            };
        }
        let current = pipeline.video_bitrate();
        let counts = self.engine.video_budget_counts(display);
        let (target, hold, shed) = {
            let mut st = self.st.lock();
            let steer = st.congestion.entry(display.to_string()).or_default();
            let target = steer
                .raised_kbps(current, before, ceiling, room.map(|bps| bps / 1000.0))
                .round();
            let hold = steer.holds_to_target();
            let mut shed = None;
            if current.round() >= before.round() {
                steer.raise_ceiling(clock::monotonic());
            }
            if target > current.round() {
                // The capture rate shed to the old rate's budget is no rate for this one's.
                shed = st.shed_fps.remove(display);
                if let Some(counts) = counts {
                    st.budget_counts.insert(display.to_string(), counts);
                }
            }
            (target, hold, shed)
        };
        if target <= current.round() {
            return true;
        }
        for peer in &owners {
            peer.raise_steered_bps((target * 1000.0) as u64);
        }
        if shed.is_some() {
            pipeline.shed_framerate(None);
        }
        self.engine
            .set_video_budget(display, Some(target * 1000.0), hold, pipeline.framerate());
        info!(target: "webrtc", "Congestion control[{display}]: {current:.0} -> {target:.0} kbps toward a bitrate raised to {ceiling:.0}");
        pipeline.set_video_bitrate(target).await;
        true
    }

    /// Bring a display's stream down to a lowered bitrate setting at once, as its next congestion
    /// tick would: its pacers sized for the setting, the cleanup's link allowance held within their
    /// new pace, and the video budget and cleanup frame floor to both. Left to the tick, a ceiling
    /// lowered under motion lets up to a second of the old rate's overshoot into all three.
    async fn hold_to_ceiling(&self, display: &str) {
        let Some(pipeline) = self.pipeline(display) else {
            return;
        };
        let (lo, hi) = bitrate_range();
        let ceiling = {
            let st = self.st.lock();
            st.displays
                .get(display)
                .map_or(hi, |d| d.video_bitrate)
                .clamp(lo, hi)
        };
        let peers: Vec<(String, Peer)> = self
            .engine
            .peers
            .lock()
            .iter()
            .filter(|(_, p)| p.display_id == display)
            .map(|(id, p)| (id.clone(), p.peer.clone()))
            .collect();
        for (_, peer) in &peers {
            peer.set_encoder_bps((ceiling * 1000.0) as u64);
        }
        if !self.policy.lock().congestion_control || pipeline.rc_mode() != "cbr" {
            return;
        }
        let owners: Vec<&Peer> = {
            let owning: Vec<&Peer> = peers
                .iter()
                .filter(|(id, _)| self.peer_owns(id))
                .map(|(_, p)| p)
                .collect();
            if owning.is_empty() {
                peers.iter().map(|(_, p)| p).collect()
            } else {
                owning
            }
        };
        let mut paces = Vec::new();
        for peer in &owners {
            if let Some(pace) = peer.pace().await {
                paces.push(CLEANUP_PACE_SHARE * pace as f64);
            }
        }
        let pace = paces.into_iter().reduce(f64::min);
        let kbps = {
            let mut st = self.st.lock();
            match st.link_allowances.get_mut(display) {
                Some(allowance) => {
                    if let Some(told) = allowance.note(None, hi, pace) {
                        pipeline.set_link_rate(told);
                    }
                    allowance.told_kbps() as f64
                }
                None => 0.0,
            }
        };
        let hold = self
            .st
            .lock()
            .congestion
            .get(display)
            .is_none_or(CongestionSteer::holds_to_target);
        self.engine.set_video_budget(
            display,
            Some(ceiling.max(kbps / LinkAllowance::SHARE) * 1000.0),
            hold,
            pipeline.framerate(),
        );
        for peer in owners {
            peer.set_frame_floor(
                (kbps * 1000.0 / 8.0 * CLEANUP_FRAME_S * CLEANUP_FRAME_OVERHEAD) as usize,
            );
        }
    }

    /// A display's capture streams `encoder` in place of the one asked for: the setting follows, its
    /// senders switch codec, and every client hears of it.
    pub(crate) async fn encoder_demoted(&self, display: &str, encoder: &str) {
        {
            let mut st = self.st.lock();
            if let Some(entry) = st.displays.get_mut(display) {
                entry.encoder = encoder.to_string();
            }
            if display == "primary" {
                st.seeds.encoder = encoder.to_string();
            }
        }
        if display == "primary" {
            settings_mut().set_str("encoder", encoder.to_string());
        }
        self.engine.switch_display_codec(display, encoder).await;
        self.broadcast_server_settings();
    }

    /// Turn a format setting off for a display whose joining peer cannot decode it, and tell every
    /// client; a setting the operator holds stays, which leaves that peer without a picture. The
    /// payload advertises the primary's value, so it is taken out of the settings too: an operator's
    /// override left in it would come back from the client and turn the format on again.
    pub(crate) async fn format_declined(
        &self,
        display: &str,
        setting: &'static str,
        fmt: &str,
        label: &str,
    ) -> bool {
        let on = {
            let st = self.st.lock();
            display_value(&st, display, setting)
                .as_bool()
                .unwrap_or(false)
        };
        if !on {
            return true;
        }
        let locked = match setting {
            "video_fullcolor" => settings().video_fullcolor().locked,
            _ => settings().video_10bit().locked,
        };
        if locked {
            return false;
        }
        warn!(target: "webrtc", "A WebRTC peer of display '{display}' decodes no {fmt} of its codec; {label} is off.");
        self.apply_display_setting(display, setting, json!(false))
            .await;
        if display == "primary" {
            settings_mut().set_bool(setting, false);
        }
        self.broadcast_server_settings();
        true
    }

    /// Apply a client `SETTINGS` payload to the display that sent it. Video keys apply to the sending
    /// display only; audio and the clipboard policy are stream-global whichever display asserts them.
    /// A `scaling_dpi` in the primary's payload, or in any display's on Wayland, runs `handle_scaling`;
    /// the primary's `color_scheme` goes to the desktop;
    /// a secondary's `displayPosition` may move it to any side of the primary after joining.
    pub async fn handle_update_settings(&self, payload: &Json, display: &str) {
        let Some(map) = payload.as_object() else {
            return;
        };
        if display != "primary" && !self.st.lock().displays.contains_key(display) {
            warn!(target: "webrtc", "Ignoring settings for unknown display '{display}' (not connected).");
            return;
        }
        if let (Some(layout), Some(input)) = (
            map.get("keyboardLayout").and_then(Json::as_str),
            self.input(),
        ) && !layout.is_empty()
        {
            input.apply_client_keyboard_layout(layout).await;
        }
        if display == "primary"
            && let (Some(scheme), Some(input)) = (map.get("color_scheme"), self.input())
            && let Some(scheme) =
                sanitize("color_scheme", scheme).and_then(|v| v.as_str().map(str::to_string))
        {
            input.apply_client_color_scheme(&scheme);
        }
        if let Some(dpi) = map.get("scaling_dpi").filter(|d| !d.is_null())
            && (display == "primary" || self.wayland())
        {
            match json_f64(dpi) {
                Some(dpi) => self.handle_scaling(dpi, display).await,
                None => {
                    warn!(target: "webrtc", "Ignoring malformed scaling_dpi in SETTINGS: {dpi}")
                }
            }
        }
        if let Some(scale) = map.get("displayScale").and_then(json_f64)
            && (0.05..=100.0).contains(&scale)
        {
            let changed = {
                let mut st = self.st.lock();
                match st.displays.get_mut(display) {
                    Some(entry) if entry.client_scale != Some(scale) => {
                        entry.client_scale = Some(scale);
                        true
                    }
                    _ => false,
                }
            };
            if changed {
                self.broadcast_display_config();
            }
        }
        if display != "primary"
            && let Some(position) = map.get("displayPosition").filter(|p| !p.is_null())
        {
            let position = position.as_str().unwrap_or("");
            let known = ["right", "left", "up", "down"].contains(&position)
                || (position == "duplicate" && self.deps.display.host_monitors());
            if !known {
                warn!(target: "webrtc", "Ignoring invalid displayPosition from '{display}': {position:?}");
            } else {
                let moved = {
                    let mut st = self.st.lock();
                    match st.displays.get_mut(display) {
                        Some(entry) if entry.position != position => {
                            entry.position = position.to_string();
                            true
                        }
                        _ => false,
                    }
                };
                if moved {
                    self.reconfigure_displays().await;
                }
            }
        }
        let threading_before = self.cpu_encode_threading_for(display);
        for key in SETTINGS_ALLOWED {
            let Some(client_value) = map.get(key).filter(|v| !v.is_null()) else {
                continue;
            };
            if key == "cpu_encode_threading" {
                let requested = sanitize(key, client_value).and_then(|r| r.as_bool());
                if let Some(requested) = requested {
                    if let Some(entry) = self.st.lock().displays.get_mut(display) {
                        entry.cpu_encode_threading_requested = Some(requested);
                    }
                    let threading = self.cpu_encode_threading_for(display);
                    self.apply_display_setting(display, key, json!(threading))
                        .await;
                }
                continue;
            }
            if key == "rate_control_mode" && !settings().enable_rate_control().on {
                debug!(target: "webrtc", "Server has rate control disabled. Ignoring update for '{key}'.");
                continue;
            }
            if ["manual_resolution", "manual_width", "manual_height"].contains(&key)
                && display != "primary"
            {
                continue;
            }
            let Some(sanitized) = sanitize(key, client_value) else {
                continue;
            };
            let current = {
                let st = self.st.lock();
                match key {
                    "audio_bitrate" => json!(st.seeds.audio_bitrate),
                    "enable_binary_clipboard" => json!(st.enable_binary_clipboard),
                    "force_aligned_resolution" => st
                        .displays
                        .get(display)
                        .map_or(Json::Null, |d| json!(d.force_aligned_resolution)),
                    _ => display_value(&st, display, key),
                }
            };
            if same_value(&sanitized, &current) {
                continue;
            }
            match key {
                "audio_bitrate" => {
                    // Audio lives only on the primary pipeline.
                    let bps = json_f64(&sanitized).unwrap_or(0.0) as i64;
                    if let Some(pipeline) = self.pipeline("primary") {
                        pipeline.set_audio_bitrate(bps as i32);
                    }
                    self.st.lock().seeds.audio_bitrate = bps;
                }
                "enable_binary_clipboard" => {
                    let enabled = sanitized.as_bool().unwrap_or(false);
                    self.deps.clipboard.set_binary_enabled(enabled).await;
                    self.st.lock().enable_binary_clipboard = enabled;
                }
                _ if VIDEO_SETTINGS.contains(&key) => {
                    self.apply_display_setting(display, key, sanitized.clone())
                        .await;
                }
                "force_aligned_resolution" => {
                    if let Some(entry) = self.st.lock().displays.get_mut(display) {
                        store_on_entry(entry, key, &sanitized);
                    }
                }
                // Read by the resize paths and at startup.
                _ => {}
            }
            debug!(target: "webrtc", "Updated setting '{key}' for display '{display}' from {current} to {sanitized}");
        }
        if display == "primary" && self.cpu_encode_threading_for(display) != threading_before {
            // The page shows what the display runs with, and an encoder change can move it.
            self.broadcast_server_settings();
        }
        if display == "primary" {
            self.primary_sized.send_replace(true);
        }
    }

    /// Video bitrate change for the display whose page sent it.
    pub async fn handle_video_bitrate_change(&self, kbps: i64, display: &str) {
        self.apply_sanitized(display, "video_bitrate", &json!(kbps))
            .await;
    }

    /// Frame rate change for the display whose page sent it.
    pub async fn handle_fps_change(&self, fps: f64, display: &str) {
        self.apply_sanitized(display, "framerate", &json!(fps))
            .await;
    }

    /// CRF change for the display whose page sent it.
    pub async fn handle_crf_change(&self, crf: i64, display: &str) {
        self.apply_sanitized(display, "video_crf", &json!(crf))
            .await;
    }

    async fn apply_sanitized(&self, display: &str, key: &str, value: &Json) {
        let Some(sanitized) = sanitize(key, value) else {
            return;
        };
        let current = {
            let st = self.st.lock();
            display_value(&st, display, key)
        };
        if !same_value(&sanitized, &current) {
            self.apply_display_setting(display, key, sanitized).await;
        }
    }

    /// Audio bitrate change, in bps, sanitized like `SETTINGS`.
    pub async fn handle_audio_bitrate_change(&self, bps: i64) {
        let Some(sanitized) = sanitize("audio_bitrate", &json!(bps)) else {
            return;
        };
        let bps = json_f64(&sanitized).unwrap_or(0.0) as i64;
        if self.st.lock().seeds.audio_bitrate == bps {
            return;
        }
        if let Some(pipeline) = self.pipeline("primary") {
            pipeline.set_audio_bitrate(bps as i32);
        }
        self.st.lock().seeds.audio_bitrate = bps;
    }

    /// Rate-control switch for the display whose page sent it; honors the server's lock.
    pub async fn handle_rate_control_change(&self, mode: &str, display: &str) {
        if !settings().enable_rate_control().on {
            debug!(target: "webrtc", "Server has rate control disabled. Ignoring rate-control change.");
            return;
        }
        self.apply_display_setting(display, "rate_control_mode", json!(mode))
            .await;
    }

    /// GCC-style bitrate adaptation from transport-wide feedback: per display, follow the slowest of
    /// its peers' goodput estimates with headroom, back off on the first tick whose one-way delay
    /// shows a queue standing, or still building, `TWCC_QUEUE_MS` past the path's own, multiplicatively
    /// on two ticks of loss in a row, and hold there before recovering (`CongestionSteer`). One display's
    /// congested link never steers another's stream. The peers are the display's owner when it sent
    /// feedback, as over WebSockets the owner's acks steer: a viewer's or a controller's beside the
    /// owner on a slower link do not pull the owner's stream down; all of them otherwise. A CBR
    /// display's target and a CRF display's peak are steered and padded alike, the CRF one under
    /// its own ceiling (`peak_ceiling`). Each peer's own loss and queue set its sender's FlexFEC
    /// repairs (`Peer::tick`). The tick runs once a second, and at once, at most once between two,
    /// when a peer's feedback shows a queue of `EARLY_QUEUE_S` (`TWCC_QUEUE_MS` while its steer
    /// lifts past a wall it learned, `CongestionSteer::lifting`) on a path its steer is not already
    /// draining: a link that narrowed fills its queue within a fraction of a second. That tick reads
    /// the path's rate from what it delivered while the queue stood, and the queue as it stands
    /// past the feedback's lag (`early_queue_s`). While a peer's path delay stands raised by
    /// another flow's queue, and after it until the stream carries again what it did before, the
    /// steer holds no wall (`CongestionSteer::share_path`). The rate a queue cut a target from is
    /// owed, and asked for between the ticks (`settle_owed`).
    ///
    /// The ceiling is the user-selected bitrate in CBR and, in CRF, the rate the display's
    /// largest frame asks for (`ws::steer::peak_ceiling_kbps`) within the configured range's high end
    /// (`DisplayState::rate_ceiling`): control only backs off below it and recovers up to it.
    /// Damage-gated encoders are application-limited, so measured goodput may lift the target when
    /// it shows real headroom but never drags it down. The pacer rides the same tick but is configured
    /// for every peer before the feedback gate, since it must run on links that never send transport-cc.
    pub(crate) async fn congestion_control_loop(self: Arc<Self>, pacer_on: bool) {
        let (lo, hi) = bitrate_range();
        debug!(target: "webrtc", "Congestion control loop started (range {lo}-{hi} kbps).");
        let mut interval = tokio::time::interval(CONGESTION_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut probe = tokio::time::interval(QUEUE_PROBE);
        probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ticked = tokio::time::Instant::now();
        // At most one early tick between two regular ones: each still reads a second's worth.
        let mut early_spent = false;
        loop {
            let early = tokio::select! {
                _ = interval.tick() => {
                    early_spent = false;
                    None
                }
                _ = probe.tick() => {
                    self.settle_owed(lo, hi).await;
                    if early_spent || ticked.elapsed() < 2 * QUEUE_PROBE {
                        continue;
                    }
                    let crossed = self.queues_crossed().await;
                    if crossed.is_empty() {
                        continue;
                    }
                    Some(crossed)
                }
            };
            if self.st.lock().shutdown {
                return;
            }
            self.congestion_tick(pacer_on, lo, hi, early.as_ref()).await;
            if early.is_some() {
                early_spent = true;
                interval.reset();
            }
            ticked = tokio::time::Instant::now();
        }
    }

    /// The peers whose path shows a queue of `EARLY_QUEUE_S` or more, with the queue and the
    /// rate the path delivered while it stood, where their display's steer is not holding a
    /// backoff already.
    async fn queues_crossed(&self) -> HashMap<String, (f64, f64)> {
        let now = clock::monotonic();
        let mut crossed = HashMap::new();
        let cc_on = self.policy.lock().congestion_control;
        if !cc_on {
            return crossed;
        }
        for (peer_id, display, queue_s, delivered) in self.engine.peer_queues().await {
            if !self.steers(&display, cc_on) {
                continue;
            }
            let Some(delivered) = delivered.filter(|d| *d > 0.0) else {
                continue;
            };
            let (holding, lifting) = self
                .st
                .lock()
                .congestion
                .get(&display)
                .map_or((false, false), |steer| {
                    (steer.holding(now), steer.lifting())
                });
            let early_s = if lifting {
                TWCC_QUEUE_MS / 1000.0
            } else {
                EARLY_QUEUE_S
            };
            if queue_s < early_s {
                continue;
            }
            if queue_s < EARLY_QUEUE_S {
                debug!(target: "webrtc", "Congestion control: an early tick for a lift's queue of {:.0} ms", queue_s * 1000.0);
            }
            if !holding {
                crossed.insert(peer_id, (queue_s, delivered));
            }
        }
        crossed
    }

    /// Ask the paths of the displays a rate is owed to for it once their queue is gone, and take
    /// their answers (`ws::owed`), between ticks: until then a screen that changes is coded at the
    /// cut rate. A display several peers without an owner steer is left to the climb, since which
    /// of their paths cut it is not kept.
    async fn settle_owed(&self, lo: f64, hi: f64) {
        let displays: Vec<String> = {
            let st = self.st.lock();
            let owed = st.owed_rates.iter().filter(|(_, owed)| owed.is_some());
            owed.map(|(display, _)| display.clone()).collect()
        };
        let cc_on = self.policy.lock().congestion_control;
        for display in displays {
            let Some(pipeline) = self
                .pipeline(&display)
                .filter(|_| self.steers(&display, cc_on))
            else {
                self.st.lock().owed_rates.remove(&display);
                continue;
            };
            let Some(peer) = self.steering_peer(&display) else {
                continue;
            };
            let Some((queue_s, ended)) = peer.asked().await else {
                continue;
            };
            let ceiling = self.rate_ceiling(&display, cc_on, lo, hi);
            let ceiling = if pipeline.rc_mode() == "cbr" {
                ceiling
            } else {
                self.peak_ceiling(&display, pipeline.as_ref(), ceiling)
            };
            let (current, now) = (pipeline.video_bitrate(), clock::monotonic());
            let (target, hold, line) = {
                let mut guard = self.st.lock();
                let st = &mut *guard;
                let Some(owed) = st.owed_rates.get_mut(&display) else {
                    continue;
                };
                if !owed.asked() {
                    let padded = st.path_probes.get(&display).is_some_and(|p| p.padding);
                    if queue_s * 1000.0 <= TWCC_QUEUE_MS
                        && !padded
                        && let Some(run) = owed.ask(current, TRAIN_MOST, now)
                    {
                        peer.ask_path(run);
                    }
                    continue;
                }
                let steer = st.congestion.entry(display.clone()).or_default();
                let Answer::Carries {
                    kbps,
                    crossed_kbps,
                    before_kbps,
                    peak_settled,
                } = owed.answer(ended, false, steer, current, now)
                else {
                    continue;
                };
                let line = format!(
                    "Congestion control[{display}]: video bitrate {current:.0} -> {:.0} kbps (the path carries {crossed_kbps:.0} kbps once its queue is gone; {before_kbps:.0} before the cut)",
                    kbps.min(ceiling)
                );
                if peak_settled == Some(false) {
                    st.peak_settled.remove(&display);
                }
                (kbps.min(ceiling).round(), steer.holds_to_target(), line)
            };
            info!(target: "webrtc", "{line}");
            peer.path_widened();
            peer.set_pace_bound(None);
            peer.set_steered_bps(Some((target * 1000.0) as u64));
            self.engine.set_video_budget(
                &display,
                Some(target * 1000.0),
                hold,
                pipeline.framerate(),
            );
            pipeline.set_video_bitrate(target).await;
        }
    }

    /// The one peer whose feedback steers a display: its owner, or the only one it has.
    fn steering_peer(&self, display: &str) -> Option<Peer> {
        let peers: Vec<(String, Peer)> = (self.engine.peers.lock().iter())
            .filter(|(_, p)| p.display_id == display)
            .map(|(id, p)| (id.clone(), p.peer.clone()))
            .collect();
        let owner = peers.iter().find(|(id, _)| self.peer_owns(id));
        let only = peers.first().filter(|_| peers.len() == 1);
        owner.or(only).map(|(_, peer)| peer.clone())
    }

    /// One tick of the steer; `early` names the peers whose queue ran it ahead of its second,
    /// with what their probe read (`queues_crossed`).
    async fn congestion_tick(
        &self,
        pacer_on: bool,
        lo: f64,
        hi: f64,
        early: Option<&HashMap<String, (f64, f64)>>,
    ) {
        let cc_on = self.policy.lock().congestion_control;
        let ticks = self.engine.peer_ticks().await;
        if let Some(metrics) = &self.deps.rtc_metrics {
            for (_, display, tick) in &ticks {
                if let Some(snapshot) = &tick.snapshot {
                    metrics.pacer_snapshot(display, snapshot);
                }
            }
            metrics.bridge_drops(&self.engine.bridge_drops());
        }
        let mut per_display: HashMap<String, DisplayTick<Peer>> = HashMap::new();
        let mut by_owner: HashMap<String, DisplayTick<Peer>> = HashMap::new();
        // The peers a display's padding goes to: its owner where it has one.
        let mut padded: HashMap<String, Vec<(String, Peer)>> = HashMap::new();
        let mut padded_owner: HashMap<String, Vec<(String, Peer)>> = HashMap::new();
        // The peers that receive a display's video, by the windows their paths reported: past one,
        // its still-screen cleanup keeps to the constant rate (`LinkAllowance::share`).
        let mut streaming: HashMap<String, usize> = HashMap::new();
        {
            let live: HashSet<&String> = ticks.iter().map(|(peer_id, ..)| peer_id).collect();
            self.st
                .lock()
                .audio_sent
                .retain(|peer_id, _| live.contains(peer_id));
        }
        for (peer_id, display, tick) in ticks {
            let handle = self
                .engine
                .peers
                .lock()
                .get(&peer_id)
                .map(|p| p.peer.clone());
            let Some(handle) = handle else { continue };
            let owns = self.peer_owns(&peer_id);
            padded
                .entry(display.clone())
                .or_default()
                .push((peer_id.clone(), handle.clone()));
            if owns {
                padded_owner
                    .entry(display.clone())
                    .or_default()
                    .push((peer_id.clone(), handle.clone()));
            }
            if pacer_on {
                let ceiling = self.rate_ceiling(&display, self.steers(&display, cc_on), lo, hi);
                handle.set_encoder_bps((ceiling * 1000.0) as u64);
            }
            if tick.train.is_some() {
                let mut st = self.st.lock();
                st.path_trains.entry(display.clone()).or_default().ended = tick.train;
            }
            let audio_bps = {
                let now = clock::monotonic();
                let mut st = self.st.lock();
                match tick.audio_octets {
                    Some(octets) => audio_rate(
                        st.audio_sent.insert(peer_id.clone(), (octets, now)),
                        octets,
                        now,
                    ),
                    None => {
                        st.audio_sent.remove(&peer_id);
                        0.0
                    }
                }
            };
            let Some(window) = tick.window.as_ref() else {
                continue;
            };
            let video_on = self
                .engine
                .peers
                .lock()
                .get(&peer_id)
                .is_some_and(|p| !p.video_paused);
            if video_on {
                *streaming.entry(display.clone()).or_default() += 1;
            }
            let reading = PeerReading::of(
                &peer_id,
                &handle,
                &tick,
                window,
                audio_bps,
                early.and_then(|e| e.get(&peer_id)).copied(),
            );
            per_display
                .entry(display.clone())
                .or_default()
                .note(&reading);
            if owns {
                by_owner.entry(display).or_default().note(&reading);
            }
        }
        per_display.extend(by_owner);
        padded.extend(padded_owner);
        if !cc_on {
            for bucket in per_display.values() {
                for peer in &bucket.peers {
                    peer.set_steered_bps(None);
                }
            }
            return;
        }
        let ticked: Vec<String> = per_display.keys().cloned().collect();
        for (did, bucket) in per_display {
            let Some(pipeline) = self.pipeline(&did) else {
                continue;
            };
            if !self.steers(&did, cc_on) {
                // A CRF display whose encoder reads no peak streams at the bitrate its client
                // chose, which a device that runs at the bitrate whatever the mode codes at.
                self.engine
                    .set_video_budget(&did, None, false, pipeline.framerate());
                for peer in &bucket.peers {
                    peer.set_steered_bps(None);
                }
                let chosen = self.st.lock().displays.get(&did).map(|d| d.video_bitrate);
                if let Some(chosen) = chosen
                    && pipeline.video_bitrate() != chosen
                {
                    pipeline.set_video_bitrate(chosen).await;
                }
                continue;
            }
            let Some(goodput) = bucket.goodputs.iter().copied().reduce(f64::min) else {
                continue;
            };
            let current = pipeline.video_bitrate();
            let capped = pipeline.rc_mode() != "cbr";
            let ceiling = self.rate_ceiling(&did, cc_on, lo, hi);
            let ceiling = if capped {
                self.peak_ceiling(&did, pipeline.as_ref(), ceiling)
            } else {
                ceiling
            };
            let queue_s = bucket.queue_s(current, goodput);
            let now = clock::monotonic();
            // The least any of the display's peers paces at: under the target, that peer's wire
            // carries the pace at most.
            let least_pace = bucket.paces.iter().copied().reduce(f64::min);
            let probed = self
                .st
                .lock()
                .path_probes
                .get(&did)
                .is_some_and(|p| p.padding);
            let (target, restored, queued, hold, bound) = {
                let mut guard = self.st.lock();
                let st = &mut *guard;
                let steer = st.congestion.entry(did.clone()).or_default();
                steer.share_path(bucket.raised, goodput / 1000.0, now);
                let uncut = queue_s.is_some_and(|q| q > 0.0).then(|| steer.clone());
                let target = steer
                    .target(SteerTick {
                        current,
                        ceiling,
                        floor: lo,
                        goodput_bps: goodput,
                        loss: bucket.worst_loss,
                        now,
                        queue_s,
                        offered_bps: Some(bucket.sent_bps),
                        acked_offered_bps: None,
                        capacity_bps: None,
                        probed,
                        pacer_dropped: bucket.pacer_dropped,
                        pace_bps: least_pace,
                        standing_s: bucket.queue_ms.map(|q| q.max(0.0) / 1000.0),
                    })
                    .round();
                // A peak the padding alone fills climbs `PROBE_STEP` a second at most: the
                // start's doubling is for a stream that has content to show for it, and padding
                // that outruns the path queues the audio beside it.
                let target = if capped && probed {
                    target.min(
                        (current * CongestionSteer::PROBE_STEP.powf(CONGESTION_TICK.as_secs_f64()))
                            .round()
                            .max(current),
                    )
                } else {
                    target
                };
                note_owed(
                    st.owed_rates.entry(did.clone()).or_default(),
                    uncut.map(|steer| Before {
                        steer,
                        kbps: current,
                        peak_settled: st.peak_settled.contains(&did),
                        audio_kbps: (bucket.audio.iter())
                            .map(|share| share.audio_bps / 1000.0)
                            .fold(0.0, f64::max),
                    }),
                    target,
                    queue_s,
                    goodput / 1000.0,
                    now,
                );
                // A target cut by a queue the path showed (the steer holds the capacity it
                // measured), not by loss alone on a path that never queued: only then do repairs
                // answer it.
                (
                    target,
                    steer.restored,
                    steer.queued_capacity(),
                    steer.holds_to_target(),
                    steer.pace_bound_kbps(now),
                )
            };
            for peer in &bucket.peers {
                peer.set_steered_bps(Some((target * 1000.0) as u64));
                peer.set_pace_bound(bound.map(|kbps| (kbps * 1000.0) as u64));
            }
            let crowded = self.shed_frames(&did, pipeline.as_ref(), target, ceiling, queued);
            let cut = target < ceiling.round();
            for share in &bucket.audio {
                let Some((depth, configured)) = share.depth else {
                    continue;
                };
                let (peer_id, audio_bps, goodput_bps) =
                    (&share.peer_id, share.audio_bps, share.goodput_bps);
                if let Some(shed) = red_step(depth, configured, audio_bps, goodput_bps, cut) {
                    share.peer.shed_red(shed);
                    info!(
                        target: "webrtc",
                        "Congestion control: audio redundancy of peer {peer_id} at depth {} ({:.0} kbit/s of {:.0} delivered)",
                        shed.unwrap_or(configured),
                        audio_bps / 1000.0,
                        goodput_bps / 1000.0
                    );
                }
            }
            // What peers' burst delivery shows of the path bounds the cleanup, not a frame's
            // round-trip crossing. Once the target is cut, the cleanup may probe that supported
            // rate only on clean ticks it actually fills. A crowded moving stream or a trickle's
            // under-filled window must not masquerade as spare path capacity.
            let room = bucket.rooms.iter().copied().reduce(f64::min);
            let pace = least_pace.map(|pace| CLEANUP_PACE_SHARE * pace);
            let filled = !crowded
                && room.is_some_and(|bps| bps > 0.0)
                && self
                    .engine
                    .video_budget_fill(&did)
                    .is_some_and(|fill| fill >= LinkAllowance::SHARE);
            let shared = streaming.get(&did).copied().unwrap_or(0) >= 2;
            let allowance = {
                let mut st = self.st.lock();
                let allowance = st.link_allowances.entry(did.clone()).or_default();
                let sharing = allowance.share(shared);
                let sample_in_history =
                    queue_s.is_some_and(|q| q > 0.0) || allowance.kbps.unwrap_or(0) == 0 || filled;
                let told = if cut {
                    allowance.probe_tick(
                        LinkProbeTick {
                            measured_bps: room,
                            sample_in_history,
                            queue_s,
                            filled,
                            now,
                        },
                        ceiling,
                        pace,
                    )
                } else {
                    allowance.note(room, hi, pace)
                };
                let kbps = allowance.told_kbps() as f64;
                drop(st);
                for told in sharing.into_iter().chain(told) {
                    pipeline.set_link_rate(told);
                }
                kbps
            };
            // The budget runs to the room the allowance keeps its margin under: held to the
            // allowance itself, a cleanup's frames, a few percent past their rate, kept it full, and
            // each one it dropped started the cleanup over. It holds the stream as the steer says
            // (`CongestionSteer::holds_to_target`), and otherwise keeps account of it alone.
            self.engine.set_video_budget(
                &did,
                Some(target.max(allowance / LinkAllowance::SHARE) * 1000.0),
                hold,
                pipeline.framerate(),
            );
            for peer in &bucket.peers {
                peer.set_frame_floor(
                    (allowance * 1000.0 / 8.0 * CLEANUP_FRAME_S * CLEANUP_FRAME_OVERHEAD) as usize,
                );
            }
            // Under a queue-measured cut repairs take at most half the rate steered to, so a path
            // that loses because it is full is sent at most half again what it was asked to carry;
            // where loss alone cut the target they are not bound, since the repairs a random loss
            // asks for crowd nothing and the goodput they carry holds the target up.
            for (_, peer) in padded.get(&did).map_or(&[][..], Vec::as_slice) {
                peer.set_repair_budget(queued.then_some(target * 1000.0), Some(goodput));
            }
            // A cut target over a still screen pads its stream to test the path. A trickle's
            // window reads no queue (too few feedback packets): padding starts on it, and the queue
            // the padded windows measure stops it.
            // A display whose bridge dropped most of the tick's frames for the budget is not a
            // still screen, however little it sent. Nor is one padded while a peer's pacer paces
            // under the target: the padding would leave at the pace and test nothing of the path.
            // A pace bound to the path follows the target a tick behind it.
            let paced_at = if bound.is_some() {
                current.min(target)
            } else {
                target
            };
            let paced_under = least_pace.is_some_and(|pace| pace < paced_at * 1000.0);
            let content =
                (!crowded && !paced_under).then(|| (bucket.sent_bps - bucket.padding_bps).max(0.0));
            // A capped CRF display's peak a cut has shown its path is padded again only once
            // content has filled it, and its page keeps only such a peak.
            let settled = capped && {
                let mut st = self.st.lock();
                if target < current.round() {
                    st.peak_settled.insert(did.clone());
                } else if bucket.sent_bps - bucket.padding_bps
                    >= current * 1000.0 * CongestionSteer::APP_LIMITED
                {
                    st.peak_settled.remove(&did);
                }
                st.peak_settled.contains(&did)
            };
            let (pad, train, widened) = if settled {
                (0.0, None, false)
            } else {
                self.probe_rate(&did, target, ceiling, content, queue_s.unwrap_or(0.0), now)
            };
            // The step up a sound reading allows goes with it: a tick later the page would have
            // waited a second more for a path that is back.
            let target = if widened && !capped {
                let stepped = self.st.lock().congestion.get(&did).map_or(target, |steer| {
                    steer.step_to_reading(target, ceiling).round()
                });
                for peer in &bucket.peers {
                    peer.set_pace_bound(None);
                    peer.set_steered_bps(Some((stepped * 1000.0) as u64));
                }
                stepped
            } else {
                target
            };
            self.pad_display(
                &did,
                padded.get(&did).map_or(&[][..], Vec::as_slice),
                pad,
                now + 2.0 * CONGESTION_TICK.as_secs_f64(),
            );
            if let Some((_, peer)) = padded.get(&did).and_then(|peers| peers.first()) {
                if widened {
                    peer.path_widened();
                }
                if let Some(run) = train {
                    peer.ask_path(run);
                }
            }
            let held = if capped && !settled {
                None
            } else {
                self.st
                    .lock()
                    .rate_holds
                    .entry(did.clone())
                    .or_default()
                    .note(target, now)
            };
            if let Some(held) = held {
                self.engine.send_cc_rate(&did, held);
            }
            // In whole kbps: a capped CRF display's probe can hold the target at its current
            // rate, fraction and all, which is no change to log or apply.
            if target.round() != current.round() {
                let why = if restored {
                    "the queue gone after a stall: the rate before it".to_string()
                } else {
                    format!(
                        "goodput {:.1} kbps, loss {:.1}%, queue {:.0} ms",
                        goodput / 1e3,
                        bucket.worst_loss * 100.0,
                        bucket.queue_ms.unwrap_or(0.0)
                    )
                };
                let line = format!(
                    "Congestion control[{did}]: video bitrate {current:.0} -> {target:.0} kbps ({why})"
                );
                if target < current || restored {
                    info!(target: "webrtc", "{line}");
                } else {
                    debug!(target: "webrtc", "{line}");
                }
                pipeline.set_video_bitrate(target).await;
            }
        }
        // A display that sent nothing this tick drained no feedback: an idle screen, which a cut
        // target pads from (its path idle, no queue to read) as it pads a trickle.
        let idle: Vec<String> = self
            .st
            .lock()
            .congestion
            .keys()
            .filter(|d| !ticked.contains(d))
            .cloned()
            .collect();
        for did in idle {
            let Some(pipeline) = self.pipeline(&did) else {
                continue;
            };
            if !self.steers(&did, cc_on) {
                continue;
            }
            let ceiling = self.rate_ceiling(&did, cc_on, lo, hi);
            let ceiling = if pipeline.rc_mode() == "cbr" {
                ceiling
            } else {
                self.peak_ceiling(&did, pipeline.as_ref(), ceiling)
            };
            let now = clock::monotonic();
            let target = pipeline.video_bitrate();
            // No tick read these peers' paces, and a pace under the target pads nothing here
            // either.
            let mut paced_under = false;
            for (_, peer) in padded.get(&did).map_or(&[][..], Vec::as_slice) {
                paced_under |= peer
                    .pace()
                    .await
                    .is_some_and(|pace| (pace as f64) < target * 1000.0);
            }
            let content = (!paced_under).then_some(0.0);
            let (pad, train, widened) = if self.st.lock().peak_settled.contains(&did) {
                (0.0, None, false)
            } else {
                self.probe_rate(&did, target, ceiling, content, 0.0, now)
            };
            self.pad_display(
                &did,
                padded.get(&did).map_or(&[][..], Vec::as_slice),
                pad,
                now + 2.0 * CONGESTION_TICK.as_secs_f64(),
            );
            if let Some((_, peer)) = padded.get(&did).and_then(|peers| peers.first()) {
                if widened {
                    peer.path_widened();
                }
                if let Some(run) = train {
                    peer.ask_path(run);
                }
            }
        }
    }

    /// Whether congestion control (`cc_on`) steers a display: a CBR one, and a CRF one unless its
    /// capture says its encoder reads no peak (`stats::takes_peak`), which leaves it to its rate
    /// factor at the bitrate its client chose, as without congestion control.
    pub(crate) fn steers(&self, display: &str, cc_on: bool) -> bool {
        let Some(pipeline) = self.pipeline(display) else {
            return cc_on;
        };
        cc_on
            && (pipeline.rc_mode() == "cbr"
                || crate::stats::takes_peak(
                    pipeline.stream_watch().and_then(|w| w.info()).as_ref(),
                ) != Some(false))
    }

    /// A display's ceiling in kbps (`DisplayState::rate_ceiling`, where `steered`), within the
    /// configured range `lo`-`hi`; the range's high end for a display not yet known.
    fn rate_ceiling(&self, display: &str, steered: bool, lo: f64, hi: f64) -> f64 {
        self.st
            .lock()
            .displays
            .get(display)
            .map_or(hi, |d| d.rate_ceiling(steered, hi))
            .clamp(lo, hi)
    }

    /// The ceiling of a capped CRF display's peak (`ws::steer::peak_ceiling_kbps`, from the
    /// largest frame its capture has coded), within `ceiling` and never under the peak in
    /// force.
    fn peak_ceiling(&self, display: &str, pipeline: &dyn MediaPipeline, ceiling: f64) -> f64 {
        let largest = self.engine.video_largest_frame(display).unwrap_or(0);
        peak_ceiling_kbps(largest as u64, pipeline.framerate(), ceiling)
            .max(pipeline.video_bitrate().min(ceiling))
    }

    /// The padding a display's `PathProbe` asks for after a tick that set `target` under `ceiling`
    /// (kbps), the stream itself having sent `content_bps` over a queue of `queue_s`; none while
    /// its steer holds the padding back (`probe_held`). With it, the run of trains that
    /// asks a path it does not pad whether it widened (`ws::trains`), and whether the last one read
    /// soundly that it did.
    fn probe_rate(
        &self,
        display: &str,
        target: f64,
        ceiling: f64,
        content_bps: Option<f64>,
        queue_s: f64,
        now: f64,
    ) -> (f64, Option<TrainRun>, bool) {
        let mut guard = self.st.lock();
        let st = &mut *guard;
        let (held, holding) = st.congestion.get(display).map_or((false, false), |s| {
            (probe_held(s, target, now), now < s.hold_until)
        });
        let probe = st.path_probes.entry(display.to_string()).or_default();
        if held
            && !holding
            && !probe.quiet(now)
            && queue_s <= 0.0
            && target < ceiling
            && content_bps.is_some_and(|c| c < target * 1_000.0 * CongestionSteer::APP_LIMITED)
        {
            debug!(target: "webrtc", "Congestion control[{display}]: no padding at {target:.0} kbps, the capacity's");
        }
        let pad = probe.rate_bps(target, ceiling, content_bps, Some(queue_s), held, now);
        if st.owed_rates.get(display).is_some_and(OwedRate::asked) {
            return (pad, None, false);
        }
        let asked = st.congestion.get_mut(display).map(|steer| {
            let trains = st.path_trains.entry(display.to_string()).or_default();
            let tick = TrainTick {
                target_kbps: target,
                ceiling_kbps: ceiling,
                content_bps,
                queue_s,
                padded: pad > 0.0,
                back_s: 0.0,
                arrivals: true,
                least: TRAIN_LEAST,
                most: TRAIN_MOST,
                now,
            };
            ask_trains(steer, trains, probe, tick)
        });
        let (train, widened) = asked.unwrap_or_default();
        (pad, train, widened)
    }

    /// Lower or restore a display's capture rate from what its bridge dropped for the budget this
    /// tick (`shed_step`), leaving the configured rate as it is; whether the bridge dropped most of
    /// the tick's frames for the budget.
    fn shed_frames(
        &self,
        display: &str,
        pipeline: &dyn MediaPipeline,
        target: f64,
        ceiling: f64,
        queued: bool,
    ) -> bool {
        let Some(counts) = self.engine.video_budget_counts(display) else {
            return false;
        };
        let configured = pipeline.framerate();
        let (crowded, change, over, total) = {
            let mut st = self.st.lock();
            let before = st
                .budget_counts
                .insert(display.to_string(), counts)
                .unwrap_or(counts);
            let (over, passed) = counted_since(before, counts);
            let shed = st.shed_fps.get(display).copied();
            let (crowded, change) =
                shed_step(configured, shed, over, passed, queued, target, ceiling);
            if let Some(fps) = change {
                match fps {
                    Some(fps) => st.shed_fps.insert(display.to_string(), fps),
                    None => st.shed_fps.remove(display),
                };
            }
            (crowded, change, over, over + passed)
        };
        if let Some(fps) = change {
            pipeline.shed_framerate(fps);
            match fps {
                Some(fps) => {
                    info!(target: "webrtc", "Congestion control[{display}]: capture at {fps:.1} fps ({over} of {total} frames over the {target:.0} kbps budget)")
                }
                None => {
                    info!(target: "webrtc", "Congestion control[{display}]: capture at the configured {configured} fps again")
                }
            }
        }
        crowded
    }

    /// Pad a display's `peers` at `bps` until `until`, each through its own pacer, or stop padding
    /// where `bps` is 0 or no peer is left; a peer dropped from the list stops at once.
    pub(crate) fn pad_display(
        &self,
        display: &str,
        peers: &[(String, Peer)],
        bps: f64,
        until: f64,
    ) {
        let padding = bps > 0.0 && !peers.is_empty();
        let was = self.st.lock().padded.remove(display).unwrap_or_default();
        if padding != !was.is_empty() {
            if padding {
                debug!(target: "webrtc", "Congestion control[{display}]: probing the path at {:.0} kbps of padding (a still screen under a cut target)", bps / 1000.0);
            } else {
                debug!(target: "webrtc", "Congestion control[{display}]: probe ended");
            }
        }
        for (id, peer) in &was {
            if !padding || !peers.iter().any(|(p, _)| p == id) {
                peer.set_padding(0.0, 0.0);
            }
        }
        if padding {
            for (_, peer) in peers {
                peer.set_padding(bps, until);
            }
            self.st
                .lock()
                .padded
                .insert(display.to_string(), peers.to_vec());
        }
    }

    /// Drop what a display's congestion control learned about the path of the page it served, for
    /// a page taking it over, and stop its padding. The steered rate stays as the starting point.
    pub(crate) fn forget_path(&self, display: &str) {
        {
            let mut st = self.st.lock();
            st.congestion.remove(display);
            st.link_allowances.remove(display);
            st.path_probes.remove(display);
            st.path_trains.remove(display);
            st.owed_rates.remove(display);
            st.peak_settled.remove(display);
        }
        self.pad_display(display, &[], 0.0, 0.0);
    }
}

/// Take a tick that set `target` (kbps) into the rate `owed`, the path having delivered `read_kbps`
/// over `queue_s`: `before` is the steer and its target before it where it read a queue.
fn note_owed(
    owed: &mut OwedRate,
    before: Option<Before>,
    target: f64,
    queue_s: Option<f64>,
    read_kbps: f64,
    now: f64,
) {
    if queue_s.is_some_and(|q| q <= 0.0) {
        owed.clean(read_kbps);
    }
    owed.reached(target);
    if let Some(before) = before.filter(|before| target < before.kbps.round()) {
        owed.cut(before, read_kbps, false, now);
    }
}

/// The run of trains that asks a path whether it widened, and whether the last one read soundly
/// that it did. The wait of a probe that met a queue (`PathProbe`) ends with that reading: a still
/// screen's target climbs on padding alone, and stood for up to 24 s on a path that was back.
fn ask_trains(
    steer: &mut CongestionSteer,
    trains: &mut PathTrains,
    probe: &mut PathProbe,
    tick: TrainTick,
) -> (Option<TrainRun>, bool) {
    let now = tick.now;
    let (run, read) = trains.tick(steer, tick);
    let widened = read == Some(true);
    if widened {
        probe.carried(now);
    }
    (run, widened)
}

/// Whether `steer`, having set `target` (kbps), holds a still screen's padding back: while it
/// holds its target, and while it holds the padding at a fresh capacity
/// (`CongestionSteer::holds_padding`).
fn probe_held(steer: &CongestionSteer, target: f64, now: f64) -> bool {
    now < steer.hold_until || steer.holds_padding(target, now)
}

#[cfg(test)]
mod shed_tests {
    use super::*;

    #[test]
    fn a_bridge_started_anew_is_counted_from_nothing() {
        assert_eq!(counted_since((3, 100), (5, 160)), (2, 60));
        assert_eq!(counted_since((3, 100), (0, 40)), (0, 40));
        assert_eq!(counted_since((0, 100), (2, 40)), (2, 40));
    }

    #[test]
    fn an_early_queue_reads_what_the_lag_hid() {
        // 0.24 s read while 8 Mbit/s met 0.88: the queue was full by the cut.
        assert_eq!(early_queue_s(0.24, 8000.0, 880_000.0), EARLY_QUEUE_MAX_S);
        // A stream the path carried grows no queue meanwhile.
        assert!((early_queue_s(0.2, 1000.0, 1_000_000.0) - 0.2).abs() < 1e-9);
        assert!((early_queue_s(0.2, 1500.0, 1_000_000.0) - 0.3).abs() < 1e-9);
        assert_eq!(early_queue_s(0.2, 8000.0, 0.0), EARLY_QUEUE_MAX_S);
    }

    #[test]
    fn a_still_screen_is_padded_toward_the_capacity_and_not_at_it() {
        let mut steer = CongestionSteer::default();
        steer.capacity_kbps = Some(4500.0);
        assert!(!probe_held(&steer, 3500.0, 10.0), "under the capacity");
        assert!(probe_held(&steer, 4100.0, 10.0), "within NEAR of it");
        assert!(probe_held(&steer, 4500.0, 10.0), "at it");
        assert!(
            !probe_held(&CongestionSteer::default(), 4500.0, 10.0),
            "no capacity read: the start's climb is padded"
        );
        let mut held = CongestionSteer::default();
        held.hold_until = 11.0;
        assert!(probe_held(&held, 3500.0, 10.0), "a hold");
    }

    const CEILING: f64 = 8000.0;
    const _: () = assert!(FPS_KEEP_SHARE < FPS_SHED_SHARE && FPS_RISE > 1.0);

    /// A display at 60 fps whose ticks run `shed_step` the way `shed_frames` does: the rate shed
    /// to now, and every change it made (`None` back at the configured rate).
    #[derive(Default)]
    struct Display {
        shed: Option<f64>,
        rates: Vec<Option<f64>>,
    }

    impl Display {
        fn tick_at(&mut self, over: u64, passed: u64, target: f64, queued: bool) -> Option<f64> {
            let (_, change) = shed_step(60.0, self.shed, over, passed, queued, target, CEILING);
            if let Some(fps) = change {
                self.shed = fps;
                self.rates.push(fps);
            }
            self.shed
        }

        fn tick(&mut self, over: u64, passed: u64) -> Option<f64> {
            self.tick_at(over, passed, 1000.0, true)
        }
    }

    #[test]
    fn a_crowded_display_sheds_its_capture_rate_and_climbs_back() {
        let mut d = Display::default();
        assert!(
            d.tick_at(56, 4, 1000.0, false).is_none()
                && d.tick_at(56, 4, 1000.0, false).is_none()
                && d.rates.is_empty(),
            "a target cut by loss alone sheds nothing, whatever the bridge drops"
        );
        let shed = d.tick(50, 10);
        assert_eq!(
            shed,
            Some(10.0),
            "one cut by a queue the path showed sheds to the share let through"
        );
        assert_eq!(d.rates, [Some(10.0)]);
        assert_eq!(d.tick(6, 4), Some(4.0), "again at the shed rate");
        assert_eq!(d.tick(9, 1), Some(FPS_FLOOR), "to FPS_FLOOR at least");
        assert_eq!(
            d.tick(0, 2),
            Some(FPS_FLOOR * FPS_RISE),
            "a tick that dropped nothing climbs FPS_RISE"
        );
        let before = d.tick(0, 0);
        assert_eq!(
            before,
            Some(FPS_FLOOR * FPS_RISE * FPS_RISE),
            "so does a still tick"
        );
        assert_eq!(
            d.tick(1, 10),
            before.map(|b| b * FPS_RISE),
            "and one that dropped FPS_KEEP_SHARE or less"
        );
        let held = d.rates.len();
        d.tick(3, 7);
        assert_eq!(
            d.rates.len(),
            held,
            "one that dropped more, short of FPS_SHED_SHARE, holds"
        );
        d.tick_at(8, 2, 1000.0, false);
        assert_eq!(
            d.rates.len(),
            held,
            "a shed rate climbs back once the cut is loss alone, and sheds no further"
        );
        while d.tick(0, 10).is_some() {}
        assert_eq!(
            d.rates.last(),
            Some(&None),
            "climbing past the configured rate restores it"
        );

        let mut d = Display::default();
        d.tick(50, 10);
        assert_eq!(d.rates, [Some(10.0)]);
        d.tick_at(10, 0, CEILING, true);
        assert_eq!(
            d.rates.last(),
            Some(&None),
            "a target back at its ceiling restores the configured rate whatever the bridge dropped"
        );
        d.tick_at(50, 10, CEILING, true);
        assert_eq!(
            d.rates,
            [Some(10.0), None],
            "and a tick at the ceiling never sheds"
        );
        d.tick(FPS_MIN_FRAMES - 1, 0);
        assert_eq!(
            d.rates,
            [Some(10.0), None],
            "nor one of fewer than FPS_MIN_FRAMES frames"
        );
    }

    #[test]
    fn audio_is_read_from_the_octets_its_sender_sent() {
        assert_eq!(
            audio_rate(None, 50_000, 10.0),
            0.0,
            "a first tick reads no audio rate"
        );
        let rate = audio_rate(Some((0, 9.0)), 50_000, 10.0);
        assert!(
            399_000.0 < rate && rate <= 400_100.0,
            "the next reads the octets sent over the time between them: {rate}"
        );
    }

    #[test]
    fn a_display_whose_bridge_dropped_most_frames_is_crowded() {
        let crowded =
            |over, passed, queued| shed_step(60.0, None, over, passed, queued, 1000.0, CEILING).0;
        assert!(
            crowded(50, 10, false) && crowded(50, 10, true),
            "whatever cut the target"
        );
        assert!(
            !crowded(5, 5, false) && !crowded(FPS_MIN_FRAMES - 1, 0, false),
            "one that dropped half or fewer, or of too few frames, is not"
        );
    }
}

/// A sharp page that stands still under a target of 40 Mbit/s, on a path cut to 20 behind a buffer
/// of 64 kB: the steer, the padding, the trains, and the pacer, tick by tick as the service
/// runs them.
#[cfg(test)]
mod still_page_tests {
    use super::*;
    use crate::ws::steer::SteerTick;
    use crate::ws::trains::TrainStep;
    use selkies_rtc::rtp::pacer::{Class, Pacer, Verdict};

    const CEILING: f64 = 40_000.0;
    const NARROW: f64 = 20_000.0;
    /// What arrived of the stream at the cut.
    const DELIVERED: f64 = 18_100.0;
    const BUFFER: f64 = 64_000.0;
    const PACKET: usize = 1200;

    struct Page {
        steer: CongestionSteer,
        probe: PathProbe,
        trains: PathTrains,
        pacer: Pacer,
        target: f64,
        padding: f64,
        now: f64,
        /// The most the display asked of the path: its target, and what it padded.
        most: f64,
        padded_past: f64,
    }

    impl Page {
        /// The page after two ticks that lost a third of what a target of 22.5 Mbit/s sent.
        fn cut() -> Self {
            let mut page = Page {
                steer: CongestionSteer::default(),
                probe: PathProbe::default(),
                trains: PathTrains::default(),
                pacer: Pacer::new((CEILING * 1000.0) as u64, 0.0),
                target: 22_500.0,
                padding: 0.0,
                now: 0.0,
                most: 0.0,
                padded_past: 0.0,
            };
            for _ in 0..2 {
                page.now += 1.0;
                page.steer(DELIVERED * 1000.0, 0.36, 28_000_000.0, false);
            }
            page
        }

        fn steer(&mut self, goodput_bps: f64, loss: f64, offered_bps: f64, probed: bool) {
            let target = self.steer.target(SteerTick {
                current: self.target,
                ceiling: CEILING,
                floor: 100.0,
                goodput_bps,
                loss,
                now: self.now,
                queue_s: Some(0.0),
                offered_bps: Some(offered_bps),
                acked_offered_bps: None,
                capacity_bps: None,
                probed,
                pacer_dropped: false,
                pace_bps: Some(self.pacer.pace_bps() as f64),
                standing_s: Some(0.0),
            });
            self.set(target.round());
        }

        fn set(&mut self, target: f64) {
            self.target = target;
            let bound = self.steer.pace_bound_kbps(self.now);
            self.pacer
                .set_steered_bps(Some((target * 1000.0) as u64), self.now);
            self.pacer
                .set_pace_bound(bound.map(|kbps| (kbps * 1000.0) as u64), self.now);
        }

        /// One tick on a path of `path` kbps.
        fn tick(&mut self, path: f64) {
            self.now += 1.0;
            let sent = 250_000.0 + self.padding;
            let carried = sent.min(path * 1000.0);
            let probed = self.padding > 0.0;
            self.steer(carried, 1.0 - carried / sent, sent, probed);
            self.ask(path, 250_000.0);
            self.most = self.most.max(self.target);
            self.padded_past = self.padded_past.max(sent - path * 1000.0);
        }

        /// One tick of a page that sends nothing: with no feedback the steer reads none.
        fn idle(&mut self, path: f64) {
            self.now += 1.0;
            self.ask(path, 0.0);
        }

        /// The padding and the trains that ask a path of `path` kbps beside `content_bps`.
        fn ask(&mut self, path: f64, content_bps: f64) {
            let held = probe_held(&self.steer, self.target, self.now);
            self.padding = self.probe.rate_bps(
                self.target,
                CEILING,
                Some(content_bps),
                Some(0.0),
                held,
                self.now,
            );
            let (run, widened) = ask_trains(
                &mut self.steer,
                &mut self.trains,
                &mut self.probe,
                TrainTick {
                    target_kbps: self.target,
                    ceiling_kbps: CEILING,
                    content_bps: Some(content_bps),
                    queue_s: 0.0,
                    padded: self.padding > 0.0,
                    back_s: 0.0,
                    arrivals: true,
                    least: TRAIN_LEAST,
                    most: TRAIN_MOST,
                    now: self.now,
                },
            );
            if widened {
                let step = self.steer.step_to_reading(self.target, CEILING);
                self.set(step.round());
            }
            if let Some(mut run) = run {
                self.trains.ended = loop {
                    let bytes = run.bytes;
                    if let TrainStep::End(end) = run.arrived(bytes, bytes as f64 / (path * 125.0)) {
                        break Some(end);
                    }
                };
            }
        }

        /// The largest key frame of such a page and two seconds of its cleanup at the target,
        /// through the pacer and the path: whether the pacer overflowed, and what the path lost.
        fn key_frame(&mut self, path: f64) -> (bool, f64) {
            let (mut now, mut overflowed) = (self.now, false);
            let (mut queued, mut lost) = (0.0_f64, 0.0);
            let mut frame = 890_000;
            self.pacer.note_keyframe(frame, false, now);
            for ms in 0..2_500 {
                let mut wire = 0;
                if ms % 16 == 0 && ms < 2_000 {
                    for _ in 0..frame / PACKET {
                        let packet = vec![0u8; PACKET].into();
                        match self.pacer.send(packet, Class::Video, None, now) {
                            Verdict::SendNow => wire += PACKET,
                            Verdict::Queued => {}
                            _ => overflowed = true,
                        }
                    }
                    frame = (self.target * 125.0 * 0.016) as usize;
                }
                let mut out = Vec::new();
                self.pacer.drain(now, &mut out);
                wire += out.iter().map(|o| o.data.len()).sum::<usize>();
                queued = (queued + wire as f64 - path * 0.125).max(0.0);
                lost += (queued - BUFFER).max(0.0);
                queued = queued.min(BUFFER);
                now += 0.001;
            }
            (overflowed, lost)
        }
    }

    /// Three minutes on a path that stays narrow: what the cut read of it ages, and what the
    /// trains read holds the target and the padding under it.
    #[test]
    fn a_path_read_as_narrow_is_not_climbed_past() {
        let mut page = Page::cut();
        page.most = 0.0;
        for _ in 0..180 {
            page.tick(NARROW);
        }
        assert!(page.most <= DELIVERED, "{} kbps", page.most);
        assert!(page.target >= 0.7 * NARROW, "{} kbps", page.target);
        assert!(page.padded_past <= 0.0, "{} bps over", page.padded_past);
    }

    /// The target through a minute of ticks on a path of `path` kbps, from 8 Mbit/s, how often the
    /// path was asked, and how often it gave a rate back: a page of text opens on the second of each four, and beside it another
    /// device's film queues for a tick in each five where `film`. Once a tick's queue is gone the
    /// path is asked for a rate owed, as `settle_owed` does between ticks.
    fn beside_a_film(path: f64, film: bool) -> (Vec<f64>, usize, usize) {
        const TOP: f64 = 8_000.0;
        let (mut steer, mut owed) = (CongestionSteer::default(), OwedRate::default());
        let (mut target, mut targets) = (TOP, Vec::new());
        let (mut asked, mut given_back) = (0, 0);
        for second in 1..=60 {
            let now = f64::from(second);
            let offered = if second % 4 == 1 { target } else { 300.0 };
            let queued = offered > path || (film && second % 5 == 0);
            let before = (steer.clone(), target);
            let read = if queued {
                path.min(offered * 0.6)
            } else {
                offered
            };
            target = steer
                .target(SteerTick {
                    current: target,
                    ceiling: TOP,
                    floor: 100.0,
                    goodput_bps: read * 1_000.0,
                    loss: 0.0,
                    now,
                    queue_s: Some(if queued { 0.15 } else { 0.0 }),
                    offered_bps: Some(offered * 1_000.0),
                    acked_offered_bps: None,
                    capacity_bps: None,
                    probed: false,
                    pacer_dropped: false,
                    pace_bps: None,
                    standing_s: Some(0.0),
                })
                .round();
            let before = queued.then_some(Before {
                steer: before.0,
                kbps: before.1,
                peak_settled: false,
                audio_kbps: 130.0,
            });
            let queue_s = Some(if queued { 0.15 } else { 0.0 });
            note_owed(&mut owed, before, target, queue_s, read, now);
            targets.push(target);
            if let Some(mut run) = owed.ask(target, TRAIN_MOST, now + 0.3) {
                asked += 1;
                let end = loop {
                    let bytes = run.bytes;
                    if let TrainStep::End(end) = run.arrived(bytes, bytes as f64 / (path * 125.0)) {
                        break end;
                    }
                };
                let answer = owed.answer(Some(end), false, &mut steer, target, now + 0.4);
                if let Answer::Carries { kbps, .. } = answer {
                    target = kbps;
                    given_back += 1;
                }
            }
        }
        (targets, asked, given_back)
    }

    #[test]
    fn a_cut_behind_another_devices_film_is_given_back_by_the_next_tick() {
        let (targets, _, given_back) = beside_a_film(50_000.0, true);
        assert!(given_back >= 5, "{given_back} {targets:?}");
        let stays = targets.windows(2).any(|w| w[0].max(w[1]) < 8_000.0);
        assert!(!stays, "{targets:?}");
    }

    #[test]
    fn a_narrow_path_is_asked_ever_less_and_gives_nothing_back() {
        for path in [500.0, 1_000.0, 3_000.0] {
            let (targets, asked, given_back) = beside_a_film(path, false);
            assert!((1..=7).contains(&asked), "{path}: {asked} {targets:?}");
            assert_eq!(given_back, 0, "{path}: {targets:?}");
        }
    }

    /// Whenever the path comes back, the target is at its ceiling within three seconds.
    #[test]
    fn a_path_that_widens_is_found_within_three_seconds() {
        for narrow in 20..50 {
            let mut page = Page::cut();
            for _ in 0..narrow {
                page.tick(NARROW);
            }
            let took = (1..60).find(|_| {
                page.tick(100_000.0);
                page.target >= CEILING
            });
            assert!(took.is_some_and(|s| s <= 3), "{took:?} s after {narrow}");
        }
    }

    /// A page that sends nothing climbs by its padding alone, and a probe that met a queue on the
    /// narrow path has the next one wait. A path the trains read as back ends the wait.
    #[test]
    fn a_probe_waits_no_longer_on_a_path_that_widened() {
        for narrow in 1..10 {
            let mut page = Page::cut();
            for _ in 0..30 {
                page.tick(NARROW);
            }
            page.target = 1_000.0;
            page.probe.ended(page.now);
            for _ in 0..narrow {
                page.idle(1_000.0);
                assert_eq!(page.padding, 0.0, "it waits");
            }
            let took = (1..60).find(|_| {
                page.idle(100_000.0);
                page.padding > 0.0
            });
            assert!(took.is_some_and(|s| s <= 4), "{took:?} s after {narrow}");
        }
    }

    /// A key frame a page asks for at any time, and the cleanup behind it, overflow neither the
    /// pacer nor the path: either would ask for the next one, and blur the page each time.
    #[test]
    fn a_key_frame_on_a_sharp_page_overflows_nothing() {
        let mut page = Page::cut();
        for second in 0..180 {
            page.tick(NARROW);
            if second % 9 == 5 {
                assert_eq!(page.key_frame(NARROW), (false, 0.0), "at {second} s");
                page.now += 3.0;
            }
        }
    }
}
