/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The websockets-transport streaming service ([`WsService`]): the display owner
//! model, the settings a page applies, the per-display captures with their relays and
//! backpressure, the layout pass, and the broadcasts that tell the pages about all of it.
//!
//! `reconfigure_lock` serializes the layout passes and what sets the display's modes between
//! them, the refresh a frame-rate change sets and a lone Wayland display's resize in place (a
//! pass requested during a pass coalesces into one follow-up); `video_capture_lock` serializes
//! per-display capture start and stop underneath it. One capture per display persists for the
//! server's lifetime so a restart keeps the encoder backend warm. A display whose page dropped
//! keeps its entry and its running capture for the reconnect grace, so a reloading page resumes
//! on it instead of paying a pipeline rebuild.
//!
//! A display has one owner, whose size and encoding it streams with. With sharing on, a
//! controller of another tab joins beside the owner: it is streamed as a viewer is (its relay
//! thins frames for its link) while its input is a controller's, and only what its user
//! picks of the stream applies to the display. The owner's page hidden for
//! `hidden_owner_handoff_s`, or gone idle for `idle_owner_handoff_s` while a page of the same
//! credential is used, hands the display over (`hand_display_to`); an owner gone for good
//! promotes the oldest page beside it that holds full control.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use log::{debug, error, info, warn};
use parking_lot::{Mutex, RwLock};
use pixelflux::encoders::Codec;
use pixelflux::sink::{CursorImage, CursorSink, StillUpdate};
use pixelflux::{CaptureSettings, CleanupRoom, CodedFrame, FrameRoom};
use serde_json::{Map, Value as Json, json};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};

use crate::capture::still::StillWindow;
use crate::capture::{FrameBatch, frame_bytes, shared_bytes};
use crate::clipboard::outbound::ClipboardHost;
use crate::core::{PRIMARY_DISPLAY, Role};
use crate::display::capture::{CommonFrames, DisplayCapture as CaptureParams, FIRST_FRAME_WAIT_S};
use crate::display::{
    Layout, Layouts, NO_MONITOR, admit_display, admit_monitor, align_dims_16, captured_monitor,
    clamp_primary_feedback, cursor_size_for_dpi, display_limit, display_refusal,
    displays_without_monitor, extended_layout, format_cursor, no_first_frame, parse_resize_dims,
    populate_capture_settings, realized_line, reconcile_realized_layout, structurally_same,
    wayland_output_id,
};
use crate::files::pacing::TransferPacer;
use crate::http::audit::rfc3339;
use crate::input::authority::{Admission, Sender, admit};
use crate::settings::{
    CODEC_LABELS, STREAM_SETTINGS, WS_MESSAGE_SIZE_HARD_CAP, codec_for_encoder, effective_use_cpu,
    encoder_for_codec, settings, settings_mut,
};
use crate::stats::{StreamWatch, described_size};
use crate::webcam::demand::DemandTransport;
use crate::ws::audio::AudioTargets;
use crate::ws::client::{
    BOUNDED_SEND_SECONDS, Client, ClientId, Frame, Liveness, PathKnown, RoundTrip, SendError,
    broadcast as broadcast_text,
};
use crate::ws::host::{CaptureHandle, DroppedDisplay, Input, KeyFrameCause, WsDeps};
use crate::ws::link::{
    BACKPRESSURE_ALLOWED_DESYNC_MS, BACKPRESSURE_CHECK_INTERVAL_S, DisplayLink, GateEffects,
    PadPermit, SteerOutcome, SteerTarget, TickInput,
};
use crate::ws::protocol::{
    BULK_DRAIN_TIMEOUT_S, ClientSettings, WS_BULK_BACKLOG_BYTES, WS_BULK_BACKLOG_POLL_S, fps_label,
};
use crate::ws::relay::{
    PageHolds, RelayHost, RelayItem, RunEvent, VIDEO_RELAY_BUDGET_MIN_BYTES,
    VIDEO_RELAY_BUDGET_SECONDS, VIDEO_RELAY_LOST_RECOVERY_SECONDS, VideoRelay, cleanup_goes,
};
use crate::ws::state::{
    CaptureInstance, DisplayState, FellBack, Registry, ServerState, json_f64, json_i64, sanitize,
    with_live_stream_settings,
};
use crate::ws::uplink::Gauge;
use crate::ws::{now, unix_now};

/// A place among the session's displays, held for a page until it is seated on its own.
pub(crate) struct DisplayPlace {
    service: Arc<WsService>,
    display_id: String,
}

impl Drop for DisplayPlace {
    fn drop(&mut self) {
        let mut st = self.service.st.lock();
        if let Some(at) = st.arriving.iter().position(|id| *id == self.display_id) {
            st.arriving.swap_remove(at);
        }
    }
}

/// A second display's refusal, sent as `KILL` with this close message.
pub const SECOND_SCREEN_UNAVAILABLE: &str = "Second screen unavailable";
/// A resuming viewer bypasses the `START_VIDEO` throttle but not this floor: each resume
/// forces an IDR, so rapid STOP/START must not be able to spam key frames.
pub const VIEWER_RESUME_MIN_INTERVAL_S: f64 = 1.0;
/// A second connection from one address this soon is closed 4029.
pub const RECONNECT_DEBOUNCE_MS: f64 = 500.0;
/// How many pages of one address that tried their session first pass the debounce in this many
/// seconds, beside one for each it has connected.
pub const RETURNS_FREE: usize = 4;
pub const RETURNS_WINDOW_S: f64 = 60.0;
/// The reconnect debounce's tables are bounded.
pub const MAX_RECENT_CLIENTS: usize = 1000;
/// How long no frame was acked for a picture to count as standing, in the figures a page is sent.
const STATS_REST_S: f64 = 1.5;
/// How long after one `LOST_FRAME` reaches a display's encoder the display takes the next.
const LOST_FRAME_FLOOR_S: f64 = 0.005;
/// Whether a software session waits for a path to have room before it reads the screen
/// (`WsService::frame_room`). It does not: on a path that loses 3 % of its segments a quiet
/// screen's small frames wait as well, and the picture stands still for up to 3 s.
const FRAMES_WAIT: bool = false;
/// How long after one repair of a kind a page that does not own its display may ask another.
const REPAIR_FLOOR_S: f64 = 1.0;
/// How long an x264 session that took its own depth for its page's paced path waits with the
/// path on time before it keeps one reference again; doubled at each return, and past the
/// most the depth stays, so a path that narrows again and again settles deep.
pub const PACED_DEPTH_HOLD_S: f64 = 10.0;
pub const PACED_DEPTH_HOLD_MAX_S: f64 = 80.0;
/// After how many captures in a row that came to software a resize asks for a hardware encoder
/// only once in `HARDWARE_AGAIN_S`.
const HARDWARE_REFUSALS: u32 = 3;
pub const HARDWARE_AGAIN_S: f64 = 60.0;

/// The periods the suites shorten; the defaults are the module's.
#[derive(Clone, Copy, Debug)]
pub struct Timings {
    pub reconnect_grace_s: f64,
    pub hidden_owner_handoff_s: f64,
    pub idle_owner_handoff_s: f64,
    pub backpressure_check_s: f64,
    pub liveness: Liveness,
}

impl Default for Timings {
    fn default() -> Self {
        Timings {
            reconnect_grace_s: 3.0,
            hidden_owner_handoff_s: 1.0,
            idle_owner_handoff_s: 3.0,
            backpressure_check_s: BACKPRESSURE_CHECK_INTERVAL_S,
            liveness: Liveness::default(),
        }
    }
}

/// The native reference depth and software routing required by the encoder actually running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EncoderPolicy {
    reference_frames: u32,
    software: bool,
}

/// Removes a client's stream-send registration on completion, timeout, or task cancellation.
struct StreamSendGuard<'a> {
    reg: &'a Mutex<Registry>,
    client: ClientId,
}

impl Drop for StreamSendGuard<'_> {
    fn drop(&mut self) {
        self.reg.lock().stats_sending.remove(&self.client);
    }
}

/// The WebSockets data plane; see the module docs. Hold it in the `Arc` `new` returns.
pub struct WsService {
    pub(crate) deps: WsDeps,
    input: RwLock<Option<Arc<dyn Input>>>,
    pub(crate) timings: Timings,
    me: Weak<WsService>,
    pub(crate) reg: Mutex<Registry>,
    pub(crate) st: Mutex<ServerState>,
    pub(crate) reconfigure_lock: tokio::sync::Mutex<()>,
    /// Held while a host's monitors are arranged for the pages or put back.
    host_turn: tokio::sync::Mutex<()>,
    reconfigure_pending: AtomicBool,
    /// Whether the pages' pick of the audio's coding is followed
    /// ([`WsService::follow_codec_picks`]).
    codec_picks_followed: AtomicBool,
    /// Whether non-viewer clients sending `START_VIDEO` without `SETTINGS` claim `primary` as its
    /// link owner so congestion control, RTT sounding, and backpressure run for embedded apps
    /// ([`WsService::set_app_managed_primary`]).
    app_managed_primary: AtomicBool,
    video_capture_lock: tokio::sync::Mutex<()>,
    settings_received: watch::Sender<bool>,
    runtime: Handle,
    audio_fanout: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_called: AtomicBool,
}

/// A number as a whole kbps for pixelflux.
fn kbps_i32(kbps: f64) -> i32 {
    kbps.round().clamp(0.0, f64::from(i32::MAX)) as i32
}

impl WsService {
    /// A service over `deps` with the default periods; call inside the tokio runtime, with
    /// the settings installed.
    pub fn new(deps: WsDeps) -> Arc<WsService> {
        Self::with_timings(deps, Timings::default())
    }

    /// A service with its periods given.
    pub fn with_timings(deps: WsDeps, timings: Timings) -> Arc<WsService> {
        let (settings_received, _) = watch::channel(false);
        let mut st = ServerState::new();
        if let Some(packet) = deps.audio.fixed_packet_ms() {
            st.seeds.audio_codec = "opus".into();
            st.seeds.audio_frame_duration_ms = packet;
        }
        Arc::new_cyclic(|me| WsService {
            deps,
            input: RwLock::new(None),
            timings,
            me: me.clone(),
            reg: Mutex::new(Registry::default()),
            st: Mutex::new(st),
            reconfigure_lock: tokio::sync::Mutex::new(()),
            host_turn: tokio::sync::Mutex::new(()),
            reconfigure_pending: AtomicBool::new(false),
            codec_picks_followed: AtomicBool::new(true),
            app_managed_primary: AtomicBool::new(false),
            video_capture_lock: tokio::sync::Mutex::new(()),
            settings_received,
            runtime: Handle::current(),
            audio_fanout: Mutex::new(None),
            shutdown_called: AtomicBool::new(false),
        })
    }

    /// Make the service ready to serve again after a `shutdown`, as a mode switch back needs.
    pub fn begin(&self) {
        self.shutdown_called.store(false, Ordering::Relaxed);
        self.deps.places.resume();
    }

    /// Whether the service went down, or is about to, and was not begun again.
    pub(crate) fn stopping(&self) -> bool {
        self.shutdown_called.load(Ordering::Relaxed)
    }

    /// Attach the input stack, which is built over this service (`InputHost`).
    pub fn attach_input(&self, input: Arc<dyn Input>) {
        *self.input.write() = Some(input);
    }

    /// Enable or disable application-managed primary ownership for embedded hosts whose clients
    /// open with `START_VIDEO` and `CLIENT_FRAME_ACK` without sending desktop `SETTINGS`.
    ///
    /// When enabled, the first non-viewer client to send `START_VIDEO` while `primary` has no live
    /// owner claims `primary` with a `DisplayState` seeded from the server settings and a
    /// `DisplayLink` so RTT floor seeding, path sounding, congestion steering, backpressure
    /// gating, and `START_AUDIO` all run normally. Additional clients join as shared viewers
    /// without rebuilding the capture.
    pub fn set_app_managed_primary(&self, enabled: bool) {
        self.app_managed_primary.store(enabled, Ordering::Release);
    }

    pub(crate) fn app_managed_primary(&self) -> bool {
        self.app_managed_primary.load(Ordering::Acquire)
    }

    pub(crate) fn mark_settings_received(&self) {
        self.settings_received.send_replace(true);
    }

    pub(crate) fn input(&self) -> Option<Arc<dyn Input>> {
        self.input.read().clone()
    }

    pub(crate) fn arc(&self) -> Arc<WsService> {
        self.me
            .upgrade()
            .expect("the service lives in the Arc new returned")
    }

    pub(crate) fn next_client_id(&self) -> ClientId {
        crate::gamepad::next_conn_id()
    }

    pub(crate) fn is_wayland() -> bool {
        settings().wayland().on
    }

    // ---- the registry's questions ---------------------------------------------------------

    pub(crate) fn client(&self, id: ClientId) -> Option<Arc<Client>> {
        self.reg.lock().clients.get(&id).cloned()
    }

    pub(crate) fn clients(&self) -> Vec<Arc<Client>> {
        self.reg.lock().snapshot()
    }

    /// Take dead sockets out of the registry: their handlers clean up behind it.
    pub(crate) fn discard(&self, dropped: &[ClientId]) {
        if !dropped.is_empty() {
            let mut reg = self.reg.lock();
            for id in dropped {
                reg.clients.remove(id);
            }
        }
    }

    pub(crate) fn link(&self, display_id: &str) -> Option<Arc<Mutex<DisplayLink>>> {
        self.reg.lock().links.get(display_id).cloned()
    }

    /// Give the link of the display `client` owns the round trip of its socket's opening ping for
    /// its floor: as the page takes the display, or as the pong comes behind that, its ping still
    /// written before any video. A display that waited for it and is not steered yet goes to the
    /// rate its page kept.
    pub(crate) fn seed_floor(&self, client: &Client) {
        let Some(rtt_ms) = client.opening_rtt_ms() else {
            return;
        };
        let owned = {
            let reg = self.reg.lock();
            let mut owned = reg.owners.iter().filter(|(_, owner)| **owner == client.id);
            owned.find_map(|(id, _)| Some((id.clone(), reg.links.get(id)?.clone())))
        };
        let Some((display_id, link)) = owned else {
            return;
        };
        let kept = link.lock().seed_floor(rtt_ms, now());
        debug!(target: "ws", "Path of {} answered its opening ping in {rtt_ms:.1} ms: the round trip floor of '{display_id}'.", client.remote);
        if let Some(kbps) = kept {
            self.start_at_kept(&display_id, kbps);
        }
    }

    /// Hold the encoder of `display_id` to `kbps`, which its link took of the rate its page kept.
    pub(crate) fn start_at_kept(&self, display_id: &str, kbps: f64) {
        info!(target: "ws", "Congestion control[{display_id}]: starting at {kbps:.0} kbps, from the rate its page last held");
        self.retarget_capture(display_id);
    }

    /// The display's capture, running or starting: pixelflux takes rate, tunable and key-frame
    /// requests while a capture starts.
    pub(crate) fn capture_of(&self, display_id: &str) -> Option<Arc<dyn CaptureHandle>> {
        self.reg.lock().captures.get(display_id).cloned()
    }

    /// Whether `client` holds input authority: a page of the mk token while one is named
    /// ([`Self::has_mk_token`]), else any controller.
    pub(crate) fn holds_input(&self, client: &Client) -> bool {
        match self.deps.tokens.active_mk_token() {
            Some(_) => self.has_mk_token(client),
            None => !client.is_viewer(),
        }
    }

    /// Whether the active mk token is `client`'s to type with: its own token, unless the limit of
    /// controllers leaves it to another page ([`crate::places::Places::may_type`]).
    fn has_mk_token(&self, client: &Client) -> bool {
        let mk = self.deps.tokens.active_mk_token();
        mk.is_some_and(|mk| client.token().as_deref() == Some(mk.as_str()))
            && (!client.is_viewer() || self.deps.places.may_type(&client.id.to_string()))
    }

    /// Whether a page holds a display's full permissions: a controller that may drive keyboard
    /// and mouse, not a viewer, which only watches, nor a gamepad player.
    pub(crate) fn holds_full_control(&self, client: &Client) -> bool {
        !client.is_viewer() && self.holds_input(client)
    }

    /// The `MK_ACCESS` verdict a tokened client is told: input authority, with a viewer also
    /// held to `enable_collab`, so a read-only viewer attaches no input context the gate drops.
    pub(crate) fn mk_access_verdict(&self, client: &Client) -> bool {
        if client.is_viewer() && !settings().enable_collab().on {
            return false;
        }
        self.holds_input(client)
    }

    /// What the input gates read about a client: its role, its tokens' standing in the live
    /// table, the gamepad slot it is held to (its token's under a master token, else the slot it
    /// claimed), and whether it shares a display it does not own.
    pub(crate) fn input_sender(&self, client: &Client) -> Sender {
        let perms = client.perms();
        let tokens = &self.deps.tokens;
        let slot = if tokens.is_secure() {
            perms
                .token
                .as_deref()
                .and_then(|t| tokens.lookup(t))
                .map_or(Json::Null, |e| e.slot)
        } else {
            perms.slot.clone()
        };
        Sender {
            role: Some(if perms.is_viewer() {
                Role::Viewer
            } else {
                Role::Controller
            }),
            holds_mk_token: self.has_mk_token(client),
            input_authorized: self.holds_input(client),
            slot: Some(slot).filter(|s| !s.is_null()),
            co_controller: self.reg.lock().is_beside(client.id),
        }
    }

    /// The input authority's verdict on one message from `client`.
    pub(crate) fn admit_input(&self, msg: &str, client: &Client) -> Admission {
        admit(
            msg,
            &self.input_sender(client),
            self.deps.tokens.is_secure(),
            settings().enable_collab().on,
        )
    }

    /// Whether a viewer is a collaborator: it holds the mk token, with `enable_collab` on.
    pub(crate) fn is_collaborator(&self, client: &Client) -> bool {
        settings().enable_collab().on && self.has_mk_token(client)
    }

    /// Whether a page's request to repair its display's stream (`kind`: a key frame or a lost
    /// frame) is taken: always from the owner, at most once a second from any other, since any
    /// number of them share the owner's stream.
    pub(crate) fn repair_taken(
        &self,
        client: ClientId,
        display_id: &str,
        kind: &'static str,
    ) -> bool {
        let mut reg = self.reg.lock();
        if reg.owns(client, display_id) {
            return true;
        }
        let at = now();
        if at
            - reg
                .repair_times
                .get(&(client, kind))
                .copied()
                .unwrap_or(f64::NEG_INFINITY)
            < REPAIR_FLOOR_S
        {
            return false;
        }
        reg.repair_times.insert((client, kind), at);
        true
    }

    pub(crate) fn audio_wanted(&self) -> bool {
        let reg = self.reg.lock();
        reg.audio_listeners(None)
            .into_iter()
            .any(|c| reg.hears_audio(c))
    }

    /// Tell the supervisor whether a page is connected. The shutdown says itself that none is, and
    /// the pages that go after it say nothing of the other mode's.
    pub(crate) fn report_presence(&self) {
        if self.stopping() {
            return;
        }
        let present = !self.reg.lock().clients.is_empty();
        self.deps.supervisor.set_clients_present(present);
    }

    // ---- key frames, lost frames, frames held ----------------------------------------------

    /// Ask the display's encoder for a fresh key frame for `cause`; non-blocking and
    /// idempotent.
    pub(crate) fn schedule_idr(&self, display_id: &str, cause: KeyFrameCause) {
        if let Some(capture) = self.capture_of(display_id) {
            request_key_frame(&*capture, self.deps.metrics.as_deref(), display_id, cause);
        }
    }

    /// The key frame a page starting on `display_id` decodes from. Its relay, made at the first
    /// frame after the page connected, asks for one itself at the first delta it drops, and an
    /// encoder that codes the two requests either side of a frame sends the page two key frames
    /// back to back; so this asks only where the relay has not, and the relay waits for it.
    pub(crate) fn schedule_idr_for_page(&self, client: ClientId, display_id: &str) {
        self.deepen_references(display_id, false);
        // Every page told to start its decoders over is given its key frame here.
        if let Some(relay) = self.relay_of(client, display_id) {
            relay.note_wants_key();
        }
        let (relay, still) = {
            let reg = self.reg.lock();
            (
                reg.relays
                    .get(display_id)
                    .and_then(|group| group.get(&client).cloned()),
                reg.clients.get(&client).is_some_and(|c| c.still()),
            )
        };
        if relay.as_ref().is_some_and(|r| r.sync_pending()) {
            // The still tiles start over with a key frame, and the relay's may have gone before the
            // page said it lays them over its video (`_still,1`).
            if still && let Some(capture) = self.capture_of(display_id) {
                capture.request_still();
            }
            return;
        }
        self.schedule_idr(display_id, KeyFrameCause::Page);
        if let Some(relay) = relay {
            relay.hold_sync();
        }
    }

    /// The relay that sends `client` the frames of `display_id`, once a frame came since the page did.
    fn relay_of(&self, client: ClientId, display_id: &str) -> Option<Arc<VideoRelay>> {
        self.reg
            .lock()
            .relays
            .get(display_id)?
            .get(&client)
            .cloned()
    }

    /// `client` let a frame of `display_id` go undecoded. The encoder is not told of a viewer's
    /// (`input::authority`), and behind the last frame before the screen stood still nothing comes
    /// that would show the page what it lacks: it is given a key frame where nothing it was sent
    /// in `VIDEO_RELAY_LOST_RECOVERY_SECONDS` goes past the lost one.
    pub(crate) fn note_page_lost(&self, client: &Arc<Client>, display_id: &str, frame_id: i64) {
        let Some(relay) = self.relay_of(client.id, display_id) else {
            return;
        };
        if !relay.note_page_lost((frame_id & 0xFFFF) as u16) || !client.is_viewer() {
            return;
        }
        let (service, client) = (self.arc(), client.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(VIDEO_RELAY_LOST_RECOVERY_SECONDS)).await;
            if !relay.stopped() && relay.page_lacks() {
                service.request_keyframe(&client, Some(&relay.display_id));
            }
        });
    }

    /// Whether a page that asks for the running stream of `display_id` again goes without a key
    /// frame, which would throw every page's refined picture away: it holds every frame it was
    /// sent, on a still screen, or all but a run the encoder is told of here and codes past
    /// (`VideoRelay::page_holds`).
    pub(crate) fn page_goes_on(&self, client: ClientId, display_id: &str) -> bool {
        match self.relay_of(client, display_id).map(|r| r.page_holds()) {
            Some(PageHolds::All) => true,
            Some(PageHolds::AllBut(first)) => {
                self.schedule_invalidation(display_id, i64::from(first), true);
                true
            }
            Some(PageHolds::Nothing) | None => false,
        }
    }

    /// The pages streaming `display_id`: its owner, the viewers shown it and, on the primary, the
    /// pages beside the owner, each unless its video is paused.
    pub(crate) fn pages_streaming(&self, display_id: &str) -> usize {
        let reg = self.reg.lock();
        let live = |c: &ClientId| reg.clients.contains_key(c) && !reg.video_paused.contains(c);
        let owner = usize::from(reg.owners.get(display_id).is_some_and(live));
        if display_id != PRIMARY_DISPLAY {
            return owner + reg.viewers_shown(display_id).count();
        }
        let beside = reg.co_controllers.iter().filter(|(c, _)| live(c)).count();
        let viewers = reg
            .clients
            .iter()
            .filter(|(c, client)| client.is_viewer() && live(c) && !reg.on_secondary(**c))
            .count();
        owner + beside + viewers
    }

    /// Two pages or more stream `display_id`, or where `paced` its owner's paced path was left
    /// a run of frames (`ws::relay`): an encoder under the one-reference cap
    /// (`capture_settings`) takes its own reference depth, so a page that is left frames is
    /// predicted past rather than sent a key frame. With one reference each run of a paced path
    /// costs a key frame, which at its coarsest takes the path longer than the next run lasts
    /// (62 KB, 100 ms through 5 Mbit/s at 2560x1600), so the stream would be key frames alone,
    /// at the rate they cross. x264 reopens on its next frame, which the key frame the
    /// page joins on shares, or which ends the run; whether the encoder took the setting is
    /// returned. VA-API's H.264 and H.265 reopen so for pages, where the capture goes on beside
    /// them; for a paced path only x264 deepens. No other hardware session is held to the setting
    /// (`pixelflux::encoders::FrameEncoder::deepen_references`). A depth taken for pages stays when
    /// the display is down to one page again, until its capture next starts or an x264 session
    /// next resizes (`settle_depth_on_resize`); one taken for a paced path goes back once the path
    /// stays on time (`settle_paced_depth`).
    fn deepen_references(&self, display_id: &str, paced: bool) -> bool {
        if !paced && self.pages_streaming(display_id) < 2 {
            return false;
        }
        // x264 takes its depth in place; the other encoders under the cap keep anchors under
        // it or name no reference to report a run against, and are answered as they were.
        if paced && !self.encodes_with(display_id, "x264") {
            return false;
        }
        let settings = {
            let mut st = self.st.lock();
            let Some(instance) = st.instances.get_mut(display_id) else {
                return false;
            };
            if instance.settings.video_reference_frames != 1 {
                return false;
            }
            instance.settings.video_reference_frames = 0;
            let settings = instance.settings.clone();
            if let Some(d) = st.displays.get_mut(display_id) {
                d.deepened = true;
                d.deepened_for_path = paced.then(now);
            }
            settings
        };
        if paced {
            info!(target: "ws", "Display '{display_id}' was left frames on its page's paced path; its encoder keeps its own reference depth.");
        } else {
            info!(target: "ws", "Display '{display_id}' streams to two pages or more; its encoder keeps its own reference depth.");
        }
        let Some(capture) = self.capture_of(display_id) else {
            return false;
        };
        match capture.update_tunables(&settings) {
            Ok(()) => true,
            Err(e) => {
                warn!(target: "ws", "Display '{display_id}' could not take its encoder's own reference depth: {e}");
                false
            }
        }
    }

    /// Whether the display's capture describes its encoder as `name` (`StreamWatch`).
    fn encodes_with(&self, display_id: &str, name: &str) -> bool {
        let watch = self.reg.lock().watches.get(display_id).cloned();
        watch
            .and_then(|w| w.info())
            .is_some_and(|info| info.get("encoder").and_then(Json::as_str) == Some(name))
    }

    /// Whether a display on software because no hardware encoder opened is to start anew at another
    /// size, where one may: a driver can refuse a single size, or have had no session left. Where it
    /// refuses throughout, a resize asks only once `HARDWARE_AGAIN_S` have passed, since each
    /// refusal costs a start; and where no engine takes the picture's format, none does.
    fn asks_for_hardware_again(&self, display_id: &str) -> bool {
        // A capture on Windows looks for its encoder itself as it opens.
        if self.deps.display.host_monitors() {
            return false;
        }
        let st = self.st.lock();
        let Some(d) = st.displays.get(display_id).filter(|d| !d.use_cpu) else {
            return false;
        };
        let due = d.fell_back.is_some_and(|fell| {
            fell.times < HARDWARE_REFUSALS || now() - fell.at >= HARDWARE_AGAIN_S
        });
        due && settings().encoder_backends().is_none_or(|backends| {
            backends
                .get(codec_for_encoder(&d.encoder))
                .is_some_and(|served| served.hardware_takes(d.video_fullcolor, d.video_10bit))
        })
    }

    /// A resize reopens a software encoder anyway: a depth it took for pages since gone, or for
    /// a paced path (`deepen_references`), ends with it.
    fn settle_depth_on_resize(&self, display_id: &str, cs: &mut CaptureSettings) {
        let software = cs.use_cpu || cs.encode_node_index == -1;
        if cs.video_reference_frames != 0 || !software || self.pages_streaming(display_id) >= 2 {
            return;
        }
        let mut st = self.st.lock();
        if let Some(d) = st.displays.get_mut(display_id)
            && d.deepened
        {
            d.deepened = false;
            d.deepened_for_path = None;
            cs.video_reference_frames = 1;
        }
    }

    /// An x264 session that took its own depth for its page's paced path (`deepen_references`)
    /// keeps one reference again once the path has stayed on time for the display's hold, on
    /// the key frame its reopen codes at that quiet moment, where one page streams it. Each
    /// return doubles the hold; past `PACED_DEPTH_HOLD_MAX_S` the depth stays. So does it
    /// while congestion control `held` the display below its target, or a capped CRF display
    /// below what its own frames asked for over the last 10 to 20 s (`DisplayLink::asked_kbps`):
    /// the stream then fills what the path carries, and the reopen's key frame, with nowhere
    /// to go but the queue, leaves the path a run that takes the depth again on another key
    /// frame, and on a path a key frame takes longer to cross than the depth predicts past,
    /// each starts a run the depth cannot predict past either.
    fn settle_paced_depth(
        &self,
        display_id: &str,
        client: &Client,
        shared: bool,
        held: bool,
        at: f64,
    ) {
        if shared || held {
            return;
        }
        let hold = {
            let st = self.st.lock();
            match st.displays.get(display_id) {
                Some(d) if d.paced_depth_hold_s <= PACED_DEPTH_HOLD_MAX_S => {
                    match d.deepened_for_path {
                        Some(since) if at - since >= d.paced_depth_hold_s => d.paced_depth_hold_s,
                        _ => return,
                    }
                }
                _ => return,
            }
        };
        if client.paced_within(hold) {
            return;
        }
        let settings = {
            let mut st = self.st.lock();
            let Some(instance) = st.instances.get_mut(display_id) else {
                return;
            };
            let software = instance.settings.use_cpu || instance.settings.encode_node_index == -1;
            if instance.settings.video_reference_frames != 0 || !software {
                return;
            }
            instance.settings.video_reference_frames = 1;
            let settings = instance.settings.clone();
            if let Some(d) = st.displays.get_mut(display_id) {
                d.deepened = false;
                d.deepened_for_path = None;
                d.paced_depth_hold_s *= 2.0;
            }
            settings
        };
        info!(target: "ws", "Display '{display_id}': its page's path stayed on time for {hold:.0} s; its encoder keeps one reference again.");
        if let Some(capture) = self.capture_of(display_id)
            && let Err(e) = capture.update_tunables(&settings)
        {
            warn!(target: "ws", "Display '{display_id}' could not go back to one reference: {e}");
        }
    }

    /// Tell the display's encoder a client lost `frame_id`, or a relay `withheld` it, so the
    /// frames after it stop predicting from it; logged once per display and cause per five
    /// seconds with the count of the rest ([`invalidation_line`]).
    pub(crate) fn schedule_invalidation(&self, display_id: &str, frame_id: i64, withheld: bool) {
        let Some(capture) = self.capture_of(display_id) else {
            return;
        };
        capture.invalidate_reference((frame_id & 0xFFFF) as u16, withheld);
        let at = now();
        let mut reg = self.reg.lock();
        let entry = reg
            .invalidation_log
            .entry((display_id.to_string(), withheld))
            .or_insert((f64::NEG_INFINITY, 0));
        if at - entry.0 >= 5.0 {
            let line = invalidation_line(display_id, frame_id, withheld, entry.1);
            *entry = (at, 0);
            info!(target: "ws", "{line}");
        } else {
            entry.1 += 1;
        }
    }

    /// `LOST_FRAME`: one report per display per few milliseconds is all a burst of clients can
    /// add, and one a second from a page that does not own the display. A report the display's
    /// floor holds back is kept, a page's oldest standing for the rest, and told with the page's
    /// next report past the floor or once it ends: the encoder predicts past a lost frame and
    /// every frame after it, so the later reports alone would leave it predicting from the first,
    /// which the page dropped too. The report told beside the kept one is ignored by an encoder
    /// the kept one covers, and repairs only where that one predates the stream's key frame. A
    /// report the page's own floor holds back is dropped, and the floor is stamped only by a
    /// report told: most such reports name frames encoded before the page's last report reached
    /// the encoder, which it covers, and telling one would hold the floor a second longer.
    pub(crate) fn lost_frame(&self, client: ClientId, display_id: &str, frame_id: i64) {
        if let Some(client) = self.client(client) {
            client.lose_chop();
        }
        self.tell_lost_frames(client, display_id, Some((frame_id & 0xFFFF) as u16));
    }

    /// Tell the encoder of the frame kept for `client` on `display_id` and of `frame_id` where
    /// the floors let a report through; where the display's floor alone holds it, keep the older
    /// of the two and come back once the floor ends while the page is still connected.
    fn tell_lost_frames(&self, client: ClientId, display_id: &str, frame_id: Option<u16>) {
        let at = now();
        let (told, wait) = {
            let mut reg = self.reg.lock();
            let key = (client, display_id.to_string());
            let kept = reg.lost_kept.remove(&key);
            let oldest = match (kept, frame_id) {
                (Some(kept), Some(id)) if kept.wrapping_sub(id).wrapping_sub(1) < 0x7FFF => id,
                (Some(kept), _) => kept,
                (None, Some(id)) => id,
                (None, None) => return,
            };
            if frame_id.is_none() && !reg.clients.contains_key(&client) {
                return;
            }
            let owns = reg.owns(client, display_id);
            let since = |stamp: Option<&f64>| stamp.copied().unwrap_or(f64::NEG_INFINITY);
            if !owns && at < since(reg.repair_times.get(&(client, "lost"))) + REPAIR_FLOOR_S {
                return;
            }
            let due = since(reg.last_lost_frame.get(display_id)) + LOST_FRAME_FLOOR_S;
            if at < due {
                reg.lost_kept.insert(key, oldest);
                // One timer stands for a page's kept frame: the report keeping it arms it, and
                // a timer the floor still holds re-arms itself.
                (
                    [None, None],
                    (kept.is_none() || frame_id.is_none()).then_some(due - at),
                )
            } else {
                reg.last_lost_frame.insert(display_id.to_string(), at);
                if !owns {
                    reg.repair_times.insert((client, "lost"), at);
                }
                ([kept, frame_id.filter(|&id| Some(id) != kept)], None)
            }
        };
        if let Some(wait) = wait {
            let service = self.arc();
            let display_id = display_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                service.tell_lost_frames(client, &display_id, None);
            });
        }
        for frame_id in told.into_iter().flatten() {
            self.schedule_invalidation(display_id, i64::from(frame_id), false);
        }
    }

    /// `_still,lost`: the browser took the canvas the page laid the still tiles on. The page is sent
    /// every tile again, without a key frame, its video being whole.
    pub(crate) fn send_still_again(&self, client: &Client, display_id: &str) {
        client.still_tiles.miss();
        if client.still()
            && self.repair_taken(client.id, display_id, "still")
            && let Some(capture) = self.capture_of(display_id)
        {
            capture.request_still();
        }
    }

    /// `REQUEST_KEYFRAME`: one request per display per 250 ms; the log line is throttled harder.
    /// A request taken has the page hold no frame in common until it holds a key frame again: it
    /// leaves before the key frame is asked for, so the key frame answering it rejoins the page.
    /// A request the floors refuse brings no key frame and leaves the page counted, until the
    /// page's next request is taken.
    pub(crate) fn request_keyframe(&self, client: &Client, display_id: Option<&str>) {
        let target = display_id.unwrap_or(PRIMARY_DISPLAY);
        if let Some(relay) = self.relay_of(client.id, target) {
            relay.note_wants_key();
        }
        if !self.repair_taken(client.id, target, "keyframe") {
            return;
        }
        let Some(capture) = self
            .capture_of(target)
            .filter(|_| self.reg.lock().running.contains(target))
        else {
            return;
        };
        let at = now();
        {
            let mut st = self.st.lock();
            if at
                - st.last_keyframe_request
                    .get(target)
                    .copied()
                    .unwrap_or(f64::NEG_INFINITY)
                < 0.25
            {
                return;
            }
            st.last_keyframe_request.insert(target.to_string(), at);
            if at
                - st.last_keyframe_log
                    .get(target)
                    .copied()
                    .unwrap_or(f64::NEG_INFINITY)
                >= 5.0
            {
                let suppressed = st
                    .keyframe_log_suppressed
                    .insert(target.to_string(), 0)
                    .unwrap_or(0);
                st.last_keyframe_log.insert(target.to_string(), at);
                let suffix = if suppressed > 0 {
                    format!(" (+{suppressed} further requests suppressed)")
                } else {
                    String::new()
                };
                debug!(target: "ws", "Keyframe requested by {} for '{target}'.{suffix}", client.remote);
            } else {
                *st.keyframe_log_suppressed
                    .entry(target.to_string())
                    .or_insert(0) += 1;
            }
        }
        let relay = self
            .reg
            .lock()
            .relays
            .get(target)
            .and_then(|group| group.get(&client.id).cloned());
        if let Some(relay) = relay {
            relay.await_key_frame();
        }
        request_key_frame(
            &*capture,
            self.deps.metrics.as_deref(),
            target,
            KeyFrameCause::Client,
        );
    }

    // ---- the display owner model -------------------------------------------------------------

    /// Whether a connection opened after `client` holds `display_id` for the same tab, or joins its
    /// owner there: what a page that went over to another connection said first on the last one can
    /// arrive long after, once the network carries it again.
    pub(crate) fn has_newer_page(
        &self,
        client: ClientId,
        display_id: &str,
        tab_id: Option<&str>,
    ) -> bool {
        let Some(tab) = tab_id else {
            return false;
        };
        let st = self.st.lock();
        let display = st.displays.get(display_id);
        let owned = display.is_some_and(|d| d.tab_id.as_deref() == Some(tab));
        drop(st);
        let reg = self.reg.lock();
        let owner = reg.owners.get(display_id).filter(|_| owned);
        let beside = reg.co_controllers.iter();
        let beside =
            beside.filter(|(_, of)| display_id == PRIMARY_DISPLAY && of.as_deref() == Some(tab));
        owner
            .into_iter()
            .chain(beside.map(|(c, _)| c))
            .any(|c| *c > client && reg.clients.get(c).is_some_and(|c| !c.closed()))
    }

    /// Whether a controller's `SETTINGS` for the primary makes it a controller beside the owner:
    /// with sharing on, a page of another tab than the live owner's, or one already beside it. With
    /// tokens, a page of another token than the owner's joins whatever its tab. A page naming no
    /// tab, or the owner's own tab reloading, takes the display.
    pub(crate) fn joins_beside_owner(&self, client: ClientId, tab_id: Option<&str>) -> bool {
        let (beside, owner) = {
            let reg = self.reg.lock();
            let owner = reg
                .owners
                .get(PRIMARY_DISPLAY)
                .and_then(|o| reg.clients.get(o).cloned());
            (reg.is_beside(client), owner)
        };
        if beside {
            return true;
        }
        if !settings().enable_sharing().on {
            return false;
        }
        let Some(owner) = owner else {
            return false;
        };
        if owner.id == client || owner.closed() {
            return false;
        }
        let token = |c: &Client| c.perms().token;
        let page = self.client(client);
        if self.deps.tokens.is_secure() && page.is_some_and(|page| token(&page) != token(&owner)) {
            return true;
        }
        let owner_tab = self
            .st
            .lock()
            .displays
            .get(PRIMARY_DISPLAY)
            .and_then(|d| d.tab_id.clone());
        match (tab_id, owner_tab) {
            (Some(tab), Some(owner_tab)) => {
                !tab.is_empty() && !owner_tab.is_empty() && tab != owner_tab
            }
            _ => false,
        }
    }

    /// Hand a display whose owner is gone for good to the oldest controller beside it that
    /// holds full permissions, else to the oldest: told `DISPLAY_OWNER`, the page sends its
    /// settings again, and that `SETTINGS` takes the entry over. False when none is left.
    pub(crate) async fn promote_co_controller(&self, display_id: &str) -> bool {
        if display_id != PRIMARY_DISPLAY {
            return false;
        }
        loop {
            let (joiners, oldest) = {
                let reg = self.reg.lock();
                let Some((oldest, _)) = reg.co_controllers.first() else {
                    return false;
                };
                let joiners: Vec<Arc<Client>> = reg
                    .co_controllers
                    .iter()
                    .filter_map(|(id, _)| reg.clients.get(id).cloned())
                    .collect();
                (joiners, *oldest)
            };
            let id = joiners
                .iter()
                .find(|c| !c.closed() && self.holds_full_control(c))
                .map(|c| c.id)
                .unwrap_or(oldest);
            self.reg.lock().co_controllers.retain(|(c, _)| *c != id);
            let Some(client) = joiners.into_iter().find(|c| c.id == id && !c.closed()) else {
                continue;
            };
            let sent = client
                .send_bounded(
                    Frame::text(format!("DISPLAY_OWNER {display_id}")),
                    BOUNDED_SEND_SECONDS,
                )
                .await;
            if sent.is_err() {
                continue;
            }
            info!(target: "ws", "The controller beside '{display_id}' owns it now.");
            return true;
        }
    }

    /// Point a display's entry at the page that owns it now: its decode pace, frame
    /// acknowledgements and round trips start over, and its stream waits for a key frame.
    pub(crate) fn seat_display_page(
        &self,
        display_id: &str,
        client: ClientId,
        tab_id: Option<String>,
    ) {
        if let Some(d) = self.st.lock().displays.get_mut(display_id) {
            d.tab_id = tab_id;
        }
        self.reg
            .lock()
            .owners
            .insert(display_id.to_string(), client);
        self.apply_decode_pace(display_id, None);
        if let Some(link) = self.link(display_id) {
            link.lock().seat(now());
        }
    }

    /// Hand the primary to the controller beside its owner that showed or was used last, once
    /// the owner's page has been hidden for `hidden_owner_handoff_s`. Only pages that report
    /// their visibility and hold full permissions take it; a hidden owner with none beside it
    /// keeps the display, as does one whose socket closed, which the reconnect grace answers.
    pub(crate) fn settle_display_owner(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (owner, joiners) = {
                let reg = self.reg.lock();
                let owner = reg
                    .owners
                    .get(PRIMARY_DISPLAY)
                    .and_then(|o| reg.clients.get(o).cloned());
                let joiners: Vec<(ClientId, Option<String>, Option<Arc<Client>>)> = reg
                    .co_controllers
                    .iter()
                    .map(|(id, tab)| (*id, tab.clone(), reg.clients.get(id).cloned()))
                    .collect();
                (owner, joiners)
            };
            let Some(owner) = owner.filter(|o| !o.closed()) else {
                return;
            };
            let (hidden_at, heir) = {
                let st = self.st.lock();
                let Some(Some(hidden_at)) = st.page_hidden_at.get(&owner.id).copied() else {
                    return;
                };
                let mut best: Option<(f64, ClientId)> = None;
                for (id, tab, client) in &joiners {
                    let Some(client) = client.as_ref().filter(|c| !c.closed()) else {
                        continue;
                    };
                    if !matches!(st.page_hidden_at.get(id), Some(None))
                        || !self.holds_full_control(client)
                    {
                        continue;
                    }
                    let shown = st.page_shown_at.get(id).copied().unwrap_or(0.0);
                    let used = tab
                        .as_ref()
                        .and_then(|t| st.tab_used_at.get(t))
                        .copied()
                        .unwrap_or(0.0);
                    let at = shown.max(used);
                    if best.is_none_or(|(b, _)| at > b) {
                        best = Some((at, *id));
                    }
                }
                (hidden_at, best.map(|b| b.1))
            };
            let Some(heir) = heir else {
                return;
            };
            let wait = hidden_at + self.timings.hidden_owner_handoff_s - now();
            if wait > 0.0 {
                let mut st = self.st.lock();
                if !st.owner_settle_pending {
                    st.owner_settle_pending = true;
                    let service = self.arc();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                        service.st.lock().owner_settle_pending = false;
                        service.settle_display_owner().await;
                    });
                }
                return;
            }
            self.hand_display_to(heir, "hid its page: the visible controller beside it")
                .await;
        })
    }

    /// Hand the primary to the controller beside its owner whose user just acted through it,
    /// once the owner has gone `idle_owner_handoff_s` without its own user's: one person moving
    /// between devices takes the display along. Only between pages of the same credential, the
    /// one acting shown and holding full permissions, both reporting their visibility.
    pub(crate) async fn take_display_in_use(&self, client: &Client) {
        let (owner, beside) = {
            let reg = self.reg.lock();
            (
                reg.owners
                    .get(PRIMARY_DISPLAY)
                    .and_then(|o| reg.clients.get(o).cloned()),
                reg.is_beside(client.id),
            )
        };
        let Some(owner) = owner.filter(|o| !o.closed()) else {
            return;
        };
        if !beside {
            return;
        }
        {
            let st = self.st.lock();
            let owner_tab = st
                .displays
                .get(PRIMARY_DISPLAY)
                .and_then(|d| d.tab_id.clone())
                .unwrap_or_default();
            if !st.page_hidden_at.contains_key(&owner.id)
                || !matches!(st.page_hidden_at.get(&client.id), Some(None))
                || now() - st.tab_used_at.get(&owner_tab).copied().unwrap_or(0.0)
                    < self.timings.idle_owner_handoff_s
            {
                return;
            }
        }
        if client.token() != owner.token() || !self.holds_full_control(client) {
            return;
        }
        self.hand_display_to(client.id, "went unused: the controller beside it in use")
            .await;
    }

    /// Make `heir`, a controller beside the primary's owner, its owner: told `DISPLAY_OWNER
    /// primary`, it sends its settings and its size, which lay the display out, and the owner
    /// stays beside it, paused while hidden.
    pub(crate) async fn hand_display_to(&self, heir: ClientId, why: &str) {
        let heir_client = self.client(heir);
        let (owner, heir_tab) = {
            let mut reg = self.reg.lock();
            let Some(owner) = reg.owners.get(PRIMARY_DISPLAY).copied() else {
                return;
            };
            let Some(index) = reg.co_controllers.iter().position(|(c, _)| *c == heir) else {
                return;
            };
            let (_, heir_tab) = reg.co_controllers.remove(index);
            (owner, heir_tab)
        };
        let owner_tab = {
            let mut st = self.st.lock();
            let owner_tab = st
                .displays
                .get(PRIMARY_DISPLAY)
                .and_then(|d| d.tab_id.clone());
            if let Some(tab) = &heir_tab {
                st.tab_used_at.insert(tab.clone(), now());
            }
            owner_tab
        };
        self.reg
            .lock()
            .co_controllers
            .push((owner, owner_tab.clone()));
        self.seat_display_page(PRIMARY_DISPLAY, heir, heir_tab.clone());
        if let Some(link) = self.link(PRIMARY_DISPLAY) {
            link.lock().forget_path();
        }
        let hidden = matches!(self.st.lock().page_hidden_at.get(&owner), Some(Some(_)));
        {
            let mut reg = self.reg.lock();
            // Each page keeps the audio it asked for: the new owner's is the session's now.
            let heir_audio = reg.beside_audio.remove(&heir);
            let session = reg
                .session_audio
                .unwrap_or_else(|| settings().pipeline_starts_on("audio", PRIMARY_DISPLAY, false));
            reg.beside_audio.insert(owner, session);
            if let Some(audio) = heir_audio {
                reg.session_audio = Some(audio);
            }
            if hidden {
                reg.video_paused.insert(owner);
            }
        }
        let short = |t: &Option<String>| {
            t.as_deref()
                .unwrap_or("none")
                .chars()
                .take(8)
                .collect::<String>()
        };
        info!(target: "ws", "The owner of 'primary' {why} owns the display now (tab {}, the old owner's {}).",
            short(&heir_tab), short(&owner_tab));
        if let Some(client) = heir_client {
            let _ = client
                .send_bounded(Frame::text("DISPLAY_OWNER primary"), BOUNDED_SEND_SECONDS)
                .await;
        }
    }

    // ---- decode pace and live verbs ----------------------------------------------------------

    /// Hold a display's stream to `pace`, the rate its client's decoder keeps up with, or lift
    /// the hold (`None`), live where the capture runs. A new connection taking the entry over
    /// starts without it, and the rate the client chose stays stored and stays the display's
    /// own refresh (`CaptureSettings::display_fps`): the stream is thinned, and the applications
    /// on the display keep drawing at the chosen rate rather than slowing to the client's.
    pub(crate) fn apply_decode_pace(&self, display_id: &str, pace: Option<f64>) {
        let (before, after, chosen) = {
            let mut st = self.st.lock();
            let Some(d) = st.displays.get_mut(display_id) else {
                return;
            };
            let before = d.capture_fps();
            d.decode_pace = pace;
            (before, d.capture_fps(), d.framerate)
        };
        if after == before {
            return;
        }
        match pace {
            Some(p) => {
                info!(target: "ws", "Display '{display_id}': its client's decoder keeps up with {} fps; streaming that while the display keeps {} fps.", fps_label(p), fps_label(chosen))
            }
            None => {
                info!(target: "ws", "Display '{display_id}': capturing at the chosen {} fps again.", fps_label(after))
            }
        }
        if !self.reg.lock().running.contains(display_id) {
            return;
        }
        if let Some(capture) = self.capture_of(display_id) {
            match capture.update_framerate(after) {
                Ok(()) => self.track_capture(display_id, |cs| cs.target_fps = after),
                Err(e) => {
                    warn!(target: "ws", "Live framerate update failed for '{display_id}' ({e}).")
                }
            }
        }
    }

    /// Record what the display's running or starting capture is configured with: what sizes
    /// new relays and what a layout-following reconfigure re-pushes, so a live change that
    /// skipped it would be applied to the encoder and then silently reverted.
    pub(crate) fn track_capture(
        &self,
        display_id: &str,
        update: impl FnOnce(&mut CaptureSettings),
    ) {
        let kbps = {
            let mut st = self.st.lock();
            let running = st.instances.contains_key(display_id);
            let cs = if running {
                st.instances.get_mut(display_id).map(|i| &mut i.settings)
            } else {
                st.starting.get_mut(display_id)
            };
            let Some(cs) = cs else {
                return;
            };
            update(cs);
            i64::from(cs.video_bitrate_kbps)
        };
        self.reg
            .lock()
            .capture_kbps
            .insert(display_id.to_string(), kbps);
    }

    /// Hold the display's running encoder to the rate its link was just given (`held_kbps`).
    pub(crate) fn retarget_capture(&self, display_id: &str) {
        let known = self.st.lock().displays.get(display_id).cloned();
        let (Some(d), Some(capture)) = (known, self.capture_of(display_id)) else {
            return;
        };
        let kbps = kbps_i32(self.held_kbps(display_id, &d));
        if capture.update_video_bitrate(kbps).is_ok() {
            self.track_capture(display_id, |cs| cs.video_bitrate_kbps = kbps);
        }
    }

    /// The rate a display's encoder is held to, a CBR target or a CRF peak: its ceiling
    /// `target`, held down to what its path carries while congestion control steers it.
    pub(crate) fn video_bitrate_kbps(&self, display_id: &str, target: f64) -> f64 {
        self.link(display_id)
            .map(|l| l.lock().video_bitrate_kbps(target))
            .unwrap_or(target)
    }

    /// Whether congestion control steers a display: on, and for a CRF display unless its capture
    /// says its encoder reads no peak (`stats::takes_peak`), which leaves it to its rate factor at
    /// the bitrate its client chose, as without congestion control. Reads the capture's
    /// description, so no state lock may be held.
    pub(crate) fn steers(&self, display_id: &str, d: &DisplayState) -> bool {
        settings().congestion_control().on
            && (!d.capped(true)
                || crate::stats::takes_peak(
                    self.reg
                        .lock()
                        .watches
                        .get(display_id)
                        .and_then(|w| w.info())
                        .as_ref(),
                ) != Some(false))
    }

    /// The rate, in kbps, a display's encoder is held to: its ceiling held down to what its path
    /// carries where congestion control steers it (`steers`), else the bitrate its client chose.
    pub(crate) fn held_kbps(&self, display_id: &str, d: &DisplayState) -> f64 {
        if self.steers(display_id, d) {
            let hi = settings().video_bitrate().1.as_f64();
            self.video_bitrate_kbps(display_id, d.rate_ceiling(true, hi))
        } else {
            d.video_bitrate
        }
    }

    /// `_arg_fps`: sanitize against the server range, store, and live-update the capture; a
    /// stopped display applies the new rate at its next `START_VIDEO`.
    pub async fn handle_opcode_fps(&self, fps: f64, display_id: &str) {
        let Some(sanitized) = sanitize("framerate", Some(&json!(fps)))
            .as_ref()
            .and_then(json_f64)
        else {
            return;
        };
        let live = {
            let mut st = self.st.lock();
            if display_id == PRIMARY_DISPLAY {
                st.seeds.framerate = sanitized;
            }
            match st.displays.get_mut(display_id) {
                Some(d) => {
                    d.framerate = sanitized;
                    d.capture_fps()
                }
                None => sanitized,
            }
        };
        if let Some(capture) = self.capture_of(display_id) {
            match capture
                .update_framerate(live)
                .and_then(|()| capture.update_display_rate(sanitized))
            {
                Ok(()) => {
                    self.track_capture(display_id, |cs| {
                        cs.target_fps = live;
                        cs.display_fps = sanitized;
                    });
                    info!(target: "ws", "Applied framerate live via '_arg_fps': {} fps for '{display_id}'", fps_label(sanitized));
                }
                Err(e) => {
                    warn!(target: "ws", "Live framerate update failed for '{display_id}' ({e}).")
                }
            }
        }
        self.refresh_display_mode().await;
    }

    /// Keep the display's refresh at the rule its resizes follow, after a frame rate changed
    /// without one. A pass sets its modes at the rate it read when it began, so the refresh is
    /// set under the reconfigure lock: at once when the lock is free, else on a task of its own
    /// once the holder lets go. Waited for here, it would hold the page's read loop for as long
    /// as a pass runs; left to a follow-up pass, it would be lost where displays are logical
    /// monitors, whose layout sets no mode while its size stays.
    pub(crate) async fn refresh_display_mode(&self) {
        if Self::is_wayland() {
            return;
        }
        if let Ok(guard) = self.reconfigure_lock.try_lock() {
            self.refresh_in_turn(guard).await;
            return;
        }
        let service = self.arc();
        tokio::spawn(async move {
            let guard = service.reconfigure_lock.lock().await;
            service.refresh_in_turn(guard).await;
        });
    }

    /// Set the refresh under `guard`, then run the pass something asked for meanwhile.
    async fn refresh_in_turn(&self, guard: tokio::sync::MutexGuard<'_, ()>) {
        self.refresh_display_mode_locked().await;
        drop(guard);
        if self.layout_requested() {
            self.reconfigure_displays().await;
        }
    }

    /// `refresh_display_mode` under the reconfigure lock: never below the fastest display of
    /// the layout.
    async fn refresh_display_mode_locked(&self) {
        if Self::is_wayland() {
            return;
        }
        let fps = {
            let st = self.st.lock();
            if st.layouts.is_empty() {
                return;
            }
            st.layouts
                .keys()
                .map(|d| {
                    st.displays
                        .get(d)
                        .map(|c| c.framerate)
                        .unwrap_or(st.seeds.framerate)
                })
                .fold(0.0, f64::max)
        };
        self.deps.display.refresh_output_mode(fps).await;
    }

    /// `vb`: live video bitrate in kbps, sanitized exactly like the `SETTINGS` path so locked
    /// server ranges cannot be bypassed. A steered CRF display stores it for CBR and leaves its
    /// encoder's peak to the steer.
    pub async fn handle_opcode_video_bitrate(&self, kbps: f64, display_id: &str) {
        let Some(sanitized) = sanitize("video_bitrate", Some(&json!(kbps)))
            .as_ref()
            .and_then(json_f64)
        else {
            return;
        };
        let known = {
            let mut st = self.st.lock();
            if display_id == PRIMARY_DISPLAY {
                st.seeds.video_bitrate = sanitized;
            }
            st.displays.get_mut(display_id).map(|d| {
                d.video_bitrate = sanitized;
                d.clone()
            })
        };
        if let Some(d) = &known
            && d.capped(true)
            && self.steers(display_id, d)
        {
            return;
        }
        if let Some(capture) = self.capture_of(display_id) {
            let rate = match &known {
                Some(d) => self.held_kbps(display_id, d),
                None => sanitized,
            };
            let rate = kbps_i32(rate);
            match capture.update_video_bitrate(rate) {
                Ok(()) => {
                    self.track_capture(display_id, |cs| cs.video_bitrate_kbps = rate);
                    info!(target: "ws", "Applied video bitrate live via 'vb': {rate} kbps for '{display_id}'");
                }
                Err(e) => {
                    warn!(target: "ws", "Live bitrate update failed for '{display_id}' ({e}).")
                }
            }
        }
    }

    /// `ab`: live Opus bitrate in bps; the engine retargets a running capture.
    pub async fn handle_opcode_audio_bitrate(&self, bps: f64) {
        let Some(sanitized) = sanitize("audio_bitrate", Some(&json!(bps as i64)))
            .as_ref()
            .and_then(json_i64)
        else {
            return;
        };
        self.st.lock().seeds.audio_bitrate = sanitized;
        self.deps.audio.set_bitrate(sanitized as i32);
    }

    /// Apply the primary page's picks of the audio's coding and packet duration to the one capture
    /// every page hears: both at once, so a payload that carries both restarts it once at the
    /// most. The primary's alone, since a second display plays no sound and its browser's stored
    /// picks would change what the primary's pages hear.
    fn apply_audio_format(&self, s: &ClientSettings) {
        if self.deps.audio.fixed_packet_ms().is_some() {
            return;
        }
        let pick = |name: &str, value: &Option<String>| {
            let value = value.as_ref()?;
            sanitize(name, Some(&json!(value)))?
                .as_str()
                .map(str::to_string)
        };
        let codec = pick("audio_codec", &s.audio_codec);
        let frame_ms = pick("audio_frame_duration_ms", &s.audio_frame_duration_ms)
            .map(|picked| settings().audio_packet_picked(picked));
        if codec.is_none() && frame_ms.is_none() {
            return;
        }
        {
            let mut st = self.st.lock();
            if let Some(codec) = &codec {
                st.seeds.audio_codec.clone_from(codec);
            }
            if let Some(frame_ms) = &frame_ms {
                st.seeds.audio_frame_duration_ms.clone_from(frame_ms);
            }
            let codec = codec.filter(|_| self.codec_picks_followed.load(Ordering::Relaxed));
            if codec.is_some() || frame_ms.is_some() {
                self.deps
                    .audio
                    .set_format(codec.as_deref(), frame_ms.as_deref());
            }
        }
    }

    /// Follow the audio's coding as set and picked, which holds over the WebSocket alone, or, over
    /// WebTransport, send Opus: raw PCM has nothing that tells of a lost datagram. The pick is kept
    /// meanwhile, and the packet duration is the pages' to pick over both. The coding goes to the
    /// capture under the state's lock, so a pick that comes during the switch is not left in force.
    pub fn follow_codec_picks(&self, follow: bool) {
        let st = self.st.lock();
        self.codec_picks_followed.store(follow, Ordering::Relaxed);
        let codec = if follow {
            st.seeds.audio_codec.as_str()
        } else {
            "opus"
        };
        self.deps.audio.set_format(Some(codec), None);
    }

    /// The rate a display that opens a new capped CRF session under congestion control, where
    /// nothing has steered it yet, is capped at (`seed_capped_rate`): the rate its stream ran at
    /// before, the client's bitrate, rather than the range's high end, which a slower path would
    /// queue seconds of before the first steer tick.
    fn capped_seed(d: &DisplayState) -> Option<f64> {
        let hi = settings().video_bitrate().1.as_f64();
        d.capped(settings().congestion_control().on)
            .then(|| d.video_bitrate.min(hi))
    }

    /// Cap a display's new CRF session at `seed` (`capped_seed`) where its link holds no steered
    /// rate: a switch to CRF, or to an encoder that takes the peak from one that did not.
    fn seed_capped_rate(&self, display_id: &str, seed: Option<f64>) {
        if let (Some(rate), Some(link)) = (seed, self.link(display_id)) {
            link.lock().link_kbps.get_or_insert(rate);
        }
    }

    /// `_rc`: structural like the `SETTINGS` path (the encoder session must be rebuilt), honoring
    /// the server's `enable_rate_control` lock and a stopped display's start gating.
    pub async fn handle_opcode_rate_control(&self, mode: &str, display_id: &str) {
        if !settings().enable_rate_control().on {
            debug!(target: "ws", "Server has rate control disabled. Ignoring '_rc' change.");
            return;
        }
        let mode = mode.rsplit('.').next().unwrap_or(mode).to_lowercase();
        let Some(sanitized) = sanitize("rate_control_mode", Some(&json!(mode)))
            .and_then(|v| v.as_str().map(str::to_string))
        else {
            return;
        };
        if sanitized != "cbr" && sanitized != "crf" {
            return;
        }
        let layout = {
            let mut st = self.st.lock();
            let Some(d) = st.displays.get_mut(display_id) else {
                return;
            };
            if d.rate_control_mode == sanitized {
                return;
            }
            d.rate_control_mode.clone_from(&sanitized);
            let active = d.video_active;
            let seed = Self::capped_seed(d);
            if display_id == PRIMARY_DISPLAY {
                st.seeds.rc_mode.clone_from(&sanitized);
            }
            let layout = st.layouts.get(display_id).copied();
            drop(st);
            self.seed_capped_rate(display_id, seed);
            let (true, Some(layout)) = (active, layout) else {
                return;
            };
            layout
        };
        let mut restart_ok = false;
        {
            let _guard = self.reconfigure_lock.lock().await;
            let active = self
                .st
                .lock()
                .displays
                .get(display_id)
                .is_some_and(|d| d.video_active);
            if active {
                info!(target: "ws", "Applied rate-control via '_rc': {sanitized} for '{display_id}'. Restarting its capture stream.");
                self.stop_capture_for_display(display_id).await;
                self.start_capture_for_display(display_id, layout).await;
                self.start_backpressure_task(display_id);
                self.schedule_idr(display_id, KeyFrameCause::Restart);
                self.broadcast_live_server_settings(display_id).await;
                if Self::is_wayland() {
                    self.sync_wayland_realized_geometry(display_id, true).await;
                }
                restart_ok = self.capture_of(display_id).is_some();
            }
        }
        if !restart_ok {
            warn!(target: "ws", "Rate-control restart failed for '{display_id}'; falling back to full reconfiguration.");
            self.reconfigure_displays().await;
        } else if self.layout_requested() {
            self.reconfigure_displays().await;
        }
    }

    /// `_crf`: live CRF, riding the tunables path like `SETTINGS`.
    pub async fn handle_opcode_crf(&self, crf: i64, display_id: &str) {
        let Some(sanitized) = sanitize("video_crf", Some(&json!(crf)))
            .as_ref()
            .and_then(json_i64)
        else {
            return;
        };
        let layout = {
            let mut st = self.st.lock();
            if let Some(d) = st.displays.get_mut(display_id) {
                d.video_crf = sanitized;
            }
            st.layouts.get(display_id).copied()
        };
        if let (Some(capture), Some(layout)) = (self.capture_of(display_id), layout) {
            let Some(fresh) = self.capture_settings(display_id, layout) else {
                return;
            };
            match capture.update_tunables(&fresh) {
                Ok(()) => {
                    self.track_capture(display_id, |cs| *cs = fresh);
                    info!(target: "ws", "Applied CRF live via '_crf': {sanitized} for '{display_id}'");
                }
                Err(e) => warn!(target: "ws", "Live CRF update failed for '{display_id}' ({e})."),
            }
        }
    }

    /// Compose the cursor into the captured video instead of the client-drawn overlay, on every
    /// display's capture: `SET_NATIVE_CURSOR_RENDERING` and `p,N` are one tunable.
    /// It is a live tunable, as it is to the WebRTC pipeline: a page takes and releases pointer
    /// lock with it, and a reconfiguration would set every display's encoder up again each time,
    /// a hardware encoder showing broken frames until its references refill. A capture that
    /// cannot take it live is reconfigured as before.
    /// The cursor stays in the picture while any page asks for it.
    pub async fn set_native_cursor_rendering(&self, page: ClientId, asked: bool) {
        let (enabled, running): (bool, Vec<String>) = {
            let mut st = self.st.lock();
            if asked {
                st.cursor_pages.insert(page);
            } else {
                st.cursor_pages.remove(&page);
            }
            let enabled = !st.cursor_pages.is_empty();
            if st.capture_cursor == enabled {
                debug!(target: "ws", "Native cursor rendering: value {enabled} is already set.");
                return;
            }
            st.capture_cursor = enabled;
            (enabled, st.instances.keys().cloned().collect())
        };
        let mut failed = false;
        for display_id in running {
            let Some(capture) = self.capture_of(&display_id) else {
                continue;
            };
            self.track_capture(&display_id, |cs| cs.capture_cursor = enabled);
            let cs = self
                .st
                .lock()
                .instances
                .get(&display_id)
                .map(|i| i.settings.clone());
            if let Some(cs) = cs
                && let Err(e) = capture.update_tunables(&cs)
            {
                warn!(target: "ws", "Cursor rendering could not change live for '{display_id}' ({e}).");
                failed = true;
            }
        }
        if failed {
            info!(target: "ws", "Cursor rendering changed, triggering display reconfiguration.");
            self.reconfigure_displays().await;
        } else {
            info!(target: "ws", "Cursor rendering changed live: composited into the picture {enabled}.");
        }
    }

    /// `vp`: where a display's page draws its stream on the user's desktop, rebroadcast with the
    /// layout, since a page maps a drag that crossed onto a neighbor through the neighbor's box
    /// rather than off its own edge: only the browser knows those origins. Ignored for an unknown
    /// display or an impossible box, and floored, since one box is a broadcast to every client.
    pub async fn set_client_stream_box(
        &self,
        display_id: &str,
        ox: f64,
        oy: f64,
        sx: f64,
        sy: f64,
    ) {
        {
            let mut st = self.st.lock();
            if !st.layouts.contains_key(display_id) {
                return;
            }
            let Some(d) = st.displays.get_mut(display_id) else {
                return;
            };
            if !((0.05..=100.0).contains(&sx) && (0.05..=100.0).contains(&sy)) {
                return;
            }
            if !(ox.abs() <= 100000.0 && oy.abs() <= 100000.0) {
                return;
            }
            let stream_box = (ox, oy, sx, sy);
            if d.client_stream_box == Some(stream_box) {
                return;
            }
            let at = now();
            if at - d.client_stream_box_at < 0.2 {
                return;
            }
            d.client_stream_box_at = at;
            d.client_stream_box = Some(stream_box);
        }
        self.broadcast_display_config().await;
    }

    /// `s,`: a client DPI sync. The desktop property is integral and bounded by the declared
    /// span, and an operator-set DPI governs over any client's; X11 takes one DPI for the
    /// session, on Wayland the display's own screen takes it. A sync ahead of the initial
    /// `SETTINGS`, which carries the DPI, is left to it.
    pub async fn handle_scaling(&self, dpi: f64, display_id: &str) {
        if !*self.settings_received.borrow() {
            debug!(target: "ws", "Ignoring DPI sync received before initial SETTINGS.");
            return;
        }
        let dpi = (dpi.round() as i64).clamp(96, 288) as i32;
        if let Some(reason) = crate::display::dpi_fixed() {
            info!(target: "ws", "Ignoring client DPI sync: {reason}.");
            return;
        }
        let wayland = Self::is_wayland();
        if !wayland {
            if !crate::display::accepts_dpi_sync(false, display_id) {
                info!(target: "ws", "Ignoring DPI {dpi} from '{display_id}': the desktop DPI follows the primary display.");
                return;
            }
            if self.deps.display.set_dpi(dpi).await {
                info!(target: "ws", "Successfully set DPI to {dpi}");
            } else if !self.deps.display.remote() {
                error!(target: "ws", "Failed to set DPI to {dpi}");
                return;
            }
            self.update_cursor_cap(f64::from(dpi));
        } else {
            if display_id == PRIMARY_DISPLAY {
                self.update_cursor_cap(f64::from(dpi));
            }
            self.realize_wayland_display_dpi(display_id, dpi).await;
        }
        if let Some(d) = self.st.lock().displays.get_mut(display_id) {
            d.scaling_dpi = Some(dpi.to_string());
        }
        self.apply_cursor_size_for_dpi(f64::from(dpi), display_id, wayland)
            .await;
    }

    /// The cursor size a DPI change implies, using the Wayland default (24 pt) when unset so
    /// compositor-rendered named cursors stay at the same physical scale as HiDPI surface cursors.
    async fn apply_cursor_size_for_dpi(&self, dpi: f64, display_id: &str, wayland: bool) {
        let configured = settings().cursor_size();
        let base = if configured > 0 {
            configured as i32
        } else if wayland {
            24
        } else {
            return;
        };
        let size = cursor_size_for_dpi(dpi, base);
        if wayland {
            if display_id == PRIMARY_DISPLAY
                && !self.deps.display.wayland_set_cursor_size(size).await
            {
                warn!(target: "ws", "Wayland compositor refused cursor size {size}.");
            }
        } else if !self.deps.display.set_cursor_size(size).await {
            error!(target: "ws", "Failed to set cursor size to {size}");
        }
    }

    /// Scale the remote-cursor delivery cap with a new DPI, on both backends: running captures
    /// take it live through the tunables path, later starts through `CaptureSettings`.
    fn update_cursor_cap(&self, dpi: f64) {
        let Some(input) = self.input() else {
            return;
        };
        input.set_system_dpi(dpi);
        let cap = input.cursor_size_cap();
        let running: Vec<String> = self.st.lock().instances.keys().cloned().collect();
        for display_id in running {
            let Some(capture) = self.capture_of(&display_id) else {
                continue;
            };
            self.track_capture(&display_id, |cs| cs.cursor_size_cap = cap);
            let cs = self
                .st
                .lock()
                .instances
                .get(&display_id)
                .map(|i| i.settings.clone());
            if let Some(cs) = cs
                && let Err(e) = capture.update_tunables(&cs)
            {
                debug!(target: "ws", "Live cursor cap update skipped for '{display_id}': {e}");
            }
        }
    }

    /// The DPI a display's page asked for, else the configured default.
    fn display_dpi(&self, display_id: &str) -> String {
        self.st
            .lock()
            .displays
            .get(display_id)
            .and_then(|d| d.scaling_dpi.clone())
            .unwrap_or_else(|| settings().scaling_dpi().to_string())
    }

    /// A session compositor was adopted after captures started: run the scale ladder again for
    /// every display, so the session takes the desktop DPI as its output scale and the capture
    /// output, which took it while the session was still starting, drops back to 1.0. Serialized
    /// against reconfiguration: the adoption can land during the pass that started the captures
    /// this restarts. `dpi` is the primary's; each other display re-applies its own.
    pub async fn resync_wayland_session_scale(&self, dpi: i32) {
        if !Self::is_wayland() || self.input().is_none() {
            return;
        }
        {
            let _guard = self.reconfigure_lock.lock().await;
            let ids: Vec<String> = self.st.lock().display_ids();
            for display_id in ids {
                let target = if display_id == PRIMARY_DISPLAY {
                    dpi
                } else {
                    let own = self.display_dpi(&display_id).trim().parse::<f64>();
                    own.map_or(96, |own| own as i32)
                };
                self.realize_wayland_display_dpi(&display_id, target).await;
            }
        }
        if self.layout_requested() {
            self.reconfigure_displays().await;
        }
    }

    /// Run the Wayland scale ladder for one display and restart its capture when the scale left
    /// for the capture output changed. A `STOP_VIDEO`'d display stays stopped.
    async fn realize_wayland_display_dpi(&self, display_id: &str, dpi: i32) {
        let size = self
            .st
            .lock()
            .displays
            .get(display_id)
            .map(|d| (d.width, d.height));
        let scale = self
            .deps
            .display
            .realize_wayland_dpi(&dpi.to_string(), display_id, size)
            .await;
        let layout = {
            let mut st = self.st.lock();
            let Some(d) = st.displays.get_mut(display_id) else {
                return;
            };
            if d.scale == scale {
                return;
            }
            d.scale = scale;
            if !d.video_active {
                return;
            }
            let Some(layout) = st.layouts.get(display_id).copied() else {
                return;
            };
            layout
        };
        info!(target: "ws", "Wayland: restarting capture at scale {scale} for {display_id}");
        self.stop_capture_for_display(display_id).await;
        if display_id == PRIMARY_DISPLAY {
            // The capture is a view over the primary's screen, and a capture start sizes the
            // view alone: the screen carries the scale itself.
            self.deps
                .display
                .wayland_size_screen(layout.w, layout.h, scale, false)
                .await;
        }
        self.start_capture_for_display(display_id, layout).await;
        self.start_backpressure_task(display_id);
        self.sync_wayland_realized_geometry(display_id, true).await;
    }

    /// `r,`: route a client resize once the displays have been laid out. The layout comes from
    /// an initial `SETTINGS`, and a client's own carries the geometry, so a resize ahead of it
    /// is left to it: waited for here, it would hold the loop that has to read that `SETTINGS`.
    pub async fn handle_resize(&self, resolution: &str, display_id: &str) {
        if !*self.settings_received.borrow() {
            debug!(target: "ws", "Ignoring resize request received before initial SETTINGS.");
            return;
        }
        debug!(target: "display", "Resize message for display '{display_id}': {resolution}");
        if display_id == PRIMARY_DISPLAY && !settings().enable_resize().on {
            warn!(target: "display", "Primary resize to {resolution} ignored: dynamic resizing disabled.");
            return;
        }
        if settings().manual_resolution().on {
            warn!(target: "display", "Client attempted to resize to {resolution} but server is in manual resolution mode. Request ignored.");
            return;
        }
        let Some(asked) = parse_resize_dims(resolution) else {
            error!(target: "display", "Invalid resize request: {resolution}. Ignoring.");
            return;
        };
        let (mut w, mut h) = asked;
        let lone_wayland = {
            let mut st = self.st.lock();
            let lone = st.displays.len() <= 1;
            let Some(d) = st.displays.get_mut(display_id) else {
                error!(target: "display", "Cannot resize: display_id '{display_id}' not found in connected clients.");
                return;
            };
            if d.force_aligned_resolution {
                (w, h) = align_dims_16(w, h);
            }
            if d.requested_size() == (w, h) {
                d.reask(asked, (w, h));
                debug!(target: "display", "Redundant resize request for {display_id} to {w}x{h}. No action.");
                return;
            }
            info!(target: "display", "Resize requested for display '{display_id}' with resolution: {w}x{h}");
            d.ask(asked, (w, h));
            if display_id == PRIMARY_DISPLAY {
                st.seeds.display_width = w;
                st.seeds.display_height = h;
            }
            Self::is_wayland() && display_id == PRIMARY_DISPLAY && lone
        };
        if lone_wayland && let Some(guard) = self.layout_turn() {
            self.resize_lone_wayland(display_id, w, h).await;
            drop(guard);
            if !self.layout_requested() {
                return;
            }
        }
        self.reconfigure_displays().await;
    }

    /// A lone Wayland display resizes its live capture in place, bracketed by the screen sizing
    /// the restart does not do: the capture is a view over screen 0 and pixelflux sizes only the
    /// view, so the screen is grown first, the geometry read back, and the screen fitted to it.
    /// A nested session's screen is its own compositor's, not the capture's: sizing only the
    /// capture leaves its applications laid out for the size the last DPI change realized, so it
    /// takes what was realized too, at the DPI the display holds. It runs in the layout's turn
    /// (`layout_turn`): a pass in flight laid the display out at the size it read when it
    /// began, so the resize is left to the pass that follows it.
    pub(crate) async fn resize_lone_wayland(&self, display_id: &str, w: i32, h: i32) {
        let scale = {
            let mut st = self.st.lock();
            if let Some(l) = st.layouts.get_mut(display_id) {
                l.w = w;
                l.h = h;
            }
            match st.displays.get_mut(display_id) {
                Some(d) => {
                    d.laid_out = Some((w, h));
                    d.scale
                }
                None => 1.0,
            }
        };
        self.deps
            .display
            .wayland_size_screen(w, h, scale, true)
            .await;
        let layout = Layout::new(0, 0, w, h);
        let resized = self
            .st
            .lock()
            .instances
            .get(display_id)
            .is_some_and(|i| (i.settings.width, i.settings.height) != (w, h));
        let anew = resized && self.asks_for_hardware_again(display_id);
        let alive = self
            .capture_of(display_id)
            .filter(|c| c.is_capturing() && !anew);
        let fresh = self.capture_settings(display_id, layout).map(|mut cs| {
            self.settle_depth_on_resize(display_id, &mut cs);
            cs
        });
        match (alive, fresh) {
            (Some(capture), Some(fresh)) => {
                let _guard = self.video_capture_lock.lock().await;
                let applied = fresh.clone();
                let result = tokio::task::spawn_blocking(move || capture.start(applied)).await;
                match result {
                    Ok(Ok(())) => self.track_capture(display_id, |cs| *cs = fresh),
                    Ok(Err(e)) => error!(target: "display", "Error during resize handling: {e}"),
                    Err(e) => error!(target: "display", "Error during resize handling: {e}"),
                }
            }
            _ => {
                self.stop_capture_for_display(display_id).await;
                self.start_capture_for_display(display_id, layout).await;
            }
        }
        self.sync_wayland_realized_geometry(display_id, true).await;
        let (rw, rh, dpi) = {
            let st = self.st.lock();
            match st.displays.get(display_id) {
                Some(d) => (d.width, d.height, d.scaling_dpi.clone()),
                None => (w, h, None),
            }
        };
        self.deps
            .display
            .wayland_size_screen(rw, rh, scale, false)
            .await;
        let dpi = dpi.unwrap_or_else(|| settings().scaling_dpi().to_string());
        self.deps
            .display
            .realize_wayland_dpi(&dpi, display_id, Some((rw, rh)))
            .await;
    }

    /// Whether a display's size is read back from its running capture: the compositor's output on
    /// Wayland, and another machine's screen.
    fn capture_says_size(&self) -> bool {
        Self::is_wayland() || self.deps.display.remote()
    }

    /// Reconcile a display's state with the compositor's realized geometry (it may even-mask
    /// dimensions or keep the old mode), the Wayland counterpart of X11's realized clamp. The
    /// read is a barrier too: answered only after any queued capture start finished. A size the
    /// page asked for after the pass laid its display out stays the display's request.
    pub(crate) async fn sync_wayland_realized_geometry(&self, display_id: &str, broadcast: bool) {
        if !self.capture_says_size() || !self.reg.lock().running.contains(display_id) {
            return;
        }
        let Some(capture) = self.capture_of(display_id) else {
            return;
        };
        let output = wayland_output_id(Some(display_id));
        let geom = tokio::task::spawn_blocking(move || capture.realized_geometry(output)).await;
        let (w, h, scale) = match geom {
            Ok(Ok(Some(g))) => g,
            // Another machine that is not up yet has no size, which is no fault of the read.
            Ok(Ok(None)) if self.deps.display.remote() => return,
            Ok(Ok(None)) => {
                warn!(target: "ws", "Wayland realized-geometry read for '{display_id}' timed out; state left unreconciled.");
                return;
            }
            Ok(Err(e)) => {
                warn!(target: "ws", "Wayland realized-geometry read failed for '{display_id}': {e}");
                return;
            }
            Err(e) => {
                warn!(target: "ws", "Wayland realized-geometry read failed for '{display_id}': {e}");
                return;
            }
        };
        if w <= 0 || h <= 0 {
            return;
        }
        {
            let mut st = self.st.lock();
            if let Some(d) = st.displays.get_mut(display_id) {
                if d.laid_out.is_none_or(|laid| laid == (d.width, d.height)) {
                    let held = (d.width, d.height);
                    if let Some(r) = d.request.as_mut().filter(|r| r.holds == held) {
                        r.holds = (w, h);
                    }
                    d.width = w;
                    d.height = h;
                    d.laid_out = Some((w, h));
                }
                if scale > 0.0 {
                    d.scale = scale;
                }
            }
            if let Some(l) = st.layouts.get_mut(display_id) {
                l.w = w;
                l.h = h;
            }
            if display_id == PRIMARY_DISPLAY {
                st.seeds.display_width = w;
                st.seeds.display_height = h;
            }
        }
        info!(target: "ws", "{}", realized_line(Self::is_wayland(), display_id, (w, h, scale)));
        if broadcast {
            self.broadcast_stream_resolution().await;
        }
    }

    // ---- what the pages are told -------------------------------------------------------------

    /// One text to `clients`, queued on each before this returns and watched off the caller:
    /// a page that stopped reading holds up neither the caller (a page's read loop among
    /// them) nor the other pages, and leaves the registry once its watch drops it.
    pub(crate) async fn tell(&self, clients: &[Arc<Client>], text: &str) {
        let delivered = broadcast_text(clients, text).await;
        let service = self.arc();
        self.runtime
            .spawn(async move { service.discard(&delivered.await) });
    }

    pub(crate) async fn tell_everyone(&self, text: &str) {
        let clients = self.clients();
        self.tell(&clients, text).await;
    }

    /// The `DISPLAY_CONFIG_UPDATE` body: the roster, the backend and whether it takes a touchpad's
    /// scroll as a finger's, a pen's pressure, tilt and eraser, fingers, or a gamepad's motion, and
    /// each laid-out display's rectangle, its client's CSS-to-remote scale, and the desktop box
    /// that client draws it in.
    pub(crate) fn display_config_payload(&self) -> Json {
        let finger_scroll = self.input().is_some_and(|i| i.finger_scroll_available());
        let pen = self.input().is_some_and(|i| i.pen_available());
        let touch = self.input().is_some_and(|i| i.touch_available());
        let gamepad_motion = self.input().is_some_and(|i| i.gamepad_motion_available());
        let st = self.st.lock();
        let mut layouts = Map::new();
        for (did, rect) in &st.layouts {
            let mut entry = Map::new();
            entry.insert("x".into(), json!(rect.x));
            entry.insert("y".into(), json!(rect.y));
            entry.insert("w".into(), json!(rect.w));
            entry.insert("h".into(), json!(rect.h));
            if let Some(d) = st.displays.get(did) {
                if let Some(scale) = d.client_scale {
                    entry.insert("scale".into(), json!(scale));
                }
                if let Some((ox, oy, sx, sy)) = d.client_stream_box {
                    entry.insert("originX".into(), json!(ox));
                    entry.insert("originY".into(), json!(oy));
                    entry.insert("scaleX".into(), json!(sx));
                    entry.insert("scaleY".into(), json!(sy));
                }
            }
            layouts.insert(did.clone(), Json::Object(entry));
        }
        let mut payload = json!({
            "type": "display_config_update",
            "displays": st.display_ids(),
            "wayland": Self::is_wayland(),
            "finger_scroll": finger_scroll,
            "pen": pen,
            "touch": touch,
            "gamepad_motion": gamepad_motion,
        });
        if !layouts.is_empty() {
            payload["layouts"] = Json::Object(layouts);
        }
        payload
    }

    pub(crate) async fn broadcast_display_config(&self) {
        let message = format!("DISPLAY_CONFIG_UPDATE,{}", self.display_config_payload());
        debug!(target: "ws", "Broadcasting display config update: {message}");
        self.tell_everyone(&message).await;
    }

    /// Update the realized stream resolution of `display_id` from an application-driven resize
    /// (for example a renderer changing internal scale) and broadcast `stream_resolution` to
    /// connected clients. The page's request ends there: the size is the application's now.
    pub async fn set_stream_resolution(&self, display_id: &str, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        let known = {
            let mut st = self.st.lock();
            let mut known = false;
            if let Some(d) = st.displays.get_mut(display_id) {
                d.width = width;
                d.height = height;
                d.request = None;
                known = true;
            }
            if let Some(layout) = st.layouts.get_mut(display_id) {
                layout.w = width;
                layout.h = height;
                known = true;
            }
            if display_id == PRIMARY_DISPLAY {
                st.seeds.display_width = width;
                st.seeds.display_height = height;
            }
            known
        };
        // Before any page has opened the display there is nobody to tell: the seeds carry the
        // size to the first one.
        if known {
            self.broadcast_stream_resolution().await;
        }
    }

    /// Send each display's realized resolution to the socket rendering that display, and the
    /// primary's to every remaining socket. The payload names its display: applying the
    /// primary's resolution on a secondary page rescales that page's canvas and input mapping.
    pub(crate) async fn broadcast_stream_resolution(&self) {
        let clients = self.clients();
        self.tell_stream_resolution(clients).await;
    }

    /// `broadcast_stream_resolution`, to `clients` alone.
    pub(crate) async fn tell_stream_resolution(&self, clients: Vec<Arc<Client>>) {
        let message_for = |did: &str, d: &DisplayState| {
            json!({"type": "stream_resolution", "width": d.width, "height": d.height, "displayId": did}).to_string()
        };
        let clients: Vec<(Arc<Client>, String)> = {
            let reg = self.reg.lock();
            let shown = |c: &Arc<Client>| reg.shown_to(c.id).to_string();
            clients
                .into_iter()
                .map(|c| {
                    let d = shown(&c);
                    (c, d)
                })
                .collect()
        };
        let (secondaries, primary) = {
            let st = self.st.lock();
            let secondaries: std::collections::HashMap<String, String> = st
                .displays
                .iter()
                .filter(|(did, d)| did.as_str() != PRIMARY_DISPLAY && d.width > 0 && d.height > 0)
                .map(|(did, d)| (did.clone(), message_for(did, d)))
                .collect();
            let primary = st
                .displays
                .get(PRIMARY_DISPLAY)
                .filter(|d| d.width > 0 && d.height > 0)
                .map(|d| message_for(PRIMARY_DISPLAY, d))
                .or_else(|| {
                    st.layouts
                        .get(PRIMARY_DISPLAY)
                        .filter(|l| l.w > 0 && l.h > 0)
                        .map(|l| {
                            json!({
                                "type": "stream_resolution",
                                "width": l.w,
                                "height": l.h,
                                "displayId": PRIMARY_DISPLAY
                            })
                            .to_string()
                        })
                });
            (secondaries, primary)
        };
        if secondaries.is_empty() && primary.is_none() {
            warn!(target: "ws", "Cannot broadcast stream resolution: no display has realized dimensions.");
            return;
        }
        for (client, shown) in clients {
            if let Some(message) = secondaries.get(&shown).or(primary.as_ref()) {
                self.tell(std::slice::from_ref(&client), message).await;
            }
        }
    }

    /// The client settings snapshot as it applies to one display: the boot payload patched with
    /// what the display streams with, since clients key their wire-format demux off its encoder,
    /// plus `ws_max_message_bytes`, `second_screen` and `ui_sidebar_show_apps` as effective
    /// availability, `gamepads_available` and `webcam_available` where the host has none, and
    /// `machine_trouble` where the display is another machine's whose picture is away.
    pub(crate) fn settings_payload_for_display(&self, display_id: &str) -> Map<String, Json> {
        let mut payload = settings().client_payload();
        let mut live = {
            let st = self.st.lock();
            let mut live = st.display_settings(display_id);
            if !live.contains_key("encoder") {
                live.insert("encoder".into(), json!(st.seeds.encoder));
            }
            live
        };
        live.retain(|k, _| STREAM_SETTINGS.contains(&k.as_str()));
        if let Some(packet) = self.deps.audio.fixed_packet_ms() {
            for (key, only) in [
                ("audio_codec", "opus"),
                ("audio_frame_duration_ms", &packet),
            ] {
                if let Some(Json::Object(entry)) = payload.get_mut(key) {
                    entry.insert("allowed".into(), json!([only]));
                }
            }
        }
        with_live_stream_settings(&mut payload, &live);
        payload.insert(
            "ws_max_message_bytes".into(),
            json!({"value": crate::settings::WS_MAX_MESSAGE_BYTES}),
        );
        // What a page offers for the host's monitors: only where the displays are those.
        if self.deps.display.host_monitors() {
            payload.insert("server_os".into(), json!({"value": "windows"}));
            // The numeric pad's keys are keys of their own there, whatever Num Lock says.
            payload.insert("keypad_keys".into(), json!({"value": true}));
            let count = self.st.lock().host_monitor_count.unwrap_or(1);
            payload.insert("display_count".into(), json!({"value": count}));
        }
        if self.input().is_some_and(|i| !i.gamepads_available()) {
            payload.insert("gamepads_available".into(), json!({"value": false}));
        }
        crate::webcam::tell_host_camera(&mut payload, crate::webcam::host_has_camera());
        if let Some(trouble) = self.deps.display.machine_trouble() {
            payload.insert("machine_trouble".into(), json!({"value": trouble}));
        }
        let limit = self.display_limit();
        if let Some(Json::Object(entry)) = payload.get_mut("max_displays") {
            entry.insert("value".into(), json!(limit));
        }
        let (available, _) = self.second_screen_availability();
        if !available
            && let Some(Json::Object(entry)) = payload.get_mut("second_screen")
            && entry.get("value") == Some(&Json::Bool(true))
        {
            entry.insert("value".into(), json!(false));
        }
        if self.input().is_some_and(|i| !i.apps_available())
            && let Some(Json::Object(entry)) = payload.get_mut("ui_sidebar_show_apps")
            && entry.get("value") == Some(&Json::Bool(true))
        {
            entry.insert("value".into(), json!(false));
        }
        payload
    }

    /// Re-announce server settings after a display changed its live encoder: every client,
    /// shared viewers included, must re-key its wire-format demux or it drops the new mode's
    /// chunks forever. Each display's socket gets its own, every remaining socket the primary's.
    pub(crate) async fn broadcast_live_server_settings(&self, display_id: &str) {
        let message_for = |did: &str| {
            json!({"type": "server_settings", "displayId": did, "settings": self.settings_payload_for_display(did)})
                .to_string()
        };
        let clients: Vec<(Arc<Client>, String)> = {
            let reg = self.reg.lock();
            let shown = |c: &Arc<Client>| reg.shown_to(c.id).to_string();
            reg.snapshot()
                .into_iter()
                .map(|c| {
                    let d = shown(&c);
                    (c, d)
                })
                .collect()
        };
        let mut messages = std::collections::HashMap::new();
        debug!(target: "ws", "Re-announcing live server settings after the '{display_id}' capture restart to {} client(s).", clients.len());
        for (client, shown) in clients {
            let message = messages
                .entry(shown)
                .or_insert_with_key(|display| message_for(display));
            self.tell(std::slice::from_ref(&client), message).await;
        }
    }

    /// Let every page connected now come back at once, its link about to be switched.
    pub fn expect_back(&self) {
        let mut pages = std::collections::HashMap::new();
        for client in self.clients() {
            *pages.entry(client.remote.ip()).or_insert(0) += 1;
        }
        self.st.lock().moving = (pages, now() + self.timings.reconnect_grace_s);
    }

    /// `vnc`: connect to the machine the display shows, which refused the last connection.
    pub(crate) async fn connect_machine_again(&self) {
        if self.deps.display.connect_again() {
            self.reconfigure_displays().await;
        }
        // Also where it was refused just as before, since the page waits for a word.
        self.tell_settings().await;
    }

    /// Announce the server's settings to every page, after a change that is no display's own.
    pub async fn tell_settings(&self) {
        self.broadcast_live_server_settings(PRIMARY_DISPLAY).await;
    }

    /// Tell pages what `display_id` streams with (`display_settings`): a page beside the owner
    /// holds it for its tab, as does the owner once another page's pick changed it.
    pub(crate) async fn tell_display_settings(&self, display_id: &str, sockets: &[ClientId]) {
        let clients: Vec<Arc<Client>> = {
            let reg = self.reg.lock();
            sockets
                .iter()
                .filter_map(|c| reg.clients.get(c).cloned())
                .collect()
        };
        if clients.is_empty() {
            return;
        }
        let settings = self.st.lock().display_settings(display_id);
        let message =
            json!({"type": "display_settings", "displayId": display_id, "settings": settings})
                .to_string();
        self.tell(&clients, &message).await;
    }

    /// Whether this session can attach a second display.
    pub(crate) fn second_screen_availability(&self) -> (bool, String) {
        let host = {
            let s = settings();
            if !s.second_screen().on {
                return (false, "Second screens are disabled on this server.".into());
            }
            if self.deps.display.remote() {
                return (false, crate::remote::ONE_DISPLAY.into());
            }
            let bounded = !self.deps.display.host_monitors() || s.was_provided("max_displays");
            if bounded && s.max_displays() < 2 {
                return (false, display_refusal(1));
            }
            if !s.wayland().on
                && !self.deps.display.host_monitors()
                && crate::display::active_agent_screen_rect(
                    false,
                    false,
                    self.deps.display.remote(),
                )
                .is_some()
                && self.display_limit() < 2
            {
                return (false, display_refusal(1));
            }
            if !s.wayland().on {
                return (true, String::new());
            }
            !s.wayland_host_display().trim().is_empty()
        };
        if host {
            return match self.st.lock().host_output_capacity {
                Some(capacity) if capacity >= 2 => (true, String::new()),
                Some(capacity) if capacity >= 0 => (
                    false,
                    "The host compositor has a single output, so a second display has nothing to capture.".into(),
                ),
                _ => (false, "The host compositor's outputs are not known yet.".into()),
            };
        }
        if self.input().is_none() {
            return (false, "The input system is not up yet.".into());
        }
        self.deps.display.session_screen_capability()
    }

    /// How many displays this session may have now, the primary counted.
    fn display_limit(&self) -> usize {
        let monitors = self.deps.display.host_monitors();
        let host = {
            let st = self.st.lock();
            if monitors {
                st.host_monitor_count
            } else {
                st.host_output_capacity
                    .and_then(|count| usize::try_from(count).ok())
            }
        };
        display_limit(host, monitors)
    }

    /// Admit `client` to `display_id` ([`admit_display`]): the place it is given counts while its
    /// page is seated, and then as the display itself. One within its reconnect grace still
    /// counts, since it is still laid out. The monitors of a Windows host are counted only while a
    /// page streams them, and only against a limit the operator set; how many there may be at all
    /// follows from the host's own ([`admit_monitor`]).
    ///
    /// # Errors
    /// What the page is told where the session is full.
    pub(crate) fn admit(
        self: &Arc<Self>,
        client: ClientId,
        display_id: &str,
    ) -> Result<DisplayPlace, String> {
        let monitors = self.deps.display.host_monitors();
        let bounded = !monitors || settings().was_provided("max_displays");
        let limit = self.display_limit();
        let owned: HashSet<String> = {
            let reg = self.reg.lock();
            let others = reg.owners.iter().filter(|(_, owner)| **owner != client);
            others.map(|(id, _)| id.clone()).collect()
        };
        let mut st = self.st.lock();
        if monitors {
            let there = st.displays.keys().chain(st.arriving.iter());
            admit_monitor(display_id, there, st.host_monitor_count)?;
        }
        if bounded {
            let there = st.displays.keys();
            let there = there.filter(|id| !monitors || owned.contains(*id));
            admit_display(display_id, there.chain(st.arriving.iter()), limit)?;
        }
        st.arriving.push(display_id.to_string());
        Ok(DisplayPlace {
            service: self.clone(),
            display_id: display_id.to_string(),
        })
    }

    /// Re-read what bounds a second display on this backend; whether the answer changed.
    pub(crate) async fn refresh_second_screen_capacity(&self) -> bool {
        if !Self::is_wayland() {
            let Some(count) = self.deps.display.host_monitor_count().await else {
                return false;
            };
            let known = self.st.lock().host_monitor_count.replace(count);
            return known != Some(count);
        }
        if settings().wayland_host_display().trim().is_empty() {
            let before = self.deps.display.session_screen_capability().0;
            let fresh = self.deps.display.probe_session_screen_capability().await;
            return fresh.0 != before;
        }
        let capacity = self.deps.display.host_output_capacity().await;
        let Some(capacity) = capacity else {
            return false;
        };
        let mut st = self.st.lock();
        let changed = st.host_output_capacity != Some(capacity);
        st.host_output_capacity = Some(capacity);
        changed
    }

    /// Re-read what backs a second display and re-announce the settings, so every page shows
    /// the offer the session allows now.
    pub async fn republish_second_screen(&self) {
        self.refresh_second_screen_capacity().await;
        self.broadcast_live_server_settings(PRIMARY_DISPLAY).await;
    }

    /// The host's monitors changed: the displays past the last one go, the rest are laid out anew,
    /// and every page is told how many there are.
    pub async fn refresh_after_display_change(&self) {
        self.refresh_second_screen_capacity().await;
        let gone = {
            let st = self.st.lock();
            displays_without_monitor(st.displays.keys(), st.host_monitor_count.unwrap_or(0))
        };
        for display_id in gone {
            self.drop_display(
                &display_id,
                "The host no longer has this display.",
                "Display removed",
            )
            .await;
        }
        self.reconfigure_displays().await;
        self.broadcast_live_server_settings(PRIMARY_DISPLAY).await;
    }

    /// The cached or freshly read cursor payload, for a late joiner.
    pub(crate) async fn refresh_cursor_cache(&self) -> Option<Json> {
        if let Some(input) = self.input()
            && let Some(cursor) = input.current_cursor().await
        {
            self.st.lock().last_cursor = Some(cursor.clone());
            return Some(cursor);
        }
        self.st.lock().last_cursor.clone()
    }

    /// Send the current cursor image to one client, at connect, on resume, and to a new holder.
    pub(crate) async fn send_current_cursor(&self, client: &Client) {
        if let Some(cursor) = self.refresh_cursor_cache().await {
            debug!(target: "ws", "Sending current cursor to client {}", client.remote);
            client.reply(Frame::text(format!("cursor,{cursor}")));
        }
    }

    /// Tell one client where the focused text field's caret is, at connect, where the session
    /// reports a caret.
    pub(crate) fn send_current_caret(&self, client: &Client) {
        let Some(caret) = self.input().and_then(|input| input.current_caret()) else {
            return;
        };
        client.reply(Frame::text(format!("system,{}", json!({"action": caret}))));
    }

    /// Broadcast a cursor change from pixelflux's cursor thread, cached for late joiners.
    /// A page still being sent one gets the newest after it ([`CursorTurn`]).
    ///
    /// [`CursorTurn`]: crate::input::cursor::CursorTurn
    pub fn send_cursor_data(&self, payload: Json) {
        let cursor: Arc<str> = format!("cursor,{payload}").into();
        self.st.lock().last_cursor = Some(payload);
        for client in self.clients() {
            if !client.cursor.begin(&cursor) {
                continue;
            }
            let (service, mut next) = (self.arc(), Some(cursor.clone()));
            self.runtime.spawn(async move {
                while let Some(cursor) = next {
                    if crate::ws::client::send_text_to(&client, &cursor, true)
                        .await
                        .is_err()
                    {
                        service.discard(&[client.id]);
                        return;
                    }
                    next = client.cursor.next();
                }
            });
        }
    }

    /// Send a system action to one connection, or to every one for none (`command_error,...`,
    /// `apps_job,...`, `rumble,...`, `pointer,...`).
    pub fn send_system_action(&self, action: &str, conn: Option<ClientId>) {
        let message = format!("system,{}", json!({"action": action}));
        let service = self.arc();
        self.runtime.spawn(async move {
            match conn {
                Some(id) => {
                    if let Some(client) = service.client(id) {
                        service.tell(&[client], &message).await;
                    }
                }
                None => service.tell_everyone(&message).await,
            }
        });
    }

    /// The primary display's controller pages, and those that have yet to say their display.
    pub fn controller_targets(&self) -> Vec<Arc<Client>> {
        let reg = self.reg.lock();
        let secondary = reg.secondary_owners();
        reg.clients
            .values()
            .filter(|c| !secondary.contains(&c.id) && !c.is_viewer())
            .cloned()
            .collect()
    }

    /// Tell every controller page `kind` with its `payload` ([`announcement`]); how many were
    /// told. One that has yet to say its display counts, though it is told what still waits only
    /// as it says the primary (`Connection::handle_settings`), so a second display's page learns
    /// nothing and a file dialog waits for a page that is connecting. Returns at once.
    pub fn announce(&self, kind: &str, payload: Json) -> usize {
        let mut targets = self.controller_targets();
        let told = targets.len();
        targets.retain(|c| c.renders_primary());
        let message = announcement(kind, payload);
        let service = self.arc();
        self.runtime
            .spawn(async move { service.tell(&targets, &message).await });
        told
    }

    /// The pages on this transport for `/api/sessions`, each with the round trip measured now:
    /// one ping per socket, answered by the socket's own message loop within a second.
    pub async fn sessions(&self) -> Vec<Json> {
        let clients = self.clients();
        let before: Vec<u64> = clients
            .iter()
            .map(|c| {
                let seq = c.uplink.lock().seq;
                c.ping_behind();
                seq
            })
            .collect();
        let deadline = now() + 1.0;
        while now() < deadline
            && clients
                .iter()
                .zip(&before)
                .any(|(c, seq)| !c.closed() && c.uplink.lock().seq == *seq)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shown: std::collections::HashMap<ClientId, String> = {
            let reg = self.reg.lock();
            clients
                .iter()
                .map(|c| (c.id, reg.shown_to(c.id).to_string()))
                .collect()
        };
        clients
            .iter()
            .map(|c| {
                let perms = c.perms();
                let display = shown.get(&c.id).map_or(PRIMARY_DISPLAY, String::as_str);
                let connected_at = (perms.connected_at > 0.0).then(|| rfc3339(perms.connected_at));
                json!({"id": perms.id, "transport": c.mode(), "role": perms.role, "slot": perms.slot,
                       "display": display, "connected_at": connected_at, "rtt_ms": c.rtt_ms()})
            })
            .collect()
    }

    /// Close the page `id` names; its handler then cleans up. False when none is connected.
    pub async fn disconnect_session(&self, id: &str) -> bool {
        let client = self.clients().into_iter().find(|c| c.perms().id == id);
        match client {
            Some(client) => {
                client.close(1001, "Disconnected by the operator").await;
                true
            }
            None => false,
        }
    }

    /// Every connected socket's ping clock with its token and address, for the supervisor's
    /// upload gauge.
    pub fn uplink_sessions(&self) -> Vec<crate::files::pacing::UplinkSession> {
        self.clients()
            .into_iter()
            .map(|c| crate::files::pacing::UplinkSession {
                clock: c.uplink_clock(),
                token: c.token(),
                remote: Some(c.remote.ip()),
            })
            .collect()
    }

    // ---- token reconciliation ---------------------------------------------------------------

    /// Whether the table still gives `token` the role it `granted` its socket as that connected.
    pub(crate) fn holds_role(&self, token: &str, granted: Role) -> bool {
        self.deps
            .tokens
            .lookup(token)
            .is_some_and(|entry| Role::of(&entry.role) == granted)
    }

    /// Reconcile live connections against the current token table: a socket whose token
    /// vanished or whose role changed is closed 4002, a slot-only change is pushed as
    /// `ROLE_UPDATE` with the lost slots released, and every surviving tokened socket is
    /// re-sent `MK_ACCESS`, with a cursor for the holder.
    ///
    /// Every socket to be closed is marked revoked before the first one is waited on, so what
    /// its page still sends is dropped however long another socket's close takes.
    pub async fn reconcile_clients(&self) {
        let clients = self.clients();
        for client in &clients {
            let perms = client.perms();
            let Some(token) = perms.token.as_deref() else {
                continue;
            };
            if !self.holds_role(token, perms.granted) {
                client.revoke();
                self.deps.places.give_up(&client.id.to_string());
                if let Some(input) = self.input() {
                    input.withdraw_windows(client.id);
                }
            }
        }
        for client in clients {
            if client.closed() {
                continue;
            }
            let perms = client.perms();
            let Some(token) = perms.token.clone() else {
                continue;
            };
            let Some(entry) = self.deps.tokens.lookup(&token) else {
                info!(target: "ws", "Disconnecting client {} due to: Token revoked", client.remote);
                client.close(4002, "Token revoked").await;
                continue;
            };
            if perms.granted != Role::of(&entry.role) {
                info!(target: "ws", "Disconnecting client {} due to: Permissions changed significantly", client.remote);
                client
                    .close(4002, "Permissions changed significantly")
                    .await;
                continue;
            }
            if perms.slot != entry.slot {
                info!(target: "ws", "Updating client {} for slot change: {} -> {}", client.remote, perms.slot, entry.slot);
                let new_slots = crate::gamepad::token_slots(&entry.slot);
                let lost: Vec<u32> = crate::gamepad::token_slots(&perms.slot)
                    .into_iter()
                    .filter(|s| !new_slots.contains(s))
                    .map(u32::from)
                    .collect();
                if !lost.is_empty()
                    && let Some(input) = self.input()
                {
                    input.release_gamepad_slots_for_conn(client.id, &lost).await;
                }
                let update = format!(
                    "ROLE_UPDATE,{}",
                    json!({"role": perms.role, "slot": entry.slot})
                );
                if client.send(Frame::text(update)).await.is_ok() {
                    let mut updated = perms.clone();
                    updated.slot = entry.slot.clone();
                    client.set_perms(updated);
                } else {
                    warn!(target: "ws", "Could not send role update to {}, connection closed.", client.remote);
                }
            }
            let access = self.mk_access_verdict(&client);
            if !access && let Some(input) = self.input() {
                input.release_midi_for_conn(client.id);
                input.withdraw_windows(client.id);
            }
            let verdict = if access { "MK_ACCESS,1" } else { "MK_ACCESS,0" };
            if client.send(Frame::text(verdict)).await.is_ok() && access {
                self.send_current_cursor(&client).await;
            }
        }
    }

    // ---- settings ------------------------------------------------------------------------------

    /// A later `SETTINGS` from a controller beside the primary's owner. What its user picked of
    /// the stream applies to the display where both pages hold full permissions, and the
    /// display's pages are told; the rest follows the owner, and the page is told what that is.
    pub(crate) async fn take_pick_beside_owner(&self, client: &Arc<Client>, s: &ClientSettings) {
        let picks: Vec<&str> = s
            .picked
            .iter()
            .map(String::as_str)
            .filter(|k| STREAM_SETTINGS.contains(k) && s.carries(k))
            .collect();
        let owner = {
            let reg = self.reg.lock();
            reg.owners
                .get(PRIMARY_DISPLAY)
                .and_then(|o| reg.clients.get(o).cloned())
        };
        let permitted = !picks.is_empty()
            && self.holds_full_control(client)
            && owner.as_ref().is_some_and(|o| self.holds_full_control(o));
        let Some(owner) = owner.filter(|_| permitted) else {
            self.tell_display_settings(PRIMARY_DISPLAY, &[client.id])
                .await;
            return;
        };
        let mut sorted = picks.clone();
        sorted.sort_unstable();
        info!(target: "ws", "Applying {} picked by the controller beside the owner of 'primary'.", sorted.join(", "));
        // Every other key as a payload that does not carry it: what the owner's page sends of
        // the display's geometry stays as it was.
        let mut applied = s.picks_only(&picks, PRIMARY_DISPLAY);
        if picks.contains(&"encoder") {
            applied.encoder_fallback = s.encoder_fallback;
        }
        self.apply_client_settings(client, applied, false).await;
        let mut told = vec![owner.id];
        told.extend(self.reg.lock().co_controllers.iter().map(|(c, _)| *c));
        self.tell_display_settings(PRIMARY_DISPLAY, &told).await;
    }

    /// What the page's `SETTINGS` sizes its display to: the server's manual resolution; with
    /// dynamic resizing disabled, the primary's current size whatever the page asks for; else
    /// the page's manual size, or on its first `SETTINGS` its window. Whether the size kept is
    /// the desktop's own, which alignment would resize.
    async fn resolve_target_geometry(
        &self,
        s: &ClientSettings,
        initial: bool,
    ) -> (Option<i64>, Option<i64>, bool) {
        let display_id = s.display_id.as_str();
        let (server_manual, manual_w, manual_h, resize) = {
            let c = settings();
            (
                c.manual_resolution().on,
                c.manual_width(),
                c.manual_height(),
                c.enable_resize().on,
            )
        };
        let client_manual = s.manual_resolution.map(Json::Bool);
        let wants_manual = sanitize("manual_resolution", client_manual.as_ref())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if server_manual {
            debug!(target: "ws", "Server override is active. Forcing manual resolution from server configuration for display '{display_id}'.");
            info!(target: "ws", "Server override: Applying manual resolution {manual_w}x{manual_h}.");
            return (Some(manual_w), Some(manual_h), false);
        }
        if display_id == PRIMARY_DISPLAY && !resize {
            let asked = if wants_manual {
                format!(
                    "manual resolution {}x{}",
                    opt(s.manual_width),
                    opt(s.manual_height)
                )
            } else {
                format!(
                    "initial size {}x{}",
                    opt(s.initial_client_width),
                    opt(s.initial_client_height)
                )
            };
            if initial {
                let current = self.current_primary_geometry().await;
                let kept = current
                    .map(|(w, h)| format!("{w}x{h}"))
                    .unwrap_or_else(|| "its current size".into());
                info!(target: "ws", "Primary {asked} ignored: dynamic resizing disabled; keeping the desktop at {kept}.");
                return (
                    current.map(|c| i64::from(c.0)),
                    current.map(|c| i64::from(c.1)),
                    true,
                );
            }
            if wants_manual {
                debug!(target: "ws", "Primary {asked} ignored: dynamic resizing disabled.");
            }
            return (None, None, true);
        }
        if wants_manual {
            info!(target: "ws", "Client has requested manual resolution mode for display '{display_id}'.");
            let w = sanitize("manual_width", s.manual_width.map(Json::from).as_ref())
                .as_ref()
                .and_then(json_i64);
            let h = sanitize("manual_height", s.manual_height.map(Json::from).as_ref())
                .as_ref()
                .and_then(json_i64);
            return (w, h, false);
        }
        if initial {
            // Client dimensions must not reach the X server unbounded.
            let w = s.initial_client_width.map(|v| v.clamp(1, 7680));
            let h = s.initial_client_height.map(|v| v.clamp(1, 4320));
            return (w, h, false);
        }
        (None, None, false)
    }

    /// The primary display's size as the server realizes it right now: the primary's rectangle
    /// of an extended layout while a secondary is connected, else the root or the screen, read
    /// live, so a desktop resized between connections is streamed at its new size.
    async fn current_primary_geometry(&self) -> Option<(i32, i32)> {
        {
            let st = self.st.lock();
            if let Some(l) = st.layouts.get(PRIMARY_DISPLAY)
                && l.w > 0
                && l.h > 0
                && st.displays.keys().any(|d| d != PRIMARY_DISPLAY)
            {
                return Some((l.w, l.h));
            }
        }
        if Self::is_wayland() {
            let capture = self.ensure_persistent_capture(PRIMARY_DISPLAY);
            let output = wayland_output_id(Some(PRIMARY_DISPLAY));
            let geom = tokio::task::spawn_blocking(move || capture.realized_geometry(output)).await;
            return match geom {
                Ok(Ok(Some((w, h, _)))) if w > 0 && h > 0 => Some((w, h)),
                _ => None,
            };
        }
        if self.deps.display.host_monitors() || self.deps.display.remote() {
            return self
                .deps
                .display
                .current_root_size()
                .await
                .filter(|(w, h)| *w > 0 && *h > 0);
        }
        self.x11_primary_bounds().await
    }

    /// Active realized local-X11 `--agent-screen` rectangle `(x, y, w, h)`, `None` on Wayland,
    /// host monitors, remote machines, or when no agent screen is realized.
    fn agent_screen_rect(&self) -> Option<crate::display::Rect> {
        crate::display::active_agent_screen_rect(
            Self::is_wayland(),
            self.deps.display.host_monitors(),
            self.deps.display.remote(),
        )
    }

    /// Primary display's own `(w, h)` on X11, cropped of any `--agent-screen` extension so
    /// single-display captures never adopt the union root framebuffer.
    async fn x11_primary_bounds(&self) -> Option<(i32, i32)> {
        let agent = self.agent_screen_rect();
        if agent.is_some()
            && let Some((pw, ph)) = crate::display::primary_crtc_size().await
            && pw > 0
            && ph > 0
        {
            return Some((pw, ph));
        }
        self.deps
            .display
            .current_root_size()
            .await
            .map(|root| crate::display::crop_root_for_agent_screen(root, agent))
            .filter(|(w, h)| *w > 0 && *h > 0)
    }

    /// Sanitize and apply one controller's `SETTINGS` to its display.
    ///
    /// Under the reconfigure lock: resolves the geometry, stores sanitized per-display tunables
    /// for the keys the payload carries (a primary's also become session seeds, save an encoder
    /// the page fell back to, which stays that page's), applies the DPI, cursor, and keyboard
    /// side effects and the primary's color scheme, and applies video changes live where possible; only structural switches
    /// restart the display's capture. A dimensional or initial change runs a full reconfigure
    /// after the lock is released. A payload carrying no position keeps the display's: a late
    /// partial `SETTINGS` from a secondary is no move.
    pub(crate) async fn apply_client_settings(
        &self,
        client: &Arc<Client>,
        s: ClientSettings,
        initial: bool,
    ) {
        if client.is_viewer() {
            debug!(target: "ws", "Ignoring SETTINGS payload from viewer {}.", client.remote);
            return;
        }
        let display_id = s.display_id.clone();
        let did = display_id.as_str();
        if !self.st.lock().displays.contains_key(did) {
            error!(target: "ws", "Cannot apply settings for unknown display_id '{did}'");
            return;
        }
        debug!(target: "ws", "Applying and sanitizing client settings for '{did}' (initial={initial})");
        let mut s = s;
        let mut fallback_reset = false;
        let guard = self.reconfigure_lock.lock().await;
        // A controller arriving without an encoder of its own is not left on the one another
        // page fell back to.
        {
            let st = self.st.lock();
            if initial
                && s.encoder.is_none()
                && st.displays.get(did).is_some_and(|d| d.encoder_fallback)
            {
                fallback_reset = true;
                s.encoder = Some(st.seeds.encoder.clone());
            }
        }
        let (target_w, target_h, keeps_geometry) = self.resolve_target_geometry(&s, initial).await;
        let server_manual = settings().manual_resolution().on;
        let server_aligned = settings().force_aligned_resolution().on;
        let (old_params, old_dpi, dimensional_change, client_scale_changed, new_dpi) = {
            let mut st = self.st.lock();
            let seeds_view = st.seeds.clone();
            let Some(d) = st.displays.get_mut(did) else {
                return;
            };
            let old_params = d.video_params();
            let old_dpi = d.scaling_dpi.clone();
            // A size the payload does not carry is the page's last request, never what was
            // realized of it, except where the desktop keeps its own geometry.
            let standing = d.standing().filter(|_| !keeps_geometry);
            let (from_w, from_h) = standing.map_or((d.width, d.height), |r| r.asked);
            let mut w = target_w
                .map(|v| v as i32)
                .filter(|v| *v > 0)
                .unwrap_or(if from_w > 0 { from_w } else { 1024 });
            let mut h = target_h
                .map(|v| v as i32)
                .filter(|v| *v > 0)
                .unwrap_or(if from_h > 0 { from_h } else { 768 });
            let asked = (w, h);
            w -= w % 2;
            h -= h % 2;
            if let Some(v) = s.force_aligned_resolution {
                d.force_aligned_resolution = sanitize("force_aligned_resolution", Some(&json!(v)))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(d.force_aligned_resolution);
            }
            let align = if server_manual {
                server_aligned
            } else if keeps_geometry {
                false
            } else {
                d.force_aligned_resolution
            };
            if align {
                (w, h) = align_dims_16(w, h);
            }
            let resolution_changed = (w, h) != standing.map_or((d.width, d.height), |r| r.size);
            let position_changed = s
                .display_position
                .as_ref()
                .is_some_and(|p| *p != d.position);
            if resolution_changed || position_changed {
                d.ask(asked, (w, h));
                if let Some(p) = &s.display_position {
                    d.position.clone_from(p);
                }
            } else {
                d.reask(asked, (w, h));
            }
            if keeps_geometry {
                d.request = None;
            }
            let mut scale_changed = false;
            if let Some(scale) = s.display_scale
                && (0.05..=100.0).contains(&scale)
                && d.client_scale != Some(scale)
            {
                d.client_scale = Some(scale);
                scale_changed = true;
            }
            store_stream_settings(d, &s, &seeds_view);
            let dpi_override = crate::display::dpi_fixed();
            let wanted = match s.scaling_dpi {
                Some(v) => sanitize("scaling_dpi", Some(&json!(v)))
                    .and_then(|v| v.as_str().map(str::to_string)),
                None => old_dpi.clone(),
            };
            let new_dpi = if let Some(reason) = dpi_override {
                if wanted.is_some() && wanted != old_dpi {
                    info!(target: "ws", "Ignoring client DPI sync: {reason}.");
                }
                old_dpi.clone()
            } else if !Self::is_wayland() && did != PRIMARY_DISPLAY && wanted != old_dpi {
                // X11 has one DPI, and every page derives its own from the screen it is shown
                // on: the primary's page owns it.
                info!(target: "ws", "Ignoring DPI {} from '{did}': the desktop DPI follows the primary display.",
                    wanted.as_deref().unwrap_or("none"));
                old_dpi.clone()
            } else {
                wanted
            };
            let snapshot = d.clone();
            if did == PRIMARY_DISPLAY {
                if resolution_changed || position_changed {
                    st.seeds.display_width = w;
                    st.seeds.display_height = h;
                }
                seed_session(&mut st.seeds, &snapshot, &s, fallback_reset);
            }
            (
                old_params,
                old_dpi,
                resolution_changed || position_changed,
                scale_changed,
                new_dpi,
            )
        };
        if let Some(bps) = s.audio_bitrate
            && let Some(value) = sanitize("audio_bitrate", Some(&json!(bps)))
                .as_ref()
                .and_then(json_i64)
        {
            self.st.lock().seeds.audio_bitrate = value;
            self.deps.audio.set_bitrate(value as i32);
        }
        if did == PRIMARY_DISPLAY {
            self.apply_audio_format(&s);
        }
        if let Some(v) = s.enable_binary_clipboard
            && let Some(on) =
                sanitize("enable_binary_clipboard", Some(&json!(v))).and_then(|v| v.as_bool())
        {
            self.st.lock().binary_clipboard = on;
            self.deps.clipboard.set_binary_enabled(on).await;
        }
        if let (Some(input), Some(layout)) = (self.input(), s.keyboard_layout.as_deref())
            && !layout.is_empty()
        {
            input.apply_client_keyboard_layout(layout).await;
        }
        if did == PRIMARY_DISPLAY
            && let (Some(input), Some(scheme)) = (self.input(), s.color_scheme.as_ref())
            && let Some(scheme) = sanitize("color_scheme", Some(&json!(scheme)))
                .and_then(|v| v.as_str().map(str::to_string))
        {
            input.apply_client_color_scheme(&scheme);
        }
        // A density the desktop did not take is not held, so the next settings that ask for it
        // are a change again.
        if let Some(dpi) = new_dpi.filter(|dpi| old_dpi.as_ref() != Some(dpi))
            && self.apply_dpi_change(did, &dpi, old_dpi.as_deref()).await
            && let Some(d) = self.st.lock().displays.get_mut(did)
        {
            d.scaling_dpi = Some(dpi);
        }
        let mut needs_fallback_reconfigure = false;
        let new_params = self.st.lock().displays.get(did).map(|d| d.video_params());
        if !(initial || dimensional_change)
            && let Some(new_params) = new_params.filter(|p| *p != old_params)
        {
            needs_fallback_reconfigure =
                self.apply_video_change(did, &old_params, &new_params).await;
        }
        drop(guard);
        if initial || dimensional_change {
            debug!(target: "ws", "Initial setup or dimensional change detected for '{did}'. Performing full display reconfiguration.");
            self.reconfigure_displays().await;
        } else if needs_fallback_reconfigure || self.layout_requested() {
            self.reconfigure_displays().await;
        } else if client_scale_changed {
            // No reconfigure ran to carry the new scale; announce it alone.
            self.broadcast_display_config().await;
        }
        if fallback_reset {
            // The page keyed its demux to the fallback it was told of on connecting.
            self.broadcast_live_server_settings(did).await;
        }
        if initial {
            self.settings_received.send_replace(true);
        }
    }

    /// Apply a page's new density to the desktop: `set_dpi` on X11, the compositor's output
    /// scale on Wayland, each display its own screen, with the cursor following. Whether the
    /// desktop took it.
    async fn apply_dpi_change(&self, did: &str, new_dpi: &str, old_dpi: Option<&str>) -> bool {
        info!(target: "ws", "DPI changed from {} to {new_dpi}. Applying system-level change.", old_dpi.unwrap_or("none"));
        let dpi = new_dpi.parse::<f64>().unwrap_or(96.0);
        if !Self::is_wayland() {
            if !self.deps.display.set_dpi(dpi as i32).await {
                return false;
            }
            self.apply_cursor_size_for_dpi(dpi, did, false).await;
            self.update_cursor_cap(dpi);
            return true;
        }
        let (in_layout, size) = {
            let st = self.st.lock();
            (
                st.layouts.contains_key(did),
                st.displays.get(did).map(DisplayState::requested_size),
            )
        };
        if did == PRIMARY_DISPLAY || in_layout {
            // Only what the session compositor leaves becomes the capture scale, which the
            // restart trigger reads; a secondary without an output is scaled by the layout pass.
            let scale = self
                .deps
                .display
                .realize_wayland_dpi(new_dpi, did, size)
                .await;
            if let Some(d) = self.st.lock().displays.get_mut(did) {
                d.scale = scale;
            }
        }
        if did == PRIMARY_DISPLAY {
            self.update_cursor_cap(dpi);
            self.apply_cursor_size_for_dpi(dpi, did, true).await;
        }
        true
    }

    /// Apply changed video parameters: live where the capture can take them, a restart for a
    /// structural switch; whether only a full reconfigure can apply them.
    async fn apply_video_change(
        &self,
        did: &str,
        old: &crate::ws::state::VideoParams,
        new: &crate::ws::state::VideoParams,
    ) -> bool {
        let mut restart =
            old.restart != new.restart || (Self::is_wayland() && old.scale != new.scale);
        // A new session, in a new rate-control mode or on a new encoder: one that takes the
        // peak after one that did not (whose display's link holds no rate) opens capped at the
        // stream's rate.
        if old.restart != new.restart {
            let seed = self.st.lock().displays.get(did).and_then(Self::capped_seed);
            self.seed_capped_rate(did, seed);
        }
        let capture = if self.reg.lock().running.contains(did) {
            self.capture_of(did)
        } else {
            None
        };
        if !restart && let Some(capture) = &capture {
            info!(target: "ws", "Applying video settings for '{did}' live (no restart).");
            let (layout, fps, d) = {
                let st = self.st.lock();
                let d = st.displays.get(did);
                (
                    st.layouts.get(did).copied().unwrap_or_else(|| {
                        Layout::new(
                            0,
                            0,
                            d.map(|d| d.width).unwrap_or(0),
                            d.map(|d| d.height).unwrap_or(0),
                        )
                    }),
                    d.map(|d| d.capture_fps()).unwrap_or(60.0),
                    d.cloned(),
                )
            };
            let rate = kbps_i32(d.map_or(0.0, |d| self.held_kbps(did, &d)));
            let applied = self
                .capture_settings(did, layout)
                .ok_or_else(|| "no display".to_string())
                .and_then(|fresh| {
                    capture.update_framerate(fps)?;
                    capture.update_display_rate(fresh.display_fps)?;
                    capture.update_video_bitrate(rate)?;
                    capture.update_tunables(&fresh)?;
                    Ok(fresh)
                });
            match applied {
                Ok(fresh) => self.track_capture(did, |cs| *cs = fresh),
                Err(e) => {
                    warn!(target: "ws", "Live video settings update failed for '{did}' ({e}); restarting its capture.");
                    restart = true;
                }
            }
        }
        let mut needs_fallback = false;
        if restart || capture.is_none() {
            let (active, layout) = {
                let st = self.st.lock();
                (
                    st.displays.get(did).is_some_and(|d| d.video_active),
                    st.layouts.get(did).copied(),
                )
            };
            if !active {
                info!(target: "ws", "Video parameters changed for '{did}' while its stream is stopped; deferring the restart to the next START_VIDEO.");
            } else if let Some(layout) = layout {
                info!(target: "ws", "Video parameters changed for '{did}'. Restarting its capture stream without reconfiguring displays.");
                self.stop_capture_for_display(did).await;
                self.start_capture_for_display(did, layout).await;
                self.start_backpressure_task(did);
                // A static screen must still repaint and clients must relearn the encoder.
                self.schedule_idr(did, KeyFrameCause::Restart);
                self.broadcast_live_server_settings(did).await;
                if Self::is_wayland() {
                    self.sync_wayland_realized_geometry(did, true).await;
                }
            } else {
                warn!(target: "ws", "Cannot restart capture for '{did}': no layout found. Triggering full reconfiguration as a fallback.");
                needs_fallback = true;
            }
        }
        if old.live.0 != new.live.0 {
            info!(target: "ws", "Frame rate for '{did}' is now {} fps.", fps_label(new.live.0));
            self.refresh_display_mode_locked().await;
        }
        needs_fallback
    }

    /// The line that closes a page's first `SETTINGS`: what its display streams as.
    pub(crate) fn settings_applied_summary(&self, remote: &str, did: &str) -> String {
        let st = self.st.lock();
        let Some(d) = st.displays.get(did) else {
            return format!("Client {remote} settings applied for '{did}'.");
        };
        let rate = if d.rate_control_mode == "cbr" {
            format!("{} kbps", crate::settings::Num::of(d.video_bitrate))
        } else {
            format!("crf {}", d.video_crf)
        };
        format!(
            "Client {remote} settings applied for '{did}': {}x{}, {} {rate}, {} fps{}.",
            d.width,
            d.height,
            d.encoder,
            fps_label(d.framerate),
            if d.use_cpu { ", software encoding" } else { "" }
        )
    }

    /// The `video_active` a session owner's fresh page starts with: an off state pauses this
    /// socket, so a capture a shared viewer starts meanwhile is not delivered to it, and while
    /// viewers consume the capture it keeps running for them. A page that opened hidden can have
    /// paused already: its `STOP_VIDEO` answers the server's settings, which wait on none of its
    /// own.
    pub(crate) fn video_start_state(&self, client: ClientId, display_id: &str) -> bool {
        let paused = self.reg.lock().video_paused.contains(&client);
        if !paused && settings().pipeline_starts_on("video", display_id, false) {
            return true;
        }
        if display_id == PRIMARY_DISPLAY {
            let mut reg = self.reg.lock();
            reg.video_paused.insert(client);
            if !reg.active_primary_consumers(Some(client)).is_empty() {
                return true;
            }
        }
        info!(target: "ws", "Display '{display_id}' starts with video off; its capture waits for START_VIDEO.");
        false
    }

    // ---- captures -------------------------------------------------------------------------------

    fn ensure_persistent_capture(&self, display_id: &str) -> Arc<dyn CaptureHandle> {
        let mut st = self.st.lock();
        st.persistent
            .entry(display_id.to_string())
            .or_insert_with(|| self.deps.captures.capture(display_id))
            .clone()
    }

    /// A pixelflux `CaptureSettings` for a display region: per-display tunables win, each falling
    /// back to its session default, which a viewer-driven primary capture runs on entirely.
    /// `None` for an unknown secondary.
    ///
    /// Software, VA-API/Intel, V4L2, and Tegra streams keep one reference frame
    /// (`video_reference_frames`) while one page streams the display; NVENC keeps its acknowledged
    /// references for loss recovery. The cap bounds an H.264 or H.265 buffer only
    /// (`pixelflux::encoders::reference_frames`): libvpx, and SVT-AV1 at a constant rate, keep
    /// their anchors under it and pin the one every client holds. A deeper buffer lets the
    /// encoder predict past a frame a page dropped (`LOST_FRAME`, a relay's thinned run) instead
    /// of coding a key frame, but every client decodes against all of it on every frame: at
    /// 2560x1600 eight frames cost FFmpeg's decoder 0.3 ms a frame over one. TCP loses nothing,
    /// so one page's drop is rare and repaired by a key frame. A display two pages or more stream, where a page beside the owner on a
    /// narrower link is left frames, starts at the encoder's own depth, and a running one takes
    /// it as the second page joins (`deepen_references`); so does a software session once its
    /// page's paced path is left frames. The WebRTC pipeline keeps the depth for the losses its
    /// NACK and FEC leave.
    pub(crate) fn capture_settings(
        &self,
        display_id: &str,
        layout: Layout,
    ) -> Option<CaptureSettings> {
        let cap = self.input().map(|i| i.cursor_size_cap()).unwrap_or(0);
        let shared = self.pages_streaming(display_id) >= 2;
        let (d, capture_cursor, current_policy) = {
            let st = self.st.lock();
            let d = match st.displays.get(display_id) {
                Some(d) => d.clone(),
                None if display_id == PRIMARY_DISPLAY => {
                    DisplayState::new(&st.seeds, None, true, None)
                }
                None => return None,
            };
            let current = st
                .instances
                .get(display_id)
                .map(|i| {
                    (
                        i.settings.video_reference_frames,
                        i.settings.encode_node_index == -1,
                    )
                })
                .or_else(|| {
                    st.starting
                        .get(display_id)
                        .map(|cs| (cs.video_reference_frames, cs.encode_node_index == -1))
                });
            (d, st.capture_cursor, current)
        };
        let bitrate = self.held_kbps(display_id, &d);
        let mut cs = CaptureSettings {
            width: layout.w,
            height: layout.h,
            capture_x: layout.x,
            capture_y: layout.y,
            ..Default::default()
        };
        if Codec::parse(codec_for_encoder(&d.encoder)) == Some(Codec::Jpeg) {
            cs.jpeg_quality = d.jpeg_quality as i32;
            cs.paint_over_jpeg_quality = d.paint_over_jpeg_quality as i32;
        }
        let params = CaptureParams {
            display_id: display_id.to_string(),
            is_wayland: Self::is_wayland(),
            monitor: self
                .deps
                .display
                .host_monitors()
                .then(|| captured_monitor(display_id, &d.position)),
            scale: d.scale,
            framerate: d.capture_fps(),
            display_fps: d.framerate,
            encoder: d.encoder.clone(),
            use_cpu: d.use_cpu,
            cbr: d.rate_control_mode == "cbr",
            bitrate_kbps: bitrate,
            crf: d.video_crf as i32,
            paintover_crf: d.video_paintover_crf as i32,
            paintover_burst: d.video_paintover_burst_frames as i32,
            fullcolor: d.video_fullcolor,
            ten_bit: d.video_10bit,
            streaming: d.video_streaming_mode,
            use_paint_over_quality: d.use_paint_over_quality,
            lossless_still: d.video_lossless_still,
            capture_cursor,
            cursor_size_cap_hint: cap,
            cpu_encode_threading: d.cpu_encode_threading,
        };
        let backends = settings().encoder_backends();
        let hardware = if d.use_cpu {
            None
        } else {
            backends.as_ref().and_then(|backends| {
                backends
                    .get(codec_for_encoder(&d.encoder))
                    .and_then(|served| served.hardware.clone())
            })
        };
        populate_capture_settings(&mut cs, &settings(), &params);
        let (service, display) = (Arc::downgrade(&self.arc()), display_id.to_string());
        cs.cleanup_room = CleanupRoom::new(move |bytes| {
            service
                .upgrade()
                .is_none_or(|service| service.cleanup_room(&display, bytes))
        });
        let (service, display) = (Arc::downgrade(&self.arc()), display_id.to_string());
        cs.frame_room = FrameRoom::new(move |last| {
            service
                .upgrade()
                .is_none_or(|service| service.frame_room(&display, last))
        });
        // NVENC uses its deeper buffer and acknowledged long-term references to repair a
        // thinned page without an IDR. Only the software and VA-API paths take the latency
        // trade-off of one reference; an unknown hardware path follows the software fallback.
        // A live reconfiguration keeps the policy reconciled to the encoder actually running.
        if let Some((frames, software)) = current_policy {
            cs.video_reference_frames = frames;
            if software {
                cs.encode_node_index = -1;
                cs.encode_node_path.clear();
            }
        } else {
            // A codec the resolved probe serves no hardware backend for opens in software, so it
            // starts with the routing the reconciler would otherwise reopen it with. Windows has
            // no render nodes for the probe to list, and finds its adapter as the capture opens.
            if cfg!(target_os = "linux") && backends.is_some() && hardware.is_none() {
                cs.encode_node_index = -1;
                cs.encode_node_path.clear();
            }
            let capped = hardware.as_deref() != Some("nvenc");
            if capped && !shared {
                cs.video_reference_frames = 1;
            }
            if let Some(d) = self.st.lock().displays.get_mut(display_id) {
                d.deepened = capped && shared;
                d.deepened_for_path = None;
                d.paced_depth_hold_s = PACED_DEPTH_HOLD_S;
            }
        }
        Some(cs)
    }

    /// Start one display's capture, serialized against any concurrent start or stop; whether a
    /// live capture exists for the display afterwards. A capture start establishes the host
    /// session in host-capture mode, so the second-screen capacity is re-read behind it.
    pub(crate) async fn start_capture_for_display(&self, display_id: &str, layout: Layout) -> bool {
        let started = {
            let _guard = self.video_capture_lock.lock().await;
            self.start_capture_locked(display_id, layout, None).await
        };
        if started && self.refresh_second_screen_capacity().await {
            self.broadcast_live_server_settings(display_id).await;
        }
        started
    }

    /// Start a capture instance; a capturing existing one is left alone (an IDR is nudged for
    /// rejoining clients) and a stale one is rebuilt. False on failure, so callers do not ack a
    /// false `VIDEO_STARTED`. `policy` is the reconciler's override for the encoder known to
    /// be running; ordinary starts infer the policy from their startup selection.
    async fn start_capture_locked(
        &self,
        display_id: &str,
        layout: Layout,
        policy: Option<EncoderPolicy>,
    ) -> bool {
        if self.st.lock().instances.contains_key(display_id) {
            let existing = self.capture_of(display_id);
            match existing {
                Some(capture) if capture.is_capturing() => {
                    request_key_frame(
                        &*capture,
                        self.deps.metrics.as_deref(),
                        display_id,
                        KeyFrameCause::Page,
                    );
                    debug!(target: "ws", "Capture instance for '{display_id}' already running; requested IDR.");
                    return true;
                }
                _ => {
                    warn!(target: "ws", "Capture instance for '{display_id}' is stale (not capturing); rebuilding.");
                    self.stop_capture_locked(display_id).await;
                }
            }
        }
        if Self::is_wayland() && display_id == PRIMARY_DISPLAY {
            let scale = self
                .st
                .lock()
                .displays
                .get(display_id)
                .map(|d| d.scale)
                .unwrap_or(1.0);
            self.deps.display.wayland_scale_screen(scale).await;
        }
        let Some(mut cs) = self.capture_settings(display_id, layout) else {
            error!(target: "ws", "Cannot get capture settings for unknown display_id '{display_id}'");
            return false;
        };
        if let Some(policy) = policy {
            cs.video_reference_frames = policy.reference_frames;
            if policy.software {
                cs.encode_node_index = -1;
                cs.encode_node_path.clear();
            }
        }
        let capture = self.ensure_persistent_capture(display_id);
        capture.set_cursor_sink(Some(self.cursor_sink()));
        // Subscribed ahead of the start, so the first frame finds its fan-out.
        let rx = capture.subscribe();
        {
            let mut reg = self.reg.lock();
            reg.relays
                .insert(display_id.to_string(), Default::default());
            reg.framed.remove(display_id);
            reg.captures.insert(display_id.to_string(), capture.clone());
            reg.capture_kbps
                .insert(display_id.to_string(), i64::from(cs.video_bitrate_kbps));
        }
        self.st
            .lock()
            .starting
            .insert(display_id.to_string(), cs.clone());
        let fanout = tokio::spawn(self.arc().run_fanout(display_id.to_string(), rx));
        let starting = capture.clone();
        let start_kbps = cs.video_bitrate_kbps;
        let opened_references = cs.video_reference_frames;
        let start_cs = cs.clone();
        let result = tokio::task::spawn_blocking(move || starting.start(start_cs)).await;
        let registered = {
            let mut st = self.st.lock();
            st.starting.remove(display_id).unwrap_or(cs)
        };
        let failure = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = failure {
            error!(target: "ws", "Failed to start capture for '{display_id}': {e}");
            fanout.abort();
            self.forget_failed_capture(display_id);
            return false;
        }
        {
            let mut st = self.st.lock();
            st.instances.insert(
                display_id.to_string(),
                CaptureInstance {
                    settings: registered,
                    opened_references,
                },
            );
            if let Some(old) = st.fanouts.insert(display_id.to_string(), fanout) {
                old.abort();
            }
        }
        self.reg.lock().running.insert(display_id.to_string());
        // The start ran on the rate it was given: one the link took meanwhile is still to reach
        // the encoder.
        let known = self.st.lock().displays.get(display_id).cloned();
        if known.is_some_and(|d| kbps_i32(self.held_kbps(display_id, &d)) != start_kbps) {
            self.retarget_capture(display_id);
        }
        self.spawn_first_frame_watch(display_id, &capture);
        // The X11 start already raised on failure; a Wayland start only enqueues a command.
        let (live, last_error) = self.wayland_start_verdict(&capture, display_id).await;
        if !live {
            error!(target: "ws", "Capture did not start for '{display_id}': {}.",
                last_error.as_deref().unwrap_or("the compositor reported no live pipeline"));
            self.st.lock().instances.remove(display_id);
            self.forget_failed_capture(display_id);
            return false;
        }
        if let Some(caveat) = last_error {
            warn!(target: "ws", "Capture started for '{display_id}' with a caveat: {caveat}");
        }
        info!(target: "ws", "Capture started for '{display_id}': {}x{} at +{}+{}.", layout.w, layout.h, layout.x, layout.y);
        self.schedule_active_codec_settle(display_id, 0);
        self.watch_stream(display_id, &capture);
        true
    }

    fn forget_failed_capture(&self, display_id: &str) {
        self.close_video_relays(display_id);
        let mut reg = self.reg.lock();
        reg.captures.remove(display_id);
        reg.running.remove(display_id);
    }

    /// Say so when the capture started for `display_id` is still the live one and has delivered
    /// nothing after `FIRST_FRAME_WAIT_S`.
    fn spawn_first_frame_watch(&self, display_id: &str, capture: &Arc<dyn CaptureHandle>) {
        let service = self.arc();
        let did = display_id.to_string();
        let started = capture.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(FIRST_FRAME_WAIT_S)).await;
            let unframed = {
                let reg = service.reg.lock();
                reg.running.contains(&did)
                    && !reg.framed.contains(&did)
                    && reg
                        .captures
                        .get(&did)
                        .is_some_and(|c| Arc::ptr_eq(c, &started))
            };
            if unframed {
                let encoder = service
                    .st
                    .lock()
                    .displays
                    .get(&did)
                    .map(|d| d.encoder.clone())
                    .unwrap_or_default();
                warn!(target: "ws", "{}", no_first_frame(&did, &encoder));
            }
        });
    }

    /// The truthful outcome of a Wayland capture start: the compositor processes it
    /// asynchronously, and the realized-geometry read, answered once the queued start ran, is
    /// the barrier that makes `is_capturing` and `capture_state` authoritative.
    async fn wayland_start_verdict(
        &self,
        capture: &Arc<dyn CaptureHandle>,
        display_id: &str,
    ) -> (bool, Option<String>) {
        if !Self::is_wayland() {
            return (true, None);
        }
        crate::session_screens::verdict::start_verdict(capture, display_id).await
    }

    /// Read back, once frames flow, the codec a fresh capture streams: the selection ladder
    /// demotes a codec no encoder could serve, and the clients must hear the encoder they
    /// really receive. A capture that says what it waits for is asked on.
    fn schedule_active_codec_settle(&self, display_id: &str, attempt: u32) {
        let service = self.arc();
        let did = display_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            service.settle_active_codec(&did, attempt).await;
        });
    }

    pub(crate) async fn settle_active_codec(&self, display_id: &str, attempt: u32) {
        if !self.reg.lock().running.contains(display_id) {
            return;
        }
        let Some(capture) = self.capture_of(display_id) else {
            return;
        };
        let output = wayland_output_id(Some(display_id));
        let (active, waits) = tokio::task::spawn_blocking(move || {
            let active = capture.active_codec();
            let waits = active.is_none() && capture.capture_state(output).1.is_some();
            (active, waits)
        })
        .await
        .unwrap_or_default();
        let Some(active) = active else {
            if attempt < 5 || waits {
                self.schedule_active_codec_settle(display_id, attempt.saturating_add(1));
            }
            return;
        };
        {
            let mut st = self.st.lock();
            let encoder = st
                .displays
                .get(display_id)
                .map(|d| d.encoder.clone())
                .unwrap_or_else(|| st.seeds.encoder.clone());
            if codec_for_encoder(&encoder) == active {
                return;
            }
            let demoted = encoder_for_codec(&active).to_string();
            let label = CODEC_LABELS
                .iter()
                .find(|(c, _)| *c == active)
                .map(|(_, l)| *l)
                .unwrap_or(active.as_str());
            warn!(target: "ws", "Display '{display_id}' streams {label} as '{demoted}': no encoder served '{encoder}'.");
            if let Some(d) = st.displays.get_mut(display_id) {
                d.encoder.clone_from(&demoted);
            }
            if display_id == PRIMARY_DISPLAY {
                st.seeds.encoder = demoted;
            }
        }
        self.broadcast_live_server_settings(display_id).await;
    }

    /// Follow a fresh capture's description for its display's controller.
    fn watch_stream(&self, display_id: &str, capture: &Arc<dyn CaptureHandle>) {
        let watch = {
            let mut reg = self.reg.lock();
            reg.watches
                .entry(display_id.to_string())
                .or_insert_with(|| {
                    let me = self.me.clone();
                    StreamWatch::new(
                        display_id,
                        Arc::new(move |did: String, info: Map<String, Json>| {
                            let me = me.clone();
                            Box::pin(async move {
                                if let Some(service) = me.upgrade() {
                                    service.publish_stream_info(&did, info).await;
                                }
                            })
                        }),
                    )
                })
                .clone()
        };
        let (encoder, use_cpu) = {
            let st = self.st.lock();
            match st.displays.get(display_id) {
                Some(d) => (d.encoder.clone(), d.use_cpu),
                None => (st.seeds.encoder.clone(), false),
            }
        };
        watch.follow(
            Arc::new(capture.clone()) as Arc<dyn crate::stats::StreamSource>,
            &encoder,
            use_cpu,
        );
    }

    /// Re-read the encoder behind a changed stream report on its own task. The stream watch
    /// that called this is stopped and replaced if the capture has to be reopened.
    fn schedule_reference_reconcile(&self, display_id: &str) {
        let service = self.arc();
        let did = display_id.to_string();
        tokio::spawn(async move {
            service.reconcile_reference_frames(&did).await;
        });
    }

    /// Keep the one-reference WebSocket cap on every actual encoder except NVENC while one page
    /// streams the display (`deepen_references` has the rest). The startup probe is only a
    /// selection hint: a capture can open software for an unsupported format, or demote to it
    /// after hardware errors. Native reference depth is structural, so a changed actual class
    /// takes the ordinary capture restart and decoder-reset path exactly once. NVENC is read by
    /// the depth it opened with: it takes none as it runs, and a second page may have changed the
    /// setting before the capture described its encoder.
    pub(crate) async fn reconcile_reference_frames(&self, display_id: &str) {
        let reconfigure = self.reconfigure_lock.lock().await;
        let capture = self.video_capture_lock.lock().await;
        self.reconcile_reference_frames_locked(display_id).await;
        drop(capture);
        drop(reconfigure);
        if self.layout_requested() {
            self.reconfigure_displays().await;
        }
    }

    /// Reconcile while layout changes and capture reopens are serialized above this method.
    async fn reconcile_reference_frames_locked(&self, display_id: &str) {
        if !self.reg.lock().running.contains(display_id) {
            return;
        }
        let Some(capture) = self.capture_of(display_id) else {
            return;
        };
        let actual = tokio::task::spawn_blocking({
            let capture = capture.clone();
            move || capture.stream_info()
        })
        .await
        .ok()
        .flatten();
        let Some(actual) = actual else {
            return;
        };
        // A reopened capture can report its size before it names its encoder.
        // Leave the routing alone until the stream watch sees a backend.
        if actual.info.encoder.is_empty() {
            return;
        }
        let nvenc = actual.info.hardware && actual.info.encoder == "NVENC";
        let shared = self.pages_streaming(display_id) >= 2;
        let software = !actual.info.hardware;
        let (current, layout, deepened) = {
            let st = self.st.lock();
            (
                st.instances.get(display_id).map(|instance| EncoderPolicy {
                    reference_frames: if nvenc {
                        instance.opened_references
                    } else {
                        instance.settings.video_reference_frames
                    },
                    software: instance.settings.use_cpu
                        || instance.settings.encode_node_index == -1,
                }),
                st.layouts.get(display_id).copied(),
                st.displays.get(display_id).is_some_and(|d| d.deepened),
            )
        };
        if let Some(d) = self.st.lock().displays.get_mut(display_id) {
            if !software {
                d.fell_back = None;
            } else if current.is_some_and(|c| !c.software) {
                let times = d.fell_back.map_or(1, |fell| fell.times.saturating_add(1));
                d.fell_back = Some(FellBack { times, at: now() });
            }
        }
        // A session that took its own depth for pages since gone, or for a paced path, keeps
        // it until its capture next starts (`deepen_references`).
        let kept =
            deepened && current.is_some_and(|c| c.reference_frames == 0 && c.software == software);
        let wanted = EncoderPolicy {
            reference_frames: u32::from(!(nvenc || shared || kept)),
            software,
        };
        if current == Some(wanted) {
            return;
        }
        let Some(layout) = layout else {
            return;
        };
        // A capture on Windows finds its encoder as it opens: one that came to software runs as
        // wanted already where the depth is, and is only noted.
        let noted = self.deps.display.host_monitors()
            && software
            && current.is_some_and(|c| c.reference_frames == wanted.reference_frames);
        if noted {
            self.track_capture(display_id, |cs| {
                cs.encode_node_index = -1;
                cs.encode_node_path.clear();
            });
        } else {
            info!(
                target: "ws",
                "Display '{display_id}' actually encodes with {} (hardware: {}); restarting with {} reference frame(s) and {} backend routing.",
                actual.info.encoder,
                actual.info.hardware,
                wanted.reference_frames,
                if wanted.software { "software" } else { "hardware" },
            );
            self.stop_capture_locked(display_id).await;
            if self
                .start_capture_locked(display_id, layout, Some(wanted))
                .await
            {
                self.start_backpressure_task(display_id);
            }
        }
        if let Some(d) = self.st.lock().displays.get_mut(display_id) {
            d.deepened = !nvenc && wanted.reference_frames == 0;
            d.deepened_for_path = None;
        }
    }

    fn cursor_sink(&self) -> Arc<dyn CursorSink> {
        let me = self.me.clone();
        Arc::new(move |image: CursorImage| {
            let Some(service) = me.upgrade() else {
                return;
            };
            // An auto cursor size has no dimension; the formatter needs a fallback.
            let size = settings().cursor_size();
            let size = if size > 0 { size as u32 } else { 24 };
            if let Some(payload) = format_cursor(&image, size)
                && let Ok(json) = serde_json::to_value(&payload)
            {
                service.send_cursor_data(json);
            }
        })
    }

    /// Stop one display's capture, serialized against any concurrent start or stop.
    pub(crate) async fn stop_capture_for_display(&self, display_id: &str) {
        let _guard = self.video_capture_lock.lock().await;
        self.stop_capture_locked(display_id).await;
    }

    /// Stop the capture, relays, and backpressure task for one display, with exactly one
    /// `PIPELINE_RESETTING` per real stop: clients rebuild their decoders only on that message,
    /// and a resumed stream without it plays into the stale sink and freezes silently. The stats
    /// watch goes first, because no read of the capture may be in flight as it is torn down.
    async fn stop_capture_locked(&self, display_id: &str) {
        info!(target: "ws", "Stopping all streams for display '{display_id}'...");
        let reset_sent = self.ensure_backpressure_stopped(display_id, true).await;
        let had = self.st.lock().instances.remove(display_id).is_some();
        if let Some(watch) = self.reg.lock().watches.get(display_id).cloned() {
            watch.stop();
        }
        if had && let Some(capture) = self.capture_of(display_id) {
            let result = tokio::task::spawn_blocking(move || capture.stop()).await;
            if let Ok(Err(e)) = result {
                warn!(target: "ws", "Capture stop for '{display_id}' failed: {e}");
            }
        }
        if let Some(fanout) = self.st.lock().fanouts.remove(display_id) {
            fanout.abort();
        }
        self.close_video_relays(display_id);
        {
            let mut reg = self.reg.lock();
            reg.captures.remove(display_id);
            reg.running.remove(display_id);
        }
        if had && !reset_sent {
            self.reset_frame_ids_and_notify(display_id).await;
        }
        debug!(target: "ws", "Successfully stopped all streams for display '{display_id}'.");
    }

    /// Stop every per-client relay for this display; each finishes its in-flight send.
    pub(crate) fn close_video_relays(&self, display_id: &str) {
        let group = {
            let mut reg = self.reg.lock();
            reg.common.remove(&(display_id.to_string(), false));
            reg.common.remove(&(display_id.to_string(), true));
            reg.relays.remove(display_id)
        };
        if let Some(group) = group {
            for relay in group.values() {
                relay.stop();
            }
        }
    }

    /// Reset a display's frame-id state and send `PIPELINE_RESETTING` to every client shown it, its
    /// owner and the viewers that decode the same stream; the primary's to every client but the
    /// viewers shown another display, which take any reset for their own. A stale stamp matched by
    /// a new id of the same value would manufacture a giant round trip.
    pub(crate) async fn reset_frame_ids_and_notify(&self, display_id: &str) {
        let Some(link) = self.link(display_id) else {
            return;
        };
        debug!(target: "ws", "Resetting frame IDs for display '{display_id}'.");
        link.lock().reset_frame_ids(now());
        let message = format!("PIPELINE_RESETTING {display_id}");
        let mut clients: Vec<Arc<Client>> = Vec::new();
        {
            let reg = self.reg.lock();
            for client in reg.clients.values() {
                let shown = reg.shown_to(client.id) == display_id;
                if shown {
                    // It took the frames that were numbered before, the owner or a viewer that may
                    // own the display by the time its old acks arrive.
                    client.renumbered();
                }
                let every = display_id == PRIMARY_DISPLAY && !reg.viewers.contains_key(&client.id);
                if shown || every {
                    clients.push(client.clone());
                }
            }
        }
        if display_id == PRIMARY_DISPLAY {
            self.tell(&clients, &message).await;
            return;
        }
        for client in clients {
            match client
                .send_live(Frame::text(message.clone()), "Pipeline reset")
                .await
            {
                Err(SendError::Stalled) => self.discard(&[client.id]),
                Err(_) => {
                    warn!(target: "ws", "Could not notify client for '{display_id}' of reset; connection closed.")
                }
                Ok(()) => {}
            }
        }
    }

    /// Offer one batch to every target relay, one message per stripe. Runs on the display's own
    /// fan-out task and never awaits a socket.
    async fn run_fanout(
        self: Arc<Self>,
        display_id: String,
        mut rx: broadcast::Receiver<Arc<FrameBatch>>,
    ) {
        let mut masks = crate::seamless::AskedMasks::default();
        // The last frame offered, which a mask that is told by itself comes after.
        let mut last = 0;
        let masked = || -> Vec<Arc<Client>> {
            let reg = self.reg.lock();
            reg.streams_to(&display_id)
                .into_iter()
                .filter_map(|id| reg.clients.get(&id))
                .filter(|c| c.wants_chop())
                .cloned()
                .collect()
        };
        let ask = || {
            let display = display_id.clone();
            move || crate::seamless::display_chop(&display)
        };
        loop {
            let quiet = async {
                match masks.stale() {
                    true => tokio::time::sleep(crate::seamless::MASK_QUIET).await,
                    false => std::future::pending().await,
                }
            };
            let received = tokio::select! {
                biased;
                received = rx.recv() => received,
                () = quiet => {
                    let clients = masked();
                    if clients.is_empty() {
                        masks = crate::seamless::AskedMasks::default();
                    } else if let Some(mask) = masks.late(ask()).await {
                        let told = crate::seamless::late_mask(last, &mask);
                        for client in clients {
                            // Its next frame brings the mask whatever the last one brought.
                            client.lose_chop();
                            self.send_system_action(&told, Some(client.id));
                        }
                    }
                    continue;
                }
            };
            let batch = match received {
                Ok(batch) => batch,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    debug!(target: "ws", "Fan-out for '{display_id}' fell {missed} frames behind; asking for a key frame.");
                    let group: Vec<Arc<VideoRelay>> = self
                        .reg
                        .lock()
                        .relays
                        .get(&display_id)
                        .map(|g| g.values().cloned().collect())
                        .unwrap_or_default();
                    for relay in group {
                        relay.drop_for_lag();
                    }
                    {
                        let reg = self.reg.lock();
                        for id in reg.streams_to(&display_id) {
                            if let Some(client) = reg.clients.get(&id) {
                                client.still_tiles.miss();
                            }
                        }
                    }
                    self.schedule_idr(&display_id, KeyFrameCause::FanoutLag);
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if !batch.still.is_empty() {
                self.still_out(&display_id, &batch.still);
                continue;
            }
            self.reg.lock().framed.insert(display_id.clone());
            let batch_chop = match &batch.chop {
                Some(chop) => Some(shared_bytes(chop.clone())),
                None if !masked().is_empty() => masks.next(ask()).await,
                None => None,
            };
            for frame in &batch.frames {
                if frame.data.is_empty() {
                    continue;
                }
                if frame.data.len() > WS_MESSAGE_SIZE_HARD_CAP {
                    error!(target: "ws", "Refusing to relay a {}-byte video chunk (hard cap {} bytes); chunk dropped.",
                        frame.data.len(), WS_MESSAGE_SIZE_HARD_CAP);
                    continue;
                }
                last = (frame.frame_id & 0xFFFF) as u16;
                self.fan_out(
                    &display_id,
                    RelayItem {
                        data: frame_bytes(frame),
                        // On each stripe: a relay sends it with the first that goes out.
                        chop: batch_chop.clone(),
                        frame_id: last,
                        capture_ns: frame.timing.capture_ns,
                        encode_start_ns: frame.timing.encode_start_ns,
                        encode_end_ns: frame.timing.encode_end_ns,
                    },
                );
            }
        }
    }

    /// Offer one chunk to each target socket's relay: for the primary every client but the
    /// secondary owners and the paused, for a secondary its owner alone. The owner is held back
    /// by its own gate, its relay kept warm; a socket gone for good takes its relay with it.
    pub(crate) fn fan_out(&self, display_id: &str, item: RelayItem) {
        let at = now();
        let (open, stall_gated) = match self.link(display_id) {
            Some(link) => {
                let mut link = link.lock();
                link.note_produced(at);
                (link.backpressure_enabled, link.stall_gated_at.is_some())
            }
            None => (true, false),
        };
        let budget;
        let mut targets = Vec::new();
        let mut gated_relay = None;
        let mut stale = Vec::new();
        let mut create = Vec::new();
        {
            let reg = self.reg.lock();
            // No group means the capture is stopping; the buffer frees with the frame.
            let Some(group) = reg.relays.get(display_id) else {
                return;
            };
            let kbps = reg.capture_kbps.get(display_id).copied().unwrap_or(0);
            budget = VIDEO_RELAY_BUDGET_MIN_BYTES
                .max((kbps as f64 * 125.0 * VIDEO_RELAY_BUDGET_SECONDS) as usize);
            let owner = reg.owners.get(display_id).copied();
            let keep = reg.streams_to(display_id);
            for id in &keep {
                if Some(*id) == owner && !open {
                    gated_relay = group.get(id).cloned();
                    continue;
                }
                match group.get(id) {
                    Some(relay) => targets.push(relay.clone()),
                    None => {
                        if let Some(client) = reg.clients.get(id) {
                            create.push(client.clone());
                        }
                    }
                }
            }
            if group.len() > keep.len() || group.keys().any(|c| keep.binary_search(c).is_err()) {
                stale = group
                    .iter()
                    .filter(|(c, _)| keep.binary_search(c).is_err())
                    .map(|(c, r)| (*c, r.clone()))
                    .collect();
            }
        }
        if let Some(relay) = gated_relay {
            // ACK backpressure throttles the owner alone; a stalled client is no judge of its link.
            relay.flush_for_gate(!stall_gated, Some(item.clone()));
        }
        if !stale.is_empty() {
            let mut reg = self.reg.lock();
            if let Some(group) = reg.relays.get_mut(display_id) {
                for (id, _) in &stale {
                    group.remove(id);
                }
            }
        }
        for (_, relay) in stale {
            relay.stop();
        }
        for client in create {
            let relay = VideoRelay::new(self.arc(), display_id, client.clone(), budget);
            self.reg
                .lock()
                .relays
                .entry(display_id.to_string())
                .or_default()
                .insert(client.id, relay.clone());
            relay.start();
            targets.push(relay);
        }
        let mut need_sync = false;
        for relay in targets {
            // A page that does not own the display asks for the shared key frame at most once a
            // second, as its own requests do.
            if relay.offer(item.clone())
                && self.repair_taken(relay.client.id, display_id, "keyframe")
            {
                need_sync = true;
            }
        }
        if need_sync {
            self.schedule_idr(display_id, KeyFrameCause::Relay);
        }
    }

    /// Whether the encoder of `display_id` codes a cleanup frame of `bytes` now
    /// (`CaptureSettings::cleanup_room`): each page's relay says whether its path has room
    /// (`relay::cleanup_goes`), an owner its gate holds back having none.
    fn cleanup_room(&self, display_id: &str, bytes: usize) -> bool {
        let gated = self
            .link(display_id)
            .is_some_and(|link| !link.lock().backpressure_enabled);
        let relays: Vec<_> = {
            let reg = self.reg.lock();
            let owner = reg.owners.get(display_id).copied();
            let Some(group) = reg.relays.get(display_id) else {
                return true;
            };
            group
                .iter()
                .map(|(id, relay)| (relay.clone(), gated && Some(*id) == owner))
                .collect()
        };
        cleanup_goes(
            relays
                .iter()
                .map(|(relay, gated)| relay.cleanup_room(bytes, *gated)),
        )
    }

    /// Whether the screen of `display_id` is read for its next frame now, one like `last`
    /// (`CaptureSettings::frame_room`): some page's path has room for it once it is coded, so no
    /// page waits for a slower one. An owner its gate holds back is sent nothing and has none.
    /// Always while no frame waits ([`FRAMES_WAIT`]).
    pub(crate) fn frame_room(&self, display_id: &str, last: CodedFrame) -> bool {
        if !FRAMES_WAIT {
            return true;
        }
        let link = self.link(display_id);
        let gated = (link.as_ref()).is_some_and(|link| !link.lock().backpressure_enabled);
        let relays: Vec<_> = {
            let reg = self.reg.lock();
            let owner = reg.owners.get(display_id).copied();
            let Some(group) = reg.relays.get(display_id) else {
                return true;
            };
            group
                .iter()
                .map(|(id, relay)| (relay.clone(), gated && Some(*id) == owner))
                .collect()
        };
        let room = relays.is_empty()
            || relays
                .iter()
                .any(|(relay, gated)| relay.frame_room(last, *gated));
        if !room && let Some(link) = link {
            link.lock().note_waiting(now());
        }
        room
    }

    /// Hand a display's still screen updates to each page it streams to that lays them over its
    /// video (`_still,1`): a clear or a reset at once, ahead of the frame it is stamped with; a
    /// tile the page does not hold to its queue (`StillTiles::take`), which waits for the
    /// page to take the one before (`run_still_tiles`). A page that paused the primary's video
    /// misses them.
    fn still_out(&self, display_id: &str, updates: &[StillUpdate]) {
        let clients: Vec<Arc<Client>> = {
            let reg = self.reg.lock();
            if display_id == PRIMARY_DISPLAY {
                for id in &reg.video_paused {
                    if let Some(client) = reg.clients.get(id)
                        && !reg.on_secondary(*id)
                    {
                        client.still_tiles.miss();
                    }
                }
            }
            reg.streams_to(display_id)
                .iter()
                .filter_map(|id| reg.clients.get(id))
                .filter(|c| c.still())
                .cloned()
                .collect()
        };
        if clients.is_empty() {
            return;
        }
        for client in &clients {
            client.still_tiles.follow(display_id);
        }
        // No unchanged tiles here: they share the socket with the video, whose control takes them for
        // a slow path and holds the frames of the next edits to it.
        crate::capture::still::distribute(
            &clients,
            updates,
            |_| None,
            |client, update, message| {
                if client.still_tiles.take(update, message) {
                    let _ = client.send_live_later(Frame::Binary(message.clone()), "Still");
                }
            },
        );
    }

    /// Write a page's still tiles until its socket closes: to one that joins parts, as parts
    /// within a `StillWindow`, a ping behind each saying when it arrived; to another one tile
    /// at a time, each once the page took the one before, so a frame waits behind one at most.
    pub(crate) async fn run_still_tiles(self: Arc<Self>, client: Arc<Client>) {
        let mut window = StillWindow::default();
        let (answer, mut answers) = tokio::sync::mpsc::unbounded_channel::<(usize, f64, f64)>();
        while client.still_tiles.ready(|| !client.closed()).await {
            if client.still_tiles.parts() {
                while let Ok((len, rtt, at)) = answers.try_recv() {
                    window.answered(len, rtt, at);
                }
                if !window.room() {
                    let wait = Duration::from_secs_f64(BULK_DRAIN_TIMEOUT_S);
                    match tokio::time::timeout(wait, answers.recv()).await {
                        Ok(Some((len, rtt, at))) => window.answered(len, rtt, at),
                        _ => window.lost(),
                    }
                    continue;
                }
                let Some(part) = client.still_tiles.part(window.part()) else {
                    continue;
                };
                let len = part.len();
                let sent = client.send_live(Frame::Binary(part), "Still part").await;
                if sent.is_err() {
                    return;
                }
                window.sent(len, now());
                let answer = answer.clone();
                client.ping_behind_answered(Box::new(move |rtt| {
                    let _ = answer.send((len, rtt, now()));
                }));
                continue;
            }
            let Some(tile) = client.still_tiles.tile() else {
                continue;
            };
            if client
                .send_live(Frame::Binary(tile), "Still tile")
                .await
                .is_err()
            {
                return;
            }
            let sent = now();
            client.ping_behind();
            while client.uplink.lock().answered < sent
                && now() - sent < BULK_DRAIN_TIMEOUT_S
                && !client.closed()
            {
                tokio::time::sleep(Duration::from_secs_f64(WS_BULK_BACKLOG_POLL_S)).await;
            }
        }
    }

    // ---- backpressure ---------------------------------------------------------------------------

    /// Start the backpressure task of a display, replacing a running one. A task restart is not
    /// a pipeline death, so it never notifies.
    pub(crate) fn start_backpressure_task(&self, display_id: &str) {
        let task = tokio::spawn(self.arc().run_backpressure(display_id.to_string()));
        if let Some(old) = self
            .st
            .lock()
            .backpressure_tasks
            .insert(display_id.to_string(), task)
        {
            old.abort();
        }
        debug!(target: "ws", "New frame backpressure task started for display '{display_id}'.");
    }

    /// Cancel the backpressure task of a display; with `notify`, and a task actually running,
    /// reset the frame ids and tell the clients. Whether that reset was sent, so a caller that
    /// must guarantee one sends it exactly once.
    async fn ensure_backpressure_stopped(&self, display_id: &str, notify: bool) -> bool {
        let task = self.st.lock().backpressure_tasks.remove(display_id);
        let running = match task {
            Some(task) => {
                let was_running = !task.is_finished();
                task.abort();
                was_running
            }
            None => false,
        };
        if let Some(link) = self.link(display_id) {
            link.lock().backpressure_enabled = true;
        }
        if running && notify {
            debug!(target: "ws", "Backpressure task for '{display_id}' was stopped. Resetting its frame IDs.");
            self.reset_frame_ids_and_notify(display_id).await;
            return true;
        }
        false
    }

    /// The backpressure loop of one display: one check per period once a controller's settings
    /// arrived, and the steer behind it where congestion control is on.
    async fn run_backpressure(self: Arc<Self>, display_id: String) {
        let mut received = self.settings_received.subscribe();
        if received.wait_for(|r| *r).await.is_err() {
            return;
        }
        if let Some(link) = self.link(&display_id) {
            link.lock().start_link_window(now());
        }
        let interval = self.timings.backpressure_check_s;
        loop {
            let slept_at = now();
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
            let at = now();
            let Some(link) = self.link(&display_id) else {
                warn!(target: "ws", "Backpressure task for '{display_id}' exiting: display no longer exists.");
                return;
            };
            self.backpressure_check(
                &display_id,
                &link,
                at,
                ((at - slept_at - interval) * 1000.0).max(0.0),
            )
            .await;
        }
    }

    /// One check: the gate, then the steer, then what they decided that takes a send.
    pub(crate) async fn backpressure_check(
        &self,
        display_id: &str,
        link: &Arc<Mutex<DisplayLink>>,
        at: f64,
        late_ms: f64,
    ) {
        let (lo, hi) = {
            let (lo, hi) = settings().video_bitrate();
            (lo.as_f64(), hi.as_f64())
        };
        // A CRF display whose encoder reads no peak is left to its rate factor, as without
        // congestion control.
        let takes_peak = crate::stats::takes_peak(
            self.reg
                .lock()
                .watches
                .get(display_id)
                .and_then(|w| w.info())
                .as_ref(),
        );
        let cc = settings().congestion_control().on;
        let (target, configured_fps, steered, capped, video_active, unread) = {
            let st = self.st.lock();
            let Some(d) = st.displays.get(display_id) else {
                return;
            };
            let unread = d.capped(cc) && takes_peak == Some(false);
            let steered = cc && !unread;
            (
                d.rate_ceiling(steered, hi),
                d.capture_fps(),
                steered,
                d.capped(steered),
                d.video_active,
                unread.then_some(d.video_bitrate),
            )
        };
        let (capturing, capture, relay, client, paused) = {
            let reg = self.reg.lock();
            let owner = reg.owners.get(display_id).copied();
            (
                reg.running.contains(display_id),
                reg.captures.get(display_id).cloned(),
                owner.and_then(|o| reg.relays.get(display_id).and_then(|g| g.get(&o).cloned())),
                owner.and_then(|o| reg.clients.get(&o).cloned()),
                owner.is_some_and(|o| reg.video_paused.contains(&o)),
            )
        };
        // A CRF display whose encoder turned out to read no peak goes back to the bitrate its
        // client chose, which a device that runs at the bitrate whatever the mode codes at.
        if let Some(kbps) = unread
            && link.lock().link_kbps.take().is_some()
            && let Some(capture) = &capture
        {
            let kbps = kbps_i32(kbps);
            if capture.update_video_bitrate(kbps).is_ok() {
                self.track_capture(display_id, |cs| cs.video_bitrate_kbps = kbps);
            }
        }
        let pad = PadPermit {
            announced: client.as_ref().is_some_and(|c| c.pad()),
            streaming: video_active && !paused,
            back_s: client.as_ref().map_or(0.0, |c| c.held_back()),
            paced: client.as_ref().is_some_and(|c| c.paced()),
        };
        let padded = relay.clone();
        let input = TickInput {
            capturing,
            configured_fps,
            steered,
            interval_s: self.timings.backpressure_check_s,
            allowed_desync_ms: BACKPRESSURE_ALLOWED_DESYNC_MS,
            primary: display_id == PRIMARY_DISPLAY,
        };
        let waiting = match (&client, &relay) {
            (Some(client), Some(relay))
                if client.paced_within(self.timings.backpressure_check_s) =>
            {
                relay.waiting_frames()
            }
            _ => 0,
        };
        // What the relay left out of a paced path over the last two checks.
        let left_out = relay.as_ref().map_or(0, |relay| {
            let apart = client.as_ref().is_some_and(|client| client.sends_apart());
            relay.left_out_frames(2.0 * self.timings.backpressure_check_s, apart)
        });
        let left_out_bytes = relay.as_ref().map_or(0, |relay| {
            relay.left_out_bytes(2.0 * self.timings.backpressure_check_s)
        });
        let mut effects = CheckEffects {
            display: display_id,
            capture: capture.clone(),
            relay,
            client: client.clone(),
            waiting,
            left_out,
            left_out_bytes,
            paced_bps: client.as_ref().and_then(|c| c.paced_bps()),
            path_known: client
                .as_ref()
                .map_or_else(PathKnown::default, |c| c.path_known()),
            round_trip: client.as_ref().and_then(|c| c.round_trip()),
            held_back: client.as_ref().map_or(0.0, |c| c.held_back()),
            metrics: self.deps.metrics.clone(),
        };
        let shared = self.pages_streaming(display_id) >= 2;
        // On a still screen no ack takes the path's answer.
        if link.lock().answer_owed(at).is_some() {
            self.retarget_capture(display_id);
        }
        let (outcome, ceiling) = {
            let mut link = link.lock();
            link.loop_late_ms = late_ms;
            link.capped = capped;
            let before = link.gate_counts;
            link.backpressure_tick(display_id, input, at, &mut effects);
            if let Some(metrics) = &self.deps.metrics {
                for (event, count) in link.gate_counts.since(&before) {
                    if count > 0 {
                        metrics.count_gate_events(display_id, event, count);
                    }
                }
            }
            // The ceiling the steer holds the display under: its target, or a capped CRF
            // display's peak, what its own frames ask for within that target.
            let ceiling = if capped {
                link.peak_ceiling(target, configured_fps)
            } else {
                target
            };
            let outcome = if steered
                && capturing
                && link.acknowledged_frame_id != -1
                && link.has_sent_any_frame
            {
                let target_view = capture.as_ref().map(|c| EncoderTarget(c.clone()));
                if let Some(view) = &target_view
                    && let Some(kbps) = link
                        .link_allowance
                        .get_or_insert_with(Default::default)
                        .share(shared)
                {
                    view.update_link_rate(kbps);
                }
                link.steer_bitrate_to_link(
                    display_id,
                    at,
                    ceiling,
                    (lo, hi),
                    target_view.as_ref().map(|t| t as &dyn SteerTarget),
                    pad,
                )
            } else {
                SteerOutcome::default()
            };
            (outcome, ceiling)
        };
        if let (Some(bps), Some(relay)) = (outcome.pad_bps, padded) {
            relay.set_padding(bps, at + 2.0 * self.timings.backpressure_check_s);
            if let Some(bytes) = outcome.train {
                relay.send_train(bytes);
            }
        }
        if let Some(kbps) = outcome.applied_kbps {
            let kbps = kbps as i32;
            self.track_capture(display_id, |cs| cs.video_bitrate_kbps = kbps);
        }
        if display_id == PRIMARY_DISPLAY
            && let Some(client) = &client
        {
            let steer = {
                let link = link.lock();
                let queued = link
                    .link_steer
                    .as_ref()
                    .is_some_and(|s| s.clean_since().is_none());
                // The relay leaving frames out, or the writer pacing them, is a path full too:
                // one paced to its rate reads no queue.
                let congested = queued
                    || !link.backpressure_enabled
                    || left_out > 0
                    || client.paced_within(2.0 * self.timings.backpressure_check_s);
                link.link_kbps
                    .filter(|_| steered)
                    .map(|kbps| (kbps, congested))
            };
            match steer {
                Some((kbps, _)) => client.set_steered((kbps < ceiling.round()).then_some(kbps), at),
                None => client.clear_steered(),
            }
            let configured = self.deps.audio.red_distance();
            let step = client.red.lock().tick(
                configured,
                client.audio_written(),
                steer,
                client.narrow_bps().map(|bps| bps / 1000.0),
                ceiling,
                at,
            );
            if let Some((depth, audio_bps, budget_bps)) = step {
                info!(target: "ws", "Congestion control[{display_id}]: audio redundancy at depth {depth} for {} ({:.0} kbit/s of {:.0})",
                    client.remote, audio_bps / 1000.0, budget_bps / 1000.0);
            }
        }
        if let Some(client) = &client {
            // A capped CRF display is held below what its frames have asked for of late, within
            // its ceiling: the largest frame its peak reads stays a minute past a burst.
            let held = {
                let link = link.lock();
                let held_to = if capped {
                    link.asked_kbps(at, configured_fps).min(ceiling)
                } else {
                    ceiling
                };
                link.link_kbps.is_some_and(|kbps| kbps < held_to)
            };
            self.settle_paced_depth(display_id, client, shared, held, at);
        }
        if let (Some(kbps), Some(client)) = (outcome.cc_rate, client) {
            let dead = client
                .send_live(Frame::text(format!("CC_RATE {kbps}")), "Control message")
                .await
                .is_err();
            if dead {
                self.discard(&[client.id]);
            }
        }
    }

    /// Land a display's steer on its path's sounding now, between checks, where an ack asked
    /// for it (`Sounding::land_due`): a queue read under content is cut, and a drain's reading
    /// landed, without the wait for the next check.
    pub(crate) async fn land_sounding(&self, display_id: &str, link: &Arc<Mutex<DisplayLink>>) {
        let (lo, hi) = {
            let (lo, hi) = settings().video_bitrate();
            (lo.as_f64(), hi.as_f64())
        };
        let target = {
            let st = self.st.lock();
            let Some(d) = st.displays.get(display_id) else {
                return;
            };
            d.rate_ceiling(true, hi)
        };
        let (capture, relay, client) = {
            let reg = self.reg.lock();
            let owner = reg.owners.get(display_id).copied();
            (
                reg.captures.get(display_id).cloned(),
                owner.and_then(|o| reg.relays.get(display_id).and_then(|g| g.get(&o).cloned())),
                owner.and_then(|o| reg.clients.get(&o).cloned()),
            )
        };
        let at = now();
        let outcome = {
            let mut link = link.lock();
            if !std::mem::take(&mut link.sounding.land_due) {
                return;
            }
            let target_view = capture.as_ref().map(|c| EncoderTarget(c.clone()));
            link.sound_land(
                display_id,
                at,
                target,
                lo,
                target_view.as_ref().map(|t| t as &dyn SteerTarget),
            )
        };
        let Some(outcome) = outcome else {
            return;
        };
        if let (Some(bps), Some(relay)) = (outcome.pad_bps, relay) {
            relay.set_padding(bps, at + 2.0 * self.timings.backpressure_check_s);
        }
        if let Some(kbps) = outcome.applied_kbps {
            let kbps = kbps as i32;
            self.track_capture(display_id, |cs| cs.video_bitrate_kbps = kbps);
        }
        if let (Some(kbps), Some(client)) = (outcome.cc_rate, client) {
            let dead = client
                .send_live(Frame::text(format!("CC_RATE {kbps}")), "Control message")
                .await
                .is_err();
            if dead {
                self.discard(&[client.id]);
            }
        }
    }

    // ---- stats ---------------------------------------------------------------------------------

    /// The live socket registered for a display, unless a viewer holds it.
    fn controller_socket(&self, display_id: &str) -> Option<Arc<Client>> {
        let reg = self.reg.lock();
        let owner = reg.owners.get(display_id)?;
        reg.clients.get(owner).filter(|c| !c.is_viewer()).cloned()
    }

    /// One `stream_info` or `stream_stats` to one socket; a socket still busy with the last one
    /// is skipped rather than queued behind.
    pub(crate) async fn send_stream_message(&self, client: Arc<Client>, message: Json) {
        if !self.reg.lock().stats_sending.insert(client.id) {
            return;
        }
        let _membership = StreamSendGuard {
            reg: &self.reg,
            client: client.id,
        };
        let send = client.send(Frame::text(message.to_string()));
        let _ = tokio::time::timeout(Duration::from_secs_f64(BOUNDED_SEND_SECONDS), send).await;
    }

    /// Tell a display's controller what its capture streams and how, and where the displays are the
    /// host's monitors the size of it, which the capture fits to the monitor it found.
    pub(crate) async fn publish_stream_info(&self, display_id: &str, info: Map<String, Json>) {
        let reconcile = info.get("encoder").and_then(Json::as_str).is_some();
        let side = |key: &str| {
            info.get(key)
                .and_then(Json::as_i64)
                .filter(|side| *side > 0)
        };
        let fitted = side("width")
            .zip(side("height"))
            .filter(|_| self.deps.display.host_monitors());
        let resized = described_size(&info).is_some_and(|size| {
            let st = self.st.lock();
            st.layouts
                .get(display_id)
                .is_some_and(|l| (l.w, l.h) != size)
        });
        if let Some(client) = self.controller_socket(display_id) {
            self.send_stream_message(
                client,
                json!({"type": "stream_info", "displayId": display_id, "info": info}),
            )
            .await;
        }
        if reconcile {
            self.schedule_reference_reconcile(display_id);
        }
        if let Some((width, height)) = fitted
            && let Some(client) = self.controller_socket(display_id)
        {
            self.send_stream_message(
                client,
                json!({"type": "stream_resolution", "displayId": display_id, "width": width, "height": height}),
            )
            .await;
        }
        if resized {
            // The capture moved to its host's size after the layout pass read it, as when a
            // portal's dialog is answered late.
            let (service, did) = (self.arc(), display_id.to_string());
            tokio::spawn(async move { service.sync_wayland_realized_geometry(&did, true).await });
        }
    }

    /// `_stats`: subscribe a page to `stream_stats`; its display's encode is differenced from
    /// now, and its first figures follow soon.
    pub(crate) async fn set_stats_subscription(
        &self,
        client: ClientId,
        on: bool,
        display_id: Option<&str>,
    ) {
        let rush = {
            let mut reg = self.reg.lock();
            if !on {
                reg.stats_subscribers.remove(&client);
                return;
            }
            let fresh = reg.stats_subscribers.insert(client);
            let watch = display_id.and_then(|d| reg.watches.get(d).cloned());
            drop(reg);
            if fresh && let Some(watch) = watch {
                watch.rates();
            }
            fresh
        };
        if rush {
            self.deps.stats.rush().await;
        }
    }

    /// Monitor tick: one `stream_stats` to every subscribed controller, with its own display's
    /// encode figures, round trip, and throttle state. The round trip is that of the frames the
    /// client acks, and of a ping while the picture stands.
    pub(crate) fn send_stream_stats(&self) {
        let (subscribers, display_ids) = {
            let reg = self.reg.lock();
            (
                reg.stats_subscribers.clone(),
                reg.owners.keys().cloned().collect::<Vec<_>>(),
            )
        };
        if subscribers.is_empty() {
            return;
        }
        let host = self.deps.stats.host_stats();
        for display_id in display_ids {
            let Some(client) = self
                .controller_socket(&display_id)
                .filter(|c| subscribers.contains(&c.id))
            else {
                continue;
            };
            let mut stats = host.clone();
            let mut takes_peak = None;
            if let Some(watch) = self.reg.lock().watches.get(&display_id).cloned() {
                stats.extend(watch.rates());
                takes_peak = crate::stats::takes_peak(watch.info().as_ref());
            }
            if let Some(link) = self.link(&display_id) {
                let (acked, rests, throttled) = {
                    let link = link.lock();
                    let rests = !link.awaits_ack() && now() - link.acked_at > STATS_REST_S;
                    (link.smoothed_rtt, rests, !link.backpressure_enabled)
                };
                let line = if rests {
                    client.resting_rtt_ms()
                } else {
                    client.forget_resting();
                    None
                };
                let rtt_ms = line.unwrap_or(acked);
                stats.insert("rtt_ms".into(), json!((rtt_ms * 10.0).round() / 10.0));
                stats.insert("throttled".into(), json!(throttled));
            }
            let target = self
                .st
                .lock()
                .instances
                .get(&display_id)
                .filter(|i| i.settings.video_cbr_mode || takes_peak == Some(true))
                .map(|i| i.settings.video_bitrate_kbps);
            if let Some(target) = target.filter(|t| *t > 0) {
                stats.insert(
                    "target_mbps".into(),
                    json!((f64::from(target) / 10.0).round() / 100.0),
                );
            }
            let service = self.arc();
            let message = json!({"type": "stream_stats", "displayId": display_id, "stats": stats});
            tokio::spawn(async move { service.send_stream_message(client, message).await });
        }
    }

    /// Snapshot of active WebSockets displays (`stream_info`, `stream_stats`, link RTT/hold),
    /// host resource stats, and session counts for `GET /api/diagnostics`.
    pub async fn diagnostics(&self) -> Json {
        let host = self.deps.stats.host_stats();
        let watches: Vec<(String, Arc<StreamWatch>)> = {
            let reg = self.reg.lock();
            reg.watches
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        let mut displays = Vec::with_capacity(watches.len());
        for (display_id, watch) in watches {
            let info = watch.info();
            let mut stats = watch.rates();
            if let Some(link) = self.link(&display_id) {
                let link = link.lock();
                stats.insert(
                    "rtt_ms".into(),
                    json!((link.smoothed_rtt * 10.0).round() / 10.0),
                );
                stats.insert("throttled".into(), json!(!link.backpressure_enabled));
            }
            displays.push(json!({
                "display": display_id,
                "stream_info": info,
                "stream_stats": stats,
            }));
        }
        displays.sort_by(|a, b| {
            a["display"]
                .as_str()
                .unwrap_or("")
                .cmp(b["display"].as_str().unwrap_or(""))
        });
        let clients = self.clients();
        let roles: Vec<String> = clients
            .iter()
            .map(|c| format!("{:?}", c.perms().role))
            .collect();
        json!({
            "transport": self.deps.supervisor.current_mode(),
            "host": host,
            "displays": displays,
            "sessions_count": roles.len(),
            "session_roles": roles,
        })
    }

    /// Start the resource monitor and the audio fan-out with the first connection.
    pub(crate) fn start_singletons(&self) {
        let start_monitor = {
            let mut st = self.st.lock();
            !std::mem::replace(&mut st.monitor_started, true)
        };
        if start_monitor {
            let (me_w, me_t) = (self.me.clone(), self.me.clone());
            self.deps.stats.start_monitor(
                Arc::new(move || {
                    me_w.upgrade()
                        .is_some_and(|s| !s.reg.lock().stats_subscribers.is_empty())
                }),
                Arc::new(move || {
                    if let Some(service) = me_t.upgrade() {
                        service.send_stream_stats();
                    }
                }),
            );
        }
        let mut fanout = self.audio_fanout.lock();
        if fanout.is_none() {
            *fanout = Some(tokio::spawn(crate::ws::audio::run_fanout(
                self.arc(),
                self.deps.audio.subscribe(),
            )));
        }
    }

    pub(crate) async fn stop_stats_collectors(&self) {
        self.st.lock().monitor_started = false;
        self.deps.stats.stop_monitor().await;
    }

    /// Resolves once a controller's first `SETTINGS` was applied.
    pub(crate) async fn wait_settings_received(&self) {
        let mut received = self.settings_received.subscribe();
        let _ = received.wait_for(|r| *r).await;
    }

    // ---- primary lifecycle -----------------------------------------------------------------------

    /// Stop the primary capture once nothing decodes it: the last unpaused consumer hid its tab
    /// or disconnected; only a pending reconnect grace keeps the capture warm.
    pub(crate) async fn stop_primary_if_unconsumed(&self, reason: &str) {
        if !self.reg.lock().running.contains(PRIMARY_DISPLAY) {
            return self.settle_host(false).await;
        }
        let consumers = {
            let reg = self.reg.lock();
            let pending_grace = reg
                .owners
                .get(PRIMARY_DISPLAY)
                .is_some_and(|o| !reg.clients.contains_key(o));
            !reg.active_primary_consumers(None).is_empty() || pending_grace
        };
        if consumers {
            return;
        }
        info!(target: "ws", "{reason} Stopping the 'primary' capture.");
        if let Some(d) = self.st.lock().displays.get_mut(PRIMARY_DISPLAY) {
            d.video_active = false;
        }
        self.stop_capture_for_display(PRIMARY_DISPLAY).await;
        self.settle_host(false).await;
    }

    /// Arrange a host's monitors while a page is streamed to, be it a viewer alone or the one
    /// `coming`, or has a display; put them back once none is. Each call judges for itself in its
    /// turn, so that the last of several leaves the host right.
    async fn settle_host(&self, coming: bool) {
        if !self.deps.display.host_monitors() {
            return;
        }
        let _turn = self.host_turn.lock().await;
        if self.stopping() {
            return;
        }
        let shown = !self.st.lock().displays.is_empty();
        let watched = {
            let reg = self.reg.lock();
            // A viewer whose controller left asks for the video again only after some seconds.
            !reg.running.is_empty() || !reg.active_primary_consumers(None).is_empty()
        };
        if coming || shown || watched {
            self.deps.display.ensure_virtual_primary().await;
        } else {
            self.deps.display.restore_virtual_primary().await;
        }
    }

    /// Start the primary capture a hidden owner stopped for a page that joined beside it and is
    /// still there once the owner's hand-off had its time (`settle_display_owner`): an older page,
    /// or one without full control, never takes the display, and would wait on the owner. The
    /// owner's own feed stays paused until its `START_VIDEO`.
    pub(crate) fn capture_for_page_beside(&self, page: Arc<Client>) {
        let service = self.arc();
        tokio::spawn(async move {
            let wait = service.timings.hidden_owner_handoff_s + 0.5;
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            let owner = {
                let reg = service.reg.lock();
                if page.closed() || !reg.is_beside(page.id) || reg.running.contains(PRIMARY_DISPLAY)
                {
                    return;
                }
                reg.owners
                    .get(PRIMARY_DISPLAY)
                    .and_then(|o| reg.clients.get(o).cloned())
            };
            let Some(owner) = owner.filter(|o| !o.closed()) else {
                return;
            };
            if !settings().pipeline_starts_on("video", PRIMARY_DISPLAY, false) {
                return;
            }
            service.reg.lock().video_paused.insert(owner.id);
            info!(target: "ws", "Starting the 'primary' capture its hidden owner stopped, for the page beside it.");
            if service.ensure_viewer_capture().await {
                let _ = page.send_text("PIPELINE_RESETTING primary", true).await;
                service.schedule_idr(PRIMARY_DISPLAY, KeyFrameCause::Page);
            }
        });
    }

    /// Start the primary capture for a shared viewer when no owner is connected: the desktop
    /// exists regardless, so a lone viewer must not wait on a controller. Captures the current
    /// desktop geometry, since viewers never resize anything. True when it runs afterwards.
    pub(crate) async fn ensure_viewer_capture(&self) -> bool {
        if self.reg.lock().running.contains(PRIMARY_DISPLAY) {
            return true;
        }
        self.settle_host(true).await;
        let existing = self.st.lock().layouts.get(PRIMARY_DISPLAY).copied();
        let layout = match existing {
            Some(l) => l,
            None => {
                let (mut w, mut h) = {
                    let st = self.st.lock();
                    (st.seeds.display_width, st.seeds.display_height)
                };
                if !Self::is_wayland() {
                    match self.x11_primary_bounds().await {
                        Some((cw, ch)) => (w, h) = (cw, ch),
                        None => {
                            warn!(target: "ws", "Viewer capture: desktop geometry query failed; using {w}x{h}.")
                        }
                    }
                }
                let layout = Layout::new(0, 0, w, h);
                self.st
                    .lock()
                    .layouts
                    .insert(PRIMARY_DISPLAY.to_string(), layout);
                layout
            }
        };
        let started = self
            .start_capture_for_display(PRIMARY_DISPLAY, layout)
            .await;
        self.settle_host(false).await;
        if started {
            self.start_backpressure_task_if_display(PRIMARY_DISPLAY);
            // Built from session defaults: a client keyed to the departed controller's encoder
            // would otherwise drop every chunk.
            self.broadcast_live_server_settings(PRIMARY_DISPLAY).await;
            if settings().audio_enabled().on && !self.deps.audio.is_capturing() {
                // Off the receive loop: the start asks the sound server for the capture sink.
                let service = self.arc();
                tokio::spawn(async move {
                    if !service.reg.lock().clients.is_empty() {
                        service.deps.audio.start().await;
                    }
                });
            }
        }
        started
    }

    /// Move the viewers whose display a controller started or stopped streaming
    /// ([`crate::ws::state::Registry::settle_viewers`]): each is told of its display's reset, size,
    /// and settings, and joins at a key frame. Those back on the primary have it started, as a
    /// viewer joining does.
    pub(crate) async fn settle_viewers(&self) {
        let moved: Vec<(Arc<Client>, String, bool)> = {
            let mut reg = self.reg.lock();
            reg.settle_viewers()
                .into_iter()
                .filter_map(|(id, display)| {
                    let paused = reg.video_paused.contains(&id);
                    Some((reg.clients.get(&id)?.clone(), display, paused))
                })
                .collect()
        };
        if moved.is_empty() {
            return;
        }
        if moved
            .iter()
            .any(|(_, display, paused)| display == PRIMARY_DISPLAY && !paused)
        {
            self.ensure_viewer_capture().await;
        }
        for (client, display, paused) in &moved {
            info!(target: "ws", "Viewer {} is shown '{display}' now.", client.remote);
            client.reply(Frame::text(format!("PIPELINE_RESETTING {display}")));
            if !paused {
                self.schedule_idr_for_page(client.id, display);
            }
            let settings = json!({"type": "server_settings", "displayId": display,
                "settings": self.settings_payload_for_display(display)});
            client.reply(Frame::text(settings.to_string()));
        }
        self.broadcast_stream_resolution().await;
        self.stop_primary_if_unconsumed("The last viewer of 'primary' is shown another display.")
            .await;
    }

    /// A page of the host's monitors goes on to another display on the same socket: it leaves the
    /// one it was on, which stays laid out as it is, so that going back changes no mode. A primary
    /// other pages still stream keeps its capture.
    pub(crate) fn leave_display(&self, display_id: &str, client: ClientId) {
        let watched = {
            let mut reg = self.reg.lock();
            if display_id == PRIMARY_DISPLAY {
                reg.co_controllers.retain(|(c, _)| *c != client);
                reg.beside_audio.remove(&client);
            }
            if reg.owners.get(display_id) != Some(&client) {
                return;
            }
            reg.owners.remove(display_id);
            display_id == PRIMARY_DISPLAY && !reg.active_primary_consumers(Some(client)).is_empty()
        };
        if !watched && let Some(d) = self.st.lock().displays.get_mut(display_id) {
            d.video_active = false;
            d.stop_signaled = false;
        }
    }

    /// Drop the displays pages left ([`Self::leave_display`]) that none came back to.
    pub(crate) fn drop_left_displays(&self) {
        if !self.deps.display.host_monitors() {
            return;
        }
        let owned: HashSet<String> = self.reg.lock().owners.keys().cloned().collect();
        let left: Vec<String> = {
            let mut st = self.st.lock();
            let left: Vec<String> = st
                .displays
                .iter()
                .filter(|(id, d)| !d.video_active && !owned.contains(*id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &left {
                st.displays.remove(id);
                st.layouts.remove(id);
            }
            left
        };
        let mut reg = self.reg.lock();
        for id in left {
            reg.links.remove(&id);
        }
    }

    fn start_backpressure_task_if_display(&self, display_id: &str) {
        if self.st.lock().displays.contains_key(display_id) {
            self.start_backpressure_task(display_id);
        }
    }

    /// Drop a pending deferred rejoin: a `STOP_VIDEO` or a disconnect after a throttled resume
    /// supersedes it, or it would un-pause a tab that is hidden again.
    pub(crate) fn cancel_deferred_rejoin(&self, client: ClientId) {
        if let Some(task) = self.st.lock().deferred_rejoins.remove(&client) {
            task.abort();
        }
        self.reg.lock().waking.remove(&client);
    }

    /// Rejoin a rapid-resume-throttled viewer once the resume floor passes. The client already
    /// believes it resumed, so a silent discard would leave the socket paused until its stall
    /// watchdog; at most one deferred rejoin is pending per socket.
    pub(crate) fn schedule_deferred_viewer_rejoin(&self, client: &Arc<Client>, delay: f64) {
        if self.st.lock().deferred_rejoins.contains_key(&client.id) {
            return;
        }
        self.reg.lock().waking.insert(client.id);
        let service = self.arc();
        let id = client.id;
        let client = client.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(delay.max(0.05))).await;
            let (present, paused, display) = {
                let reg = service.reg.lock();
                (
                    reg.clients.contains_key(&id),
                    reg.video_paused.contains(&id),
                    reg.shown_to(id).to_string(),
                )
            };
            if present && paused {
                service.st.lock().last_start_video.insert(id, now());
                service.reg.lock().video_paused.remove(&id);
                if client
                    .send(Frame::text(format!("PIPELINE_RESETTING {display}")))
                    .await
                    .is_ok()
                {
                    // A controller tab-hide can tear the capture down mid-resume; an IDR request
                    // is then a no-op and the reset decoder would wait forever.
                    if service.reg.lock().running.contains(&display) {
                        service.schedule_idr_for_page(id, &display);
                    } else {
                        service.ensure_viewer_capture().await;
                    }
                }
            }
            service.st.lock().deferred_rejoins.remove(&id);
            service.reg.lock().waking.remove(&id);
        });
        self.st.lock().deferred_rejoins.insert(id, task);
    }

    // ---- the layout pass --------------------------------------------------------------------------

    /// Rebuild the virtual desktop layout for every connected client, starting captures only
    /// for those with `video_active`. Self-serializing: a call during a pass coalesces into one
    /// follow-up pass, so state converges on the latest request without a reconfigure storm.
    pub async fn reconfigure_displays(&self) {
        let Some(mut guard) = self.layout_turn() else {
            debug!(target: "ws", "Reconfiguration already in progress; coalescing this request.");
            return;
        };
        loop {
            self.reconfigure_pending.store(false, Ordering::Relaxed);
            self.reconfigure_locked().await;
            self.settle_viewers().await;
            drop(guard);
            if !self.layout_requested() {
                return;
            }
            guard = match self.reconfigure_lock.try_lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
        }
    }

    /// The reconfigure lock, or `None` with the request left to whoever holds it: every holder
    /// runs a pass once it lets go of a lock something asked for meanwhile
    /// (`layout_requested`). The request is flagged before the second try, so a holder letting
    /// go between the two is either seen gone or sees the flag.
    fn layout_turn(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if let Ok(guard) = self.reconfigure_lock.try_lock() {
            return Some(guard);
        }
        self.reconfigure_pending.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.reconfigure_lock.try_lock().ok()
    }

    /// Whether a pass was asked for while the reconfigure lock was held, read by its holder once
    /// it let go. A failed try for the lock is a plain load, so without this fence and
    /// `layout_turn`'s the asker and the holder could each read the other's state from before
    /// its write, and the request would wait for a pass nothing runs.
    fn layout_requested(&self) -> bool {
        fence(Ordering::SeqCst);
        self.reconfigure_pending.load(Ordering::Relaxed)
    }

    /// Tell every display's client the pipeline stopped on a reconfigure abort, keeping
    /// `video_active`: a transient abort must not permanently stop healthy displays, so the next
    /// successful pass restarts them and sends `VIDEO_STARTED`.
    async fn signal_all_displays_stopped(&self) {
        let ids: Vec<String> = self.st.lock().display_ids();
        for display_id in ids {
            self.signal_display_stopped(&display_id).await;
        }
    }

    async fn signal_display_stopped(&self, display_id: &str) {
        let owner = {
            let reg = self.reg.lock();
            reg.owners
                .get(display_id)
                .and_then(|o| reg.clients.get(o).cloned())
        };
        if let Some(owner) = owner
            && owner
                .send_bounded(Frame::text("VIDEO_STOPPED"), BOUNDED_SEND_SECONDS)
                .await
                .is_ok()
            && let Some(d) = self.st.lock().displays.get_mut(display_id)
        {
            d.stop_signaled = true;
        }
    }

    /// Drop a display that cannot stream: its compositor output and capture go, its entry is
    /// unregistered, and its client is killed with the reason. Where others stay beside the
    /// primary, the pass's holder lays them out once more.
    async fn drop_display(&self, display_id: &str, reason: &str, close_message: &str) {
        if Self::is_wayland() {
            self.deps.display.wayland_destroy_output(display_id).await;
        }
        self.stop_capture_for_display(display_id).await;
        let attached: Vec<String> = {
            let mut st = self.st.lock();
            st.displays.remove(display_id);
            st.layouts.remove(display_id);
            st.displays
                .keys()
                .filter(|d| *d != PRIMARY_DISPLAY)
                .cloned()
                .collect()
        };
        if Self::is_wayland() {
            self.deps.display.retire_session_screens(&attached).await;
        }
        let owner = {
            let mut reg = self.reg.lock();
            reg.links.remove(display_id);
            let owner = reg.owners.remove(display_id);
            owner.and_then(|o| reg.clients.get(&o).cloned())
        };
        error!(target: "ws", "Secondary display '{display_id}' dropped: {reason}");
        if !attached.is_empty() {
            // The displays left were placed around the one that is gone.
            self.reconfigure_pending.store(true, Ordering::Relaxed);
        }
        if let Some(owner) = owner {
            if owner
                .send_bounded(Frame::text(format!("KILL {reason}")), BOUNDED_SEND_SECONDS)
                .await
                .is_err()
            {
                return;
            }
            owner.close(1008, close_message).await;
        }
    }

    async fn apply_dropped(&self, dropped: Vec<DroppedDisplay>, close_message: &str) {
        for DroppedDisplay { display_id, reason } in dropped {
            self.drop_display(&display_id, &reason, close_message).await;
        }
    }

    /// One reconfiguration pass, under the reconfigure lock: swap in a multi-monitor-capable
    /// window manager, compute the union layout, decide per running capture whether it follows
    /// the layout live, realize the layout, clamp to what the server realized, dropping displays
    /// that cannot exist, then start the active captures and broadcast the result. A capture
    /// that did not come up yields a verdict rather than a page stuck on its waiting message.
    async fn reconfigure_locked(&self) {
        let wayland = Self::is_wayland();
        let count = self.st.lock().displays.len();
        if !wayland {
            self.deps.display.ensure_window_manager(count).await;
        }
        if count == 0 {
            self.stop_captures().await;
            self.st.lock().primary_left = None;
            warn!(target: "ws", "No display clients connected. Video pipelines remain stopped.");
            if !wayland {
                self.deps.display.retire_displays().await;
            } else {
                let mut empty = Layouts::new();
                self.deps
                    .display
                    .wayland_layout_before_start(&mut empty, &HashSet::new(), 1.0)
                    .await;
            }
            self.settle_host(false).await;
            return;
        }
        self.settle_host(false).await;
        // A host's monitors stand whether or not a page streams the first: one no page opened yet
        // has the size the host says.
        let primary_known = {
            let st = self.st.lock();
            st.displays.contains_key(PRIMARY_DISPLAY) || st.layouts.contains_key(PRIMARY_DISPLAY)
        };
        let root = if self.deps.display.host_monitors() && !primary_known {
            self.deps.display.current_root_size().await
        } else {
            None
        };
        debug!(target: "ws", "Calculating new extended desktop layout from ALL clients...");
        let Some((mut layouts, mut total_w, mut total_h, stream_fps)) = self.compute_layouts(root)
        else {
            error!(target: "ws", "Calculated total display size is zero. Aborting reconfiguration.");
            self.signal_all_displays_stopped().await;
            return;
        };
        // The single-display total still needs the framebuffer alignment.
        total_w = (total_w + 7) & !7;
        self.st.lock().layouts = layouts.clone();
        info!(target: "ws", "Layout calculated: Total Size={total_w}x{total_h}. Layouts: {}", crate::display::layouts_literal(&layouts));

        let mut keep = self.classify_running_captures(&layouts).await;
        if !wayland {
            self.retarget_kept_x11(&layouts, &mut keep, total_w, total_h)
                .await;
            // The logical-monitor path fits `layouts` to the realized root in place. The clamp
            // below fits the request itself, so that it sees every display the root could not
            // hold, and the pages are told their clamped sizes.
            let requested = layouts.clone();
            if !self
                .deps
                .display
                .apply_extended_layout(&mut layouts, total_w, total_h, stream_fps)
                .await
            {
                warn!(target: "ws", "The extended layout {total_w}x{total_h} could not be realized; clamping to the realized size below.");
            }
            if self.deps.display.host_monitors() {
                let refused: Vec<String> = requested
                    .keys()
                    .filter(|display_id| !layouts.contains_key(*display_id))
                    .cloned()
                    .collect();
                for display_id in refused {
                    keep.remove(&display_id);
                    self.drop_display(&display_id, NO_MONITOR, "Extended layout unrealizable")
                        .await;
                }
                (total_w, total_h) = crate::display::layout_extent(&layouts);
                self.take_monitor_sizes(&requested, &layouts, &mut keep)
                    .await;
            } else {
                layouts = requested;
            }
            self.clamp_to_realized_root(
                &mut layouts,
                &mut keep,
                &mut total_w,
                &mut total_h,
                stream_fps,
            )
            .await;
        } else {
            let scale = self.primary_scale();
            let outcome = self
                .deps
                .display
                .wayland_layout_before_start(&mut layouts, &keep, scale)
                .await;
            for display_id in &outcome.restart {
                keep.remove(display_id);
                self.stop_capture_for_display(display_id).await;
            }
            if outcome.reanchored && keep.remove(PRIMARY_DISPLAY) {
                self.stop_capture_for_display(PRIMARY_DISPLAY).await;
            }
            for dropped in &outcome.dropped {
                keep.remove(&dropped.display_id);
            }
            self.apply_dropped(outcome.dropped, "Secondary display unrealizable")
                .await;
        }
        self.st.lock().layouts = layouts.clone();
        let mut order: Vec<String> = layouts.keys().cloned().collect();
        order.sort_by_key(|d| (d != PRIMARY_DISPLAY, d.clone()));
        for display_id in &order {
            if !self.st.lock().layouts.contains_key(display_id) {
                continue;
            }
            self.start_or_follow(display_id, &layouts, &keep).await;
            if wayland && display_id == PRIMARY_DISPLAY {
                self.wayland_after_primary(&mut layouts, &mut keep).await;
            }
        }
        self.verdict_on_captures(&layouts, &keep).await;
        let paged = self.st.lock().displays.contains_key(PRIMARY_DISPLAY);
        let watched = !self.reg.lock().active_primary_consumers(None).is_empty();
        if !paged && watched {
            // The pass may have stopped what the viewers watch, and no page asks for it again.
            self.ensure_viewer_capture().await;
        }
        let primary_layout = self.st.lock().layouts.get(PRIMARY_DISPLAY).copied();
        if wayland && let Some(primary) = primary_layout {
            // Last: the primary's view is as big as what it captures, and the capture is live at
            // its new size only past the barrier above.
            let scale = self.primary_scale();
            self.deps
                .display
                .wayland_size_screen(primary.w, primary.h, scale, false)
                .await;
        }
        self.broadcast_stream_resolution().await;
        self.broadcast_display_config().await;
        debug!(target: "ws", "Display reconfiguration finished successfully.");
    }

    /// The primary's scale, the one it was left with once its page is gone.
    fn primary_scale(&self) -> f64 {
        let st = self.st.lock();
        st.displays
            .get(PRIMARY_DISPLAY)
            .map(|d| d.scale)
            .or(st.primary_left)
            .unwrap_or(1.0)
    }

    /// The union layout from all display clients, and the fastest stream: a real display's
    /// refresh caps what a vsynced application shows, so its modes never run slower than that.
    /// Each display's size is marked laid out (`DisplayState::laid_out`), and a primary the
    /// feedback guard clamps no longer stands on its page's request, which asked for the size
    /// refused. A primary whose page left stands as it was last laid out while a second display's
    /// page stays; without either there is nothing to extend and no layout, except where the
    /// displays are the host's monitors, which stand by themselves, the first as `root` where none
    /// was laid out. Every secondary whose page has said its size is laid out, by its number. A
    /// lone one on Windows may mirror the primary instead.
    fn compute_layouts(&self, root: Option<(i32, i32)>) -> Option<(Layouts, i32, i32, f64)> {
        let monitors = self.deps.display.host_monitors();
        let mut st = self.st.lock();
        let page = st
            .displays
            .get(PRIMARY_DISPLAY)
            .map(|p| (p.width, p.height));
        let stands = monitors || st.primary_left.is_some();
        let stood = st.layouts.get(PRIMARY_DISPLAY).map(|l| (l.w, l.h));
        let stood = stood.filter(|_| stands);
        let primary = page.or(stood).or(root).filter(|(w, h)| *w > 0 && *h > 0)?;
        let side = |s: &DisplayState| match s.position.as_str() {
            "duplicate" if monitors => "duplicate",
            "left" => "left",
            "up" => "up",
            "down" => "down",
            "right" => "right",
            other => {
                warn!(target: "ws", "Invalid display position '{other}'; falling back to 'right'.");
                "right"
            }
        };
        let mut secondaries: Vec<(String, (i32, i32), String)> = st
            .displays
            .iter()
            .filter(|(d, _)| d.as_str() != PRIMARY_DISPLAY)
            .map(|(d, s)| (d.clone(), (s.width, s.height), side(s).to_string()))
            .collect();
        secondaries.sort_by_key(|(d, _, _)| (wayland_output_id(Some(d)), d.clone()));
        let mirrored = matches!(secondaries.as_slice(), [(_, _, side)] if side == "duplicate");
        secondaries.retain(|(_, (w, h), _)| mirrored || (*w > 0 && *h > 0));
        // Auto-resize feedback guard, shared with the WebRTC layout engine.
        let previous = Some(&st.layouts).filter(|l| page.is_some() && !l.is_empty());
        let sides = secondaries.iter().map(|(_, _, side)| side.as_str());
        let fed = clamp_primary_feedback(primary, previous, sides);
        let clamped = fed != primary;
        let (layouts, total_w, total_h) = extended_layout(fed, &secondaries);
        if total_w == 0 || total_h == 0 {
            return None;
        }
        let fps = layouts
            .keys()
            .map(|d| {
                st.displays
                    .get(d)
                    .map(|c| c.framerate)
                    .unwrap_or(st.seeds.framerate)
            })
            .fold(0.0, f64::max);
        if clamped && let Some(p) = st.displays.get_mut(PRIMARY_DISPLAY) {
            p.request = None;
        }
        for d in st.displays.values_mut() {
            d.laid_out = Some((d.width, d.height));
        }
        Some((layouts, total_w, total_h, fps))
    }

    /// Which running captures follow the layout live: structurally identical sessions retune
    /// in place, the rest are stopped and rebuilt. A primary whose page left has no settings but
    /// those its capture runs with, which the session's defaults need not match: its page's
    /// encoder may have been a fallback of its own.
    async fn classify_running_captures(&self, layouts: &Layouts) -> HashSet<String> {
        let _guard = self.video_capture_lock.lock().await;
        // Viewers stay on a primary whose page is gone.
        let watched = !self.reg.lock().active_primary_consumers(None).is_empty();
        let mut keep = HashSet::new();
        let running: Vec<(String, CaptureSettings)> = self
            .st
            .lock()
            .instances
            .iter()
            .map(|(d, i)| (d.clone(), i.settings.clone()))
            .collect();
        for (did, old) in running {
            let wanted = layouts.get(&did).copied().filter(|_| {
                self.st
                    .lock()
                    .displays
                    .get(&did)
                    .map_or(did == PRIMARY_DISPLAY && watched, |d| d.video_active)
            });
            let alive = wanted.is_some() && self.capture_of(&did).is_some_and(|c| c.is_capturing());
            let paged = self.st.lock().displays.contains_key(&did);
            let fresh = wanted.filter(|_| alive).and_then(|l| {
                if paged {
                    return self.capture_settings(&did, l);
                }
                Some(CaptureSettings {
                    width: l.w,
                    height: l.h,
                    capture_x: l.x,
                    capture_y: l.y,
                    ..old.clone()
                })
            });
            let kept = fresh.filter(|f| {
                let resized = (f.width, f.height) != (old.width, old.height);
                structurally_same(f, &old) && !(resized && self.asks_for_hardware_again(&did))
            });
            match kept {
                Some(mut fresh) => {
                    if self.deps.display.host_monitors() {
                        // The layout names the size asked for; what the monitor makes of it is
                        // `take_monitor_sizes`' to say.
                        (fresh.width, fresh.height) = (old.width, old.height);
                    }
                    if (fresh.width, fresh.height) != (old.width, old.height) {
                        self.settle_depth_on_resize(&did, &mut fresh);
                    }
                    self.track_capture(&did, |cs| *cs = fresh);
                    keep.insert(did);
                }
                None => self.stop_capture_locked(&did).await,
            }
        }
        keep
    }

    /// X11, kept captures: grow first, shrink after, since a region outside the root fails the
    /// grab and kills the capture thread. At the framebuffer's bound a layout past the root
    /// restarts after the mode-set. The host's monitors have no region to move, and
    /// `take_monitor_sizes` restarts those that changed; another machine's screen has none either,
    /// and its capture follows it.
    async fn retarget_kept_x11(
        &self,
        layouts: &Layouts,
        keep: &mut HashSet<String>,
        total_w: i32,
        total_h: i32,
    ) {
        if keep.is_empty() || self.deps.display.host_monitors() || self.deps.display.remote() {
            return;
        }
        let (cur_w, cur_h) = self
            .deps
            .display
            .current_root_size()
            .await
            .unwrap_or((total_w, total_h));
        let (union_w, union_h) = (cur_w.max(total_w), cur_h.max(total_h));
        let grew = (union_w, union_h) == (cur_w, cur_h)
            || self.deps.display.grow_framebuffer(union_w, union_h).await;
        let mut ids: Vec<String> = keep.iter().cloned().collect();
        ids.sort();
        for did in ids {
            let Some(layout) = layouts.get(&did).copied() else {
                continue;
            };
            if !grew && (layout.x + layout.w > cur_w || layout.y + layout.h > cur_h) {
                warn!(target: "ws", "Framebuffer grow refused (still {cur_w}x{cur_h}); capture '{did}' restarts after the mode-set.");
                keep.remove(&did);
                self.stop_capture_for_display(&did).await;
                continue;
            }
            let Some(capture) = self.capture_of(&did) else {
                continue;
            };
            match capture.update_capture_region(layout.x, layout.y, layout.w, layout.h) {
                Ok(()) => {
                    info!(target: "ws", "Re-targeted live capture '{did}' to {layout:?} (no restart).")
                }
                Err(e) => {
                    warn!(target: "ws", "Live re-target failed for '{did}' ({e}); restarting it.");
                    keep.remove(&did);
                    self.stop_capture_for_display(&did).await;
                }
            }
        }
    }

    /// Give every display the size its monitor took. A capture whose monitor keeps its size goes on
    /// untouched, whatever was `asked`; one whose monitor took the size asked for is told it, which
    /// it otherwise streams no more than it was started with; and one whose monitor took another is
    /// stopped, to be started for that.
    async fn take_monitor_sizes(
        &self,
        asked: &Layouts,
        layouts: &Layouts,
        keep: &mut HashSet<String>,
    ) {
        let size = |layout: &Layout| (layout.w, layout.h);
        for (display_id, layout) in layouts {
            let running = {
                let mut st = self.st.lock();
                if let Some(d) = st.displays.get_mut(display_id) {
                    (d.width, d.height) = (layout.w, layout.h);
                }
                if display_id == PRIMARY_DISPLAY {
                    st.seeds.display_width = layout.w;
                    st.seeds.display_height = layout.h;
                }
                let instance = st.instances.get(display_id);
                instance.map(|i| i.settings.clone())
            };
            let Some(mut settings) = running.filter(|_| keep.contains(display_id)) else {
                continue;
            };
            if (settings.width, settings.height) == size(layout) {
                continue;
            }
            let told = if asked.get(display_id).map(size) == Some(size(layout)) {
                (settings.width, settings.height) = size(layout);
                self.settle_depth_on_resize(display_id, &mut settings);
                self.track_capture(display_id, |cs| *cs = settings);
                self.capture_of(display_id).is_none_or(|capture| {
                    capture
                        .update_capture_region(layout.x, layout.y, layout.w, layout.h)
                        .inspect_err(|e| {
                            warn!(target: "ws", "Live re-target failed for '{display_id}' ({e}); restarting it.");
                        })
                        .is_ok()
                })
            } else {
                false
            };
            if !told {
                keep.remove(display_id);
                self.stop_capture_for_display(display_id).await;
            }
        }
    }

    /// X11: the server is the authority: a driver can refuse the size and leave the root as it
    /// was, and a region outside the root grabs garbage. Displays that cannot fit are dropped.
    /// When `--agent-screen` is active, layouts are clamped against the live user-output extent
    /// (`clamp_w`x`clamp_h`) rather than the agent-extended root framebuffer (`rw`x`rh`).
    async fn clamp_to_realized_root(
        &self,
        layouts: &mut Layouts,
        keep: &mut HashSet<String>,
        total_w: &mut i32,
        total_h: &mut i32,
        fps: f64,
    ) {
        let (rw, rh) = self
            .deps
            .display
            .read_realized_root((*total_w, *total_h))
            .await;
        let agent = self.agent_screen_rect();
        let (clamp_w, clamp_h) = if agent.is_some()
            && let Some((uw, uh)) = crate::display::user_extent_size()
                .await
                .filter(|&(w, h)| w > 0 && h > 0)
        {
            (uw, uh)
        } else {
            crate::display::crop_root_for_agent_screen((rw, rh), agent)
        };
        if (clamp_w, clamp_h) == (*total_w, *total_h)
            || (agent.is_some() && clamp_w >= *total_w && clamp_h >= *total_h)
        {
            return;
        }
        warn!(target: "ws", "Realized screen size {rw}x{rh} differs from target {total_w}x{total_h}; clamping display layouts to {clamp_w}x{clamp_h}.");
        let offsets = layouts.clone();
        let fit = reconcile_realized_layout(layouts, clamp_w, clamp_h);
        if fit.reanchored {
            let was = offsets.get(PRIMARY_DISPLAY).copied().unwrap_or_default();
            error!(target: "ws", "Primary at +{}+{} does not fit the realized {clamp_w}x{clamp_h} bound (root {rw}x{rh}); re-anchored at the origin.", was.x, was.y);
            if keep.remove(PRIMARY_DISPLAY) {
                self.stop_capture_for_display(PRIMARY_DISPLAY).await;
            }
        }
        for did in &fit.dropped {
            let was = offsets.get(did).copied().unwrap_or_default();
            error!(target: "ws", "Display '{did}' at +{}+{} does not fit the realized {clamp_w}x{clamp_h} bound (root {rw}x{rh}); dropping it. The X server must allow a framebuffer covering all displays (e.g. a larger Xvfb -screen) for extended layouts.", was.x, was.y);
            keep.remove(did);
            self.drop_display(
                did,
                "The X server cannot extend the desktop to fit this display.",
                "Extended layout unrealizable",
            )
            .await;
        }
        for did in &fit.clamped {
            let Some(layout) = layouts.get(did).copied() else {
                continue;
            };
            warn!(target: "ws", "Display '{did}': layout clamped to {}x{} inside the realized root.", layout.w, layout.h);
            {
                let mut st = self.st.lock();
                if let Some(d) = st.displays.get_mut(did) {
                    d.width = layout.w;
                    d.height = layout.h;
                }
                if did == PRIMARY_DISPLAY {
                    st.seeds.display_width = layout.w;
                    st.seeds.display_height = layout.h;
                }
            }
            if keep.contains(did)
                && let Some(capture) = self.capture_of(did)
            {
                let retargeted =
                    capture.update_capture_region(layout.x, layout.y, layout.w, layout.h);
                match retargeted.and_then(|()| {
                    self.capture_settings(did, layout)
                        .ok_or_else(|| "no display".to_string())
                }) {
                    Ok(fresh) => self.track_capture(did, |cs| *cs = fresh),
                    Err(e) => {
                        warn!(target: "ws", "Re-target to clamped region failed for '{did}' ({e}); restarting it.");
                        keep.remove(did);
                        self.stop_capture_for_display(did).await;
                    }
                }
            }
        }
        (*total_w, *total_h) = (clamp_w, clamp_h);
        if !fit.dropped.is_empty() || fit.reanchored || !fit.clamped.is_empty() {
            self.deps
                .display
                .apply_extended_layout(layouts, clamp_w, clamp_h, fps)
                .await;
        }
    }

    /// Start a display's capture, or push the current rates and tunables to one kept live. A
    /// primary without a page has none of its own to push, but on Wayland its kept capture is moved
    /// here; one that stopped is `reconfigure_locked`'s to start.
    async fn start_or_follow(&self, display_id: &str, layouts: &Layouts, keep: &HashSet<String>) {
        let Some(layout) = layouts.get(display_id).copied() else {
            return;
        };
        let (active, signaled) = {
            let st = self.st.lock();
            let d = st.displays.get(display_id);
            d.map_or_else(
                || (Self::is_wayland() && keep.contains(display_id), false),
                |d| (d.video_active, d.stop_signaled),
            )
        };
        if !active {
            debug!(target: "ws", "Client '{display_id}' is connected but not active. Skipping video start.");
            return;
        }
        let started = if keep.contains(display_id) {
            self.follow_layout_live(display_id).await
        } else {
            debug!(target: "ws", "Client '{display_id}' is active. Starting its capture.");
            self.start_capture_for_display(display_id, layout).await
        };
        if !started {
            error!(target: "ws", "Failed to start capture for display '{display_id}' during reconfiguration. This display will not stream.");
            return;
        }
        self.start_backpressure_task_if_display(display_id);
        // A client told VIDEO_STOPPED by a transient abort still discards frames.
        if signaled {
            let owner = {
                let reg = self.reg.lock();
                reg.owners
                    .get(display_id)
                    .and_then(|o| reg.clients.get(o).cloned())
            };
            if let Some(owner) = owner {
                let _ = owner
                    .send_bounded(Frame::text("VIDEO_STARTED"), BOUNDED_SEND_SECONDS)
                    .await;
            }
            if let Some(d) = self.st.lock().displays.get_mut(display_id) {
                d.stop_signaled = false;
            }
        }
    }

    /// A kept capture takes the settings the classification tracked: a start on the live capture
    /// reconfigures it in place on Wayland, live rates and tunables on X11.
    async fn follow_layout_live(&self, display_id: &str) -> bool {
        let Some(capture) = self.capture_of(display_id) else {
            return false;
        };
        let Some(fresh) = self
            .st
            .lock()
            .instances
            .get(display_id)
            .map(|i| i.settings.clone())
        else {
            return false;
        };
        let result = if Self::is_wayland() {
            let _guard = self.video_capture_lock.lock().await;
            let moved = capture.clone();
            let applied = fresh.clone();
            tokio::task::spawn_blocking(move || moved.start(applied))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        } else {
            capture
                .update_framerate(fresh.target_fps)
                .and_then(|()| capture.update_display_rate(fresh.display_fps))
                .and_then(|()| capture.update_video_bitrate(fresh.video_bitrate_kbps))
                .and_then(|()| capture.update_tunables(&fresh))
        };
        match result {
            Ok(()) => {
                info!(target: "ws", "Capture '{display_id}' followed the new layout live (no restart).");
                true
            }
            Err(e) => {
                error!(target: "ws", "Capture '{display_id}' could not follow the layout: {e}");
                false
            }
        }
    }

    /// Wayland, once the primary's capture carries its rectangle: its screen comes down to it
    /// before a secondary is created in the room it gave up.
    async fn wayland_after_primary(&self, layouts: &mut Layouts, keep: &mut HashSet<String>) {
        let scale = self.primary_scale();
        if let Some(primary) = layouts.get(PRIMARY_DISPLAY) {
            self.deps
                .display
                .wayland_size_screen(primary.w, primary.h, scale, false)
                .await;
        }
        let dpis: std::collections::HashMap<String, String> = layouts
            .keys()
            .map(|d| (d.clone(), self.display_dpi(d)))
            .collect();
        let outcome = self
            .deps
            .display
            .wayland_layout_after_primary(layouts, &dpis)
            .await;
        {
            let mut st = self.st.lock();
            for (did, scale) in &outcome.scales {
                if let Some(d) = st.displays.get_mut(did) {
                    d.scale = *scale;
                }
            }
        }
        for display_id in &outcome.restart {
            keep.remove(display_id);
            self.stop_capture_for_display(display_id).await;
        }
        for dropped in &outcome.dropped {
            keep.remove(&dropped.display_id);
        }
        self.apply_dropped(outcome.dropped, "Secondary display unrealizable")
            .await;
        self.st.lock().layouts = layouts.clone();
        self.deps.display.schedule_session_screen_layout(layouts);
    }

    /// A capture that did not come up yields a verdict: a secondary is dropped, the primary is
    /// told the stream stopped with `video_active` kept, so the next pass restarts it. A kept
    /// capture of a host's monitor is started once more first: the pass may have made that monitor
    /// again, after it was gone for so long that the capture counts as ended.
    async fn verdict_on_captures(&self, layouts: &Layouts, keep: &HashSet<String>) {
        let wayland = Self::is_wayland();
        for display_id in layouts.keys() {
            let active = self
                .st
                .lock()
                .displays
                .get(display_id)
                .is_some_and(|d| d.video_active);
            if !active {
                continue;
            }
            if self.capture_says_size() {
                // Barrier: the read answers only after the queued start finished.
                self.sync_wayland_realized_geometry(display_id, false).await;
            }
            let running = || {
                self.capture_of(display_id)
                    .filter(|_| self.reg.lock().running.contains(display_id))
            };
            let mut capture = running();
            if self.deps.display.host_monitors()
                && keep.contains(display_id)
                && !capture.as_ref().is_some_and(|c| c.is_capturing())
            {
                self.stop_capture_for_display(display_id).await;
                self.start_or_follow(display_id, layouts, &HashSet::new())
                    .await;
                capture = running();
            }
            if capture.as_ref().is_some_and(|c| c.is_capturing()) {
                continue;
            }
            let last_error = capture
                .filter(|_| wayland)
                .and_then(|c| c.capture_state(wayland_output_id(Some(display_id))).1);
            if display_id == PRIMARY_DISPLAY {
                match &last_error {
                    Some(e) => {
                        error!(target: "ws", "Primary capture is not live after reconfiguration: {e}.")
                    }
                    None => {
                        error!(target: "ws", "Primary capture is not live after reconfiguration.")
                    }
                }
                self.signal_display_stopped(display_id).await;
            } else {
                let reason = last_error.unwrap_or_else(|| {
                    "The capture pipeline could not start for this display (encoder session or GPU resources exhausted).".to_string()
                });
                self.drop_display(display_id, &reason, "Secondary display unrealizable")
                    .await;
            }
        }
    }

    /// Stop all capture pipelines, the audio under its own lock inside the pass's.
    pub(crate) async fn shutdown_pipelines(&self) {
        debug!(target: "ws", "Initiating unified pipeline shutdown...");
        self.reconfigure_displays().await;
        let guard = self.reconfigure_lock.lock().await;
        self.deps.audio.stop().await;
        let ids: Vec<String> = self.st.lock().display_ids();
        for display_id in ids {
            self.ensure_backpressure_stopped(&display_id, true).await;
        }
        drop(guard);
        // The page of another display that left meanwhile asked for the pass that ends its capture.
        if self.layout_requested() {
            self.reconfigure_displays().await;
        }
    }

    /// What ends once no page is left: the collectors, and every pipeline with the displays behind
    /// them. From a shutdown on the displays are left alone, which may be the other mode's by then,
    /// and only what a page seated meanwhile still started is stopped.
    pub(crate) async fn stop_for_nobody(&self) {
        self.stop_stats_collectors().await;
        {
            let mut st = self.st.lock();
            st.capture_cursor = false;
            st.last_keyframe_request.clear();
        }
        if self.stopping() {
            self.st.lock().primary_left = None;
            self.deps.audio.stop().await;
            self.stop_captures().await;
        } else {
            self.shutdown_pipelines().await;
        }
    }

    /// Stop the capture of every display that has one.
    async fn stop_captures(&self) {
        let running: Vec<String> = self.st.lock().instances.keys().cloned().collect();
        for display_id in running {
            self.stop_capture_for_display(&display_id).await;
        }
    }

    /// Shut the plane down; idempotent. Closes every socket with 4000 and no `KILL`: `KILL` is
    /// the client's terminal verdict, while a shutdown is usually a mode switch every page must
    /// recover from, which a bare close leaves its reconnect loop armed for. A page that comes from
    /// then on is told the same (`Connection::handshake`), until [`Self::begin`].
    pub async fn shutdown(&self) {
        if self.shutdown_called.swap(true, Ordering::Relaxed) {
            return;
        }
        debug!(target: "ws", "Transport shutdown initiated...");
        self.deps.places.pause();
        let port: Arc<dyn DemandTransport> = self.arc();
        self.deps.webcam.demand_detach(&port);
        let clients = self.clients();
        futures::future::join_all(clients.iter().map(|c| async move {
            if tokio::time::timeout(
                Duration::from_secs(1),
                c.close(4000, "server shutting down"),
            )
            .await
            .is_err()
            {
                c.close_abandoned();
            }
        }))
        .await;
        self.shutdown_pipelines().await;
        {
            let mut reg = self.reg.lock();
            reg.clients.clear();
            reg.video_paused.clear();
            reg.owners.clear();
            reg.links.clear();
        }
        self.deps.supervisor.set_clients_present(false);
        self.st.lock().displays.clear();
        self.stop_captures().await;
        let persistent: Vec<Arc<dyn CaptureHandle>> =
            self.st.lock().persistent.drain().map(|(_, c)| c).collect();
        for capture in persistent {
            capture.set_cursor_sink(None);
        }
        // Whoever has the turn may still have counted a page; nobody arranges the host after.
        {
            let _turn = self.host_turn.lock().await;
            self.deps.display.restore_virtual_primary().await;
        }
        if let Some(task) = self.audio_fanout.lock().take() {
            task.abort();
        }
        self.stop_stats_collectors().await;
        info!(target: "ws", "Transport shutdown complete.");
    }
}

/// The line a display's invalidations are logged with: the frame reported, whether a client
/// lost it or a relay left it out (`withheld`), and `more` reported since the last line.
///
/// The encoder answers a report on its own thread, predicting from an older frame it still
/// holds or, where none is left in its window, coding a key frame; the service never learns
/// which, so the line states only what the report asks of the encoder, and the answer is
/// pixelflux's to count (`stream_stats`).
pub(crate) fn invalidation_line(
    display_id: &str,
    frame_id: i64,
    withheld: bool,
    more: u64,
) -> String {
    let cause = if withheld {
        "left out by a relay"
    } else {
        "lost by a client"
    };
    let suffix = if more > 0 {
        format!(" (+{more} more in the last 5 s)")
    } else {
        String::new()
    };
    format!(
        "Display '{display_id}': frame {frame_id} {cause}; the encoder stops predicting from it.{suffix}"
    )
}

/// Render an absent payload value as `None` in a log line.
fn opt(value: Option<i64>) -> String {
    value
        .map(|v| v.to_string())
        .unwrap_or_else(|| "None".into())
}

/// Store the sanitized per-display tunables for the keys the payload carries: sanitizing an
/// absent key would reset the stored choice to the server default on every partial update. The
/// software-encode requests are kept apart from the effective flags, so a spell on a CPU-only
/// encoder does not pin the display to software afterwards.
fn store_stream_settings(
    d: &mut DisplayState,
    s: &ClientSettings,
    seeds: &crate::ws::state::Seeds,
) {
    let f64_of = |name: &str, v: Json| sanitize(name, Some(&v)).as_ref().and_then(json_f64);
    let i64_of = |name: &str, v: Json| sanitize(name, Some(&v)).as_ref().and_then(json_i64);
    let bool_of = |name: &str, v: bool| sanitize(name, Some(&json!(v))).and_then(|v| v.as_bool());
    if let Some(encoder) = &s.encoder
        && let Some(value) =
            sanitize("encoder", Some(&json!(encoder))).and_then(|v| v.as_str().map(str::to_string))
    {
        d.encoder = value;
        d.encoder_fallback = s.encoder_fallback.unwrap_or(false);
    }
    if let Some(v) = s.framerate.and_then(|v| f64_of("framerate", json!(v))) {
        d.framerate = v;
    }
    if let Some(v) = s.video_crf.and_then(|v| i64_of("video_crf", json!(v))) {
        d.video_crf = v;
    }
    if let Some(v) = s
        .video_fullcolor
        .and_then(|v| bool_of("video_fullcolor", v))
    {
        d.video_fullcolor = v;
    }
    if let Some(v) = s.video_10bit.and_then(|v| bool_of("video_10bit", v)) {
        d.video_10bit = v;
    }
    if let Some(v) = s
        .video_streaming_mode
        .and_then(|v| bool_of("video_streaming_mode", v))
    {
        d.video_streaming_mode = v;
    }
    if let Some(v) = s
        .jpeg_quality
        .and_then(|v| i64_of("jpeg_quality", json!(v)))
    {
        d.jpeg_quality = v;
    }
    if let Some(v) = s
        .paint_over_jpeg_quality
        .and_then(|v| i64_of("paint_over_jpeg_quality", json!(v)))
    {
        d.paint_over_jpeg_quality = v;
    }
    if let Some(v) = s
        .use_paint_over_quality
        .and_then(|v| bool_of("use_paint_over_quality", v))
    {
        d.use_paint_over_quality = v;
    }
    if let Some(v) = s
        .video_lossless_still
        .and_then(|v| bool_of("video_lossless_still", v))
    {
        d.video_lossless_still = v;
    }
    if let Some(v) = s
        .video_paintover_crf
        .and_then(|v| i64_of("video_paintover_crf", json!(v)))
    {
        d.video_paintover_crf = v;
    }
    if let Some(v) = s
        .video_paintover_burst_frames
        .and_then(|v| i64_of("video_paintover_burst_frames", json!(v)))
    {
        d.video_paintover_burst_frames = v;
    }
    if let Some(v) = s
        .video_bitrate
        .and_then(|v| f64_of("video_bitrate", json!(v)))
    {
        d.video_bitrate = v;
    }
    if s.use_cpu.is_some() || s.encoder.is_some() {
        if let Some(v) = s.use_cpu.and_then(|v| bool_of("use_cpu", v)) {
            d.use_cpu_requested = Some(v);
        }
        let was = d.use_cpu;
        d.use_cpu = effective_use_cpu(&d.encoder, d.use_cpu_requested, seeds.use_cpu);
        if d.use_cpu != was {
            info!(target: "ws", "Software encoding {} for encoder '{}'", if d.use_cpu { "enabled" } else { "disabled" }, d.encoder);
        }
    }
    if s.cpu_encode_threading.is_some() || s.encoder.is_some() {
        if let Some(v) = s
            .cpu_encode_threading
            .and_then(|v| bool_of("cpu_encode_threading", v))
        {
            d.cpu_encode_threading_requested = Some(v);
        }
        d.cpu_encode_threading = seeds.threading_for(&d.encoder, d.cpu_encode_threading_requested);
    }
    let rate_control = settings().enable_rate_control().on;
    if rate_control
        && let Some(mode) = &s.rate_control_mode
        && let Some(value) = sanitize("rate_control_mode", Some(&json!(mode)))
            .and_then(|v| v.as_str().map(str::to_string))
    {
        d.rate_control_mode = value;
    }
}

/// A primary's tunables become the session's seeds for later displays, the software-encode
/// seeds being its requests, since the effective flag would pin every later display to
/// software after one CPU-only encoder; an encoder the page fell back to stays that page's.
fn seed_session(
    seeds: &mut crate::ws::state::Seeds,
    d: &DisplayState,
    s: &ClientSettings,
    fallback_reset: bool,
) {
    if s.encoder.is_some() && !fallback_reset && !d.encoder_fallback {
        seeds.encoder.clone_from(&d.encoder);
        settings_mut().set_str("encoder", d.encoder.clone());
        settings_mut().encoder_client_set = true;
    }
    if s.framerate.is_some() {
        seeds.framerate = d.framerate;
    }
    if s.video_crf.is_some() {
        seeds.video_crf = d.video_crf;
    }
    if s.video_bitrate.is_some() {
        seeds.video_bitrate = d.video_bitrate;
    }
    if s.video_fullcolor.is_some() {
        seeds.video_fullcolor = d.video_fullcolor;
    }
    if s.video_10bit.is_some() {
        seeds.video_10bit = d.video_10bit;
    }
    if s.video_streaming_mode.is_some() {
        seeds.video_streaming_mode = d.video_streaming_mode;
    }
    if s.jpeg_quality.is_some() {
        seeds.jpeg_quality = d.jpeg_quality;
    }
    if s.paint_over_jpeg_quality.is_some() {
        seeds.paint_over_jpeg_quality = d.paint_over_jpeg_quality;
    }
    if s.use_cpu.is_some()
        && let Some(requested) = d.use_cpu_requested
    {
        seeds.use_cpu = requested;
    }
    if s.cpu_encode_threading.is_some()
        && let Some(requested) = d.cpu_encode_threading_requested
    {
        seeds.cpu_encode_threading = requested;
    }
    if s.use_paint_over_quality.is_some() {
        seeds.use_paint_over_quality = d.use_paint_over_quality;
    }
    if s.video_lossless_still.is_some() {
        seeds.video_lossless_still = d.video_lossless_still;
    }
    if s.video_paintover_crf.is_some() {
        seeds.video_paintover_crf = d.video_paintover_crf;
    }
    if s.video_paintover_burst_frames.is_some() {
        seeds.video_paintover_burst_frames = d.video_paintover_burst_frames;
    }
    if s.rate_control_mode.is_some() && settings().enable_rate_control().on {
        seeds.rc_mode.clone_from(&d.rate_control_mode);
    }
}

/// The capture's controls a steer tick retargets.
struct EncoderTarget(Arc<dyn CaptureHandle>);

impl SteerTarget for EncoderTarget {
    fn update_video_bitrate(&self, kbps: i64) -> Result<(), String> {
        self.0.update_video_bitrate(kbps as i32)
    }

    fn update_link_rate(&self, kbps: i64) {
        if let Err(e) = self.0.update_link_rate(kbps as i32) {
            debug!(target: "ws", "Link rate update failed ({e}).");
        }
    }
}

/// Ask `capture` for a key frame for `cause`, counted on `display` where the metrics are on:
/// every key frame request the plane makes goes through here.
fn request_key_frame(
    capture: &dyn CaptureHandle,
    metrics: Option<&dyn crate::ws::host::Metrics>,
    display: &str,
    cause: KeyFrameCause,
) {
    capture.request_idr_frame();
    if let Some(metrics) = metrics {
        metrics.count_keyframe_request(display, cause);
    }
}

/// What one backpressure check of `display` reaches: the owner's socket and relay and the
/// display's encoder.
struct CheckEffects<'a> {
    display: &'a str,
    capture: Option<Arc<dyn CaptureHandle>>,
    relay: Option<Arc<VideoRelay>>,
    client: Option<Arc<Client>>,
    /// Frames the relay holds back from a late path its writer paced within the last check
    /// interval, and how long the way back holds the page's acks, both read before the link
    /// is locked.
    waiting: usize,
    left_out: usize,
    left_out_bytes: usize,
    paced_bps: Option<f64>,
    path_known: PathKnown,
    round_trip: Option<RoundTrip>,
    held_back: f64,
    metrics: Option<Arc<dyn crate::ws::host::Metrics>>,
}

impl GateEffects for CheckEffects<'_> {
    fn request_idr(&mut self, cause: KeyFrameCause) {
        if let Some(capture) = &self.capture {
            request_key_frame(&**capture, self.metrics.as_deref(), self.display, cause);
        }
    }

    fn relay_ungate(&mut self, resync: bool) -> bool {
        self.relay.as_ref().is_some_and(|r| r.ungate(resync))
    }

    fn relay_hold_sync(&mut self) {
        if let Some(relay) = &self.relay {
            relay.hold_sync();
        }
    }

    fn ping_behind(&mut self) -> u64 {
        self.client.as_ref().map(|c| c.ping_behind()).unwrap_or(0)
    }

    fn ping_outstanding(&self, counter: u64) -> bool {
        self.client
            .as_ref()
            .is_some_and(|c| c.uplink.lock().ping_outstanding(counter))
    }

    fn answered(&self) -> f64 {
        self.client
            .as_ref()
            .map(|c| c.uplink.lock().answered)
            .unwrap_or(0.0)
    }

    fn gauge_sample(&mut self) {
        if let Some(client) = &self.client {
            client.ping_behind();
        }
    }

    fn heard_at(&self) -> Option<f64> {
        self.client.as_ref().map(|c| c.heard_at())
    }

    fn metrics(&mut self, client_fps: f64, rtt_ms: f64) {
        if let Some(metrics) = &self.metrics {
            metrics.set_fps(client_fps);
            metrics.set_latency(rtt_ms);
        }
    }

    fn waiting_frames(&self) -> usize {
        self.waiting
    }

    fn left_out_frames(&self) -> usize {
        self.left_out
    }

    fn left_out_bytes(&self) -> usize {
        self.left_out_bytes
    }

    fn paced_bps(&self) -> Option<f64> {
        self.paced_bps
    }

    fn path_known(&self) -> PathKnown {
        self.path_known
    }

    fn round_trip(&self) -> Option<RoundTrip> {
        self.round_trip
    }

    fn held_back(&self) -> f64 {
        self.held_back
    }
}

impl RelayHost for WsService {
    fn owns_display(&self, client: ClientId, display_id: &str) -> bool {
        self.reg.lock().owns(client, display_id)
    }

    fn holds_before(&self, display_id: &str, run: u32) -> bool {
        let references = {
            let st = self.st.lock();
            let Some(instance) = st.instances.get(display_id) else {
                return false;
            };
            pixelflux::encoders::software::h264_session_references(&instance.settings)
        };
        references > run && self.encodes_with(display_id, "x264")
    }

    fn frame_interval(&self, display_id: &str) -> f64 {
        let fps = self
            .st
            .lock()
            .displays
            .get(display_id)
            .map_or(60.0, |d| d.capture_fps());
        1.0 / fps.max(1.0)
    }

    fn relay_run(&self, display_id: &str, event: RunEvent) {
        if let Some(metrics) = &self.deps.metrics {
            metrics.count_relay_run(display_id, event);
        }
    }

    fn relay_lost(
        &self,
        client: ClientId,
        display_id: &str,
        frame_id: u16,
        reach: bool,
        paced: bool,
    ) -> bool {
        if !reach && !self.repair_taken(client, display_id, "keyframe") {
            return false;
        }
        if paced && self.deepen_references(display_id, true) {
            return true;
        }
        self.schedule_invalidation(display_id, i64::from(frame_id), true);
        true
    }

    fn with_common_frames(
        &self,
        display_id: &str,
        held: bool,
        f: &mut dyn FnMut(&mut CommonFrames<ClientId>),
    ) {
        let mut reg = self.reg.lock();
        let capture = reg.captures.get(display_id).cloned();
        let common = reg
            .common
            .entry((display_id.to_string(), held))
            .or_insert_with(|| {
                CommonFrames::new(move |frame| {
                    if let Some(capture) = &capture {
                        capture.acknowledge_reference(frame, held);
                    }
                })
            });
        f(common);
    }

    fn note_send(&self, client: ClientId, display_id: &str, item: &RelayItem) -> bool {
        let (link, watch) = {
            let reg = self.reg.lock();
            if !reg.owns(client, display_id) {
                return false;
            }
            (
                reg.links.get(display_id).cloned(),
                reg.watches.get(display_id).cloned(),
            )
        };
        if let Some(watch) = watch {
            watch.frame_sent(
                i32::from(item.frame_id),
                item.capture_ns,
                item.encode_end_ns,
                item.data.len(),
            );
        }
        #[cfg(feature = "frame-log")]
        crate::stats::frame_log::record(crate::stats::frame_log::FrameRecord {
            kind: "ws",
            capture_ns: item.capture_ns,
            encode_start_ns: item.encode_start_ns,
            encode_end_ns: item.encode_end_ns,
            bytes: item.data.len(),
            rtp_packets: 1,
            keyframe: item.data.get(1).is_some_and(|kind| kind & 0x01 != 0),
        });
        link.is_some_and(|link| {
            let mut link = link.lock();
            if item.data.first() == Some(&0x04) {
                let key = item.data.get(1).is_some_and(|kind| kind & 0x01 != 0);
                link.note_frame(item.frame_id, item.data.len(), key, now());
            }
            link.note_send(item.frame_id, item.data.len(), now())
        })
    }

    fn connection_verdict(&self, client: ClientId, poor: bool) {
        let Some(socket) = self.client(client) else {
            return;
        };
        let service = self.arc();
        tokio::spawn(async move {
            let verdict = if poor {
                "CONNECTION poor"
            } else {
                "CONNECTION ok"
            };
            service.tell(&[socket], verdict).await;
        });
    }

    fn socket_died(&self, client: ClientId) {
        self.discard(&[client]);
    }

    fn relay_finished(&self, display_id: &str, relay: &Arc<VideoRelay>) {
        let mut reg = self.reg.lock();
        if let Some(group) = reg.relays.get_mut(display_id)
            && group
                .get(&relay.client.id)
                .is_some_and(|r| Arc::ptr_eq(r, relay))
        {
            group.remove(&relay.client.id);
        }
    }

    fn note_padding(
        &self,
        client: ClientId,
        display_id: &str,
        size: usize,
    ) -> Option<(Arc<Mutex<DisplayLink>>, u64)> {
        let link = self.train_link(client, display_id, size)?;
        let sent_bytes = {
            let mut state = link.lock();
            state.sent_bytes += size as u64;
            state.pad_bytes += size as u64;
            state.sent_bytes
        };
        Some((link, sent_bytes))
    }

    fn train_link(
        &self,
        client: ClientId,
        display_id: &str,
        size: usize,
    ) -> Option<Arc<Mutex<DisplayLink>>> {
        let link = {
            let reg = self.reg.lock();
            if !reg.owns(client, display_id) {
                return None;
            }
            reg.links.get(display_id).cloned()?
        };
        let open = {
            let mut state = link.lock();
            state.backpressure_enabled && state.sound_gate(size, now())
        };
        open.then_some(link)
    }
}

impl AudioTargets for WsService {
    fn audio_targets(&self) -> Vec<Arc<Client>> {
        let reg = self.reg.lock();
        let secondary = reg.secondary_owners();
        reg.clients
            .values()
            .filter(|c| !secondary.contains(&c.id) && reg.hears_audio(c.id))
            .cloned()
            .collect()
    }

    fn audio_bitrate(&self) -> i32 {
        i32::try_from(self.st.lock().seeds.audio_bitrate).unwrap_or(128_000)
    }

    fn audio_socket_died(&self, client: ClientId) {
        self.discard(&[client]);
    }
}

#[async_trait]
impl DemandTransport for WsService {
    fn capture_candidates(&self) -> Vec<String> {
        let reg = self.reg.lock();
        let secondary = reg.secondary_owners();
        reg.clients
            .values()
            .filter(|c| !secondary.contains(&c.id) && !c.is_viewer())
            .map(|c| c.id.to_string())
            .collect()
    }

    async fn tell_capture(&self, page: &str, subject: &str, wanted: bool) -> bool {
        let Some(client) = page.parse::<ClientId>().ok().and_then(|id| self.client(id)) else {
            return false;
        };
        let message = format!("CAPTURE_DEMAND {subject} {}", i32::from(wanted));
        client
            .send_bounded(Frame::text(message), BOUNDED_SEND_SECONDS)
            .await
            .is_ok()
    }
}

#[async_trait]
impl ClipboardHost for WsService {
    fn clients(&self) -> Vec<(u64, Role)> {
        self.reg
            .lock()
            .clients
            .values()
            .map(|c| {
                (
                    c.id,
                    if c.is_viewer() {
                        Role::Viewer
                    } else {
                        Role::Controller
                    },
                )
            })
            .collect()
    }

    async fn send_text(&self, client: u64, message: String) -> bool {
        let Some(socket) = self.client(client) else {
            return false;
        };
        match crate::ws::client::send_text_to(&socket, &message, true).await {
            Ok(()) => true,
            Err(_) => {
                self.discard(&[client]);
                false
            }
        }
    }

    /// Hold a bulk sender to what the path takes, twice over: the end-to-end gauge, the only one
    /// of the two a buffer in front cannot hide, and this host's own queue, so a real-time frame
    /// is never queued behind more than one chunk.
    async fn bulk_window(&self, client: u64, len: usize) {
        let Some(socket) = self.client(client) else {
            return;
        };
        let pace = {
            let mut reg = self.reg.lock();
            reg.bulk
                .entry(client)
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Mutex::new((
                        Gauge::over(&socket.uplink.lock()),
                        TransferPacer::adaptive(),
                    )))
                })
                .clone()
        };
        {
            let mut pace = pace.lock().await;
            let (gauge, pacer) = &mut *pace;
            let verdict = socket.gauge_sample(gauge);
            pacer.pace_verdict(len, verdict, None).await;
        }
        let deadline = now() + BULK_DRAIN_TIMEOUT_S;
        while socket
            .write_backlog()
            .is_some_and(|b| b > WS_BULK_BACKLOG_BYTES as i64)
            && now() < deadline
        {
            tokio::time::sleep(Duration::from_secs_f64(WS_BULK_BACKLOG_POLL_S)).await;
        }
    }

    fn audit(&self, event: &str, mime: &str, size: usize, multipart: Option<bool>) {
        let mut fields = Map::new();
        fields.insert("mime_type".into(), json!(mime));
        fields.insert("size_bytes".into(), json!(size));
        if let Some(multipart) = multipart {
            fields.insert("multipart".into(), json!(multipart));
        }
        crate::http::audit::emit(event, fields);
    }
}

#[async_trait]
impl crate::http::tokens::ReconcileHook for WsService {
    async fn reconcile(&self) {
        self.reconcile_clients().await;
    }
}

/// Unix time, re-exported for the handler's session records.
pub(crate) fn session_time() -> f64 {
    unix_now()
}

/// The WebSockets text of an announcement: its payload's fields beside a `type` of `kind`.
pub(crate) fn announcement(kind: &str, payload: Json) -> String {
    let mut fields = match payload {
        Json::Object(fields) => fields,
        _ => Map::new(),
    };
    fields.insert("type".to_string(), Json::String(kind.to_string()));
    Json::Object(fields).to_string()
}

#[cfg(test)]
mod agent_screen_tests {
    use super::*;
    use crate::ws::testkit::Rig;

    #[tokio::test]
    async fn agent_screen_crops_ws_single_display_and_viewer_captures() {
        if crate::http::testing::rerun_alone(
            "ws::server::agent_screen_tests::agent_screen_crops_ws_single_display_and_viewer_captures",
        ) {
            return;
        }
        let rig = Rig::new();
        settings_mut().set_str("agent_screen", "1920x1080".into());
        crate::display::set_agent_screen_rect(Some((7688, 0, 1920, 1080)));
        // Simulate an X11 root of 9608x1080 (anchored agent at (7688, 0) + 1920x1080).
        *rig.display.root.lock() = Some((9608, 1080));

        let ok = rig.service.ensure_viewer_capture().await;
        crate::display::set_agent_screen_rect(None);
        assert!(ok);
        let primary_layout = rig
            .service
            .st
            .lock()
            .layouts
            .get(PRIMARY_DISPLAY)
            .copied()
            .expect("primary layout");
        assert_eq!(primary_layout, Layout::new(0, 0, 7680, 1080));
        let cap = rig.captures.of(PRIMARY_DISPLAY).expect("primary capture");
        let started = cap.starts.lock().last().cloned().expect("capture settings");
        assert_eq!(
            (
                started.capture_x,
                started.capture_y,
                started.width,
                started.height,
                started.auto_adjust_screen_capture_size,
            ),
            (0, 0, 7680, 1080, false)
        );
    }
}
