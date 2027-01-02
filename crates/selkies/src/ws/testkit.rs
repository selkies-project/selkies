/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Stand-ins for what the plane drives, recording what they are told, and the suites that run
//! the service over them, the service itself real.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::Mutex;
use pixelflux::encoders::Codec;
use pixelflux::sink::{CursorSink, Frame as PxFrame, FrameTiming, Reference, StillUpdate};
use pixelflux::{CaptureSettings, StreamInfo, StreamStats};
use serde_json::{Map, Value as Json, json};
use tokio::sync::broadcast;

use crate::audio::{AudioDecodes, AudioPacket, MicWrite};
use crate::capture::FrameBatch;
use crate::display::{Layout, Layouts};
use crate::settings::Settings;
use crate::stats::StreamSource;
use crate::webcam::demand::DemandTransport;
use crate::ws::client::testing::Page;
use crate::ws::client::{Client, ClientId, Frame, Liveness};
use crate::ws::handler::{Connection, Handshake};
use crate::ws::host::*;
use crate::ws::server::{Timings, WsService};

/// Install the default settings once, for the suites that read them.
pub fn settings_installed() {
    crate::settings::install(Settings::parse(&[], &|_| None));
}

/// What the realized-geometry barrier answers.
pub type RealizedGeometry = Result<Option<(i32, i32, f64)>, String>;

/// A `ScreenCapture` stand-in recording the live requests it is given.
pub struct FakeCapture {
    pub calls: Mutex<Vec<String>>,
    pub capturing: Mutex<bool>,
    pub starts: Mutex<Vec<CaptureSettings>>,
    pub active: Mutex<Option<String>>,
    pub tx: Mutex<Option<broadcast::Sender<Arc<FrameBatch>>>>,
    pub fail_start: Mutex<bool>,
    /// Delay the start, as a real one takes its time.
    pub start_delay: Mutex<Duration>,
    /// What the realized-geometry barrier reads back.
    pub geometry: Mutex<RealizedGeometry>,
    /// The recorded `(state, last_error)`.
    pub state: Mutex<(String, Option<String>)>,
    /// The encoder the fake capture settled on.
    pub info: Mutex<Option<StreamInfo>>,
    /// Select the encoder afresh from every start's settings.
    pub reselect_backend: Mutex<bool>,
    /// The sizes its hardware encoder refuses.
    pub hardware_refuses: Mutex<fn(i32, i32) -> bool>,
    /// Delay the actual encoder report read.
    pub info_delay: Mutex<Duration>,
    /// Desktop pixels per stream pixel, for a capture that scales.
    pub native_scale: Mutex<Option<(f64, f64)>>,
}

impl Default for FakeCapture {
    fn default() -> FakeCapture {
        FakeCapture {
            calls: Mutex::default(),
            capturing: Mutex::default(),
            starts: Mutex::default(),
            active: Mutex::default(),
            tx: Mutex::default(),
            fail_start: Mutex::default(),
            start_delay: Mutex::new(Duration::ZERO),
            geometry: Mutex::new(Ok(None)),
            state: Mutex::new(("running".into(), None)),
            info: Mutex::new(None),
            reselect_backend: Mutex::new(false),
            hardware_refuses: Mutex::new(|_, _| false),
            info_delay: Mutex::new(Duration::ZERO),
            native_scale: Mutex::new(None),
        }
    }
}

impl FakeCapture {
    fn note(&self, call: String) {
        self.calls.lock().push(call);
    }

    pub fn has(&self, call: &str) -> bool {
        self.calls.lock().iter().any(|c| c == call)
    }

    pub fn is_capturing_now(&self) -> bool {
        *self.capturing.lock()
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.calls
            .lock()
            .iter()
            .filter(|c| c.starts_with(prefix))
            .count()
    }

    /// One video frame through the capture's channel: a `0x04` header naming `reference`.
    pub fn deliver(&self, frame_id: u16, reference: u16, key: bool) {
        let mut data = vec![0x04, 0x10 | u8::from(key)];
        data.extend_from_slice(&frame_id.to_be_bytes());
        data.extend_from_slice(&[0, 0, 7, 128, 4, 56]);
        data.extend_from_slice(&reference.to_be_bytes());
        data.extend_from_slice(&[0; 100]);
        let frame = PxFrame {
            data: Arc::new(data),
            codec: Codec::H264,
            stripe_y_start: 0,
            stripe_height: 0,
            frame_id: i32::from(frame_id),
            timing: FrameTiming::default(),
            reference: Reference::None,
        };
        if let Some(tx) = self.tx.lock().as_ref() {
            let _ = tx.send(Arc::new(FrameBatch {
                frames: vec![frame],
                still: Vec::new(),
                chop: None,
            }));
        }
    }

    /// Still screen updates through the capture's channel, as a batch of their own.
    pub fn deliver_still(&self, still: Vec<StillUpdate>) {
        if let Some(tx) = self.tx.lock().as_ref() {
            let _ = tx.send(Arc::new(FrameBatch {
                frames: Vec::new(),
                still,
                chop: None,
            }));
        }
    }
}

impl StreamSource for FakeCapture {
    fn stream_info(&self) -> Option<StreamInfo> {
        std::thread::sleep(*self.info_delay.lock());
        self.info.lock().clone()
    }

    fn stream_stats(&self) -> Option<StreamStats> {
        None
    }
}

impl CaptureHandle for FakeCapture {
    fn video_to_native_scale(&self) -> Option<(f64, f64)> {
        *self.native_scale.lock()
    }

    fn start(&self, settings: CaptureSettings) -> Result<(), String> {
        if *self.fail_start.lock() {
            return Err("no encoder".into());
        }
        std::thread::sleep(*self.start_delay.lock());
        self.note(format!("start {}x{}", settings.width, settings.height));
        if *self.reselect_backend.lock() {
            let software = settings.use_cpu
                || settings.encode_node_index == -1
                || settings.video_bit_depth >= 10
                || (self.hardware_refuses.lock())(settings.width, settings.height);
            *self.info.lock() = Some(StreamInfo {
                info: pixelflux::report::StreamInfo {
                    encoder: if software { "x264" } else { "NVENC" }.into(),
                    hardware: !software,
                    encoder_reason: if software {
                        "simulated software fallback".into()
                    } else {
                        String::new()
                    },
                    codec: "h264",
                    bit_depth: settings.video_bit_depth as u32,
                    ..Default::default()
                },
                renderer: None,
            });
        }
        self.starts.lock().push(settings);
        *self.capturing.lock() = true;
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        self.note("stop".into());
        *self.capturing.lock() = false;
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<FrameBatch>> {
        let mut tx = self.tx.lock();
        tx.get_or_insert_with(|| broadcast::channel(64).0)
            .subscribe()
    }

    fn is_capturing(&self) -> bool {
        *self.capturing.lock()
    }

    fn request_idr_frame(&self) {
        self.note("idr".into());
    }

    fn request_still(&self) {
        self.note("still".into());
    }

    fn invalidate_reference(&self, frame_id: u16, withheld: bool) {
        self.note(format!("invalidate {frame_id} {withheld}"));
    }

    fn acknowledge_reference(&self, frame_id: u16, held: bool) {
        self.note(format!("acknowledge {frame_id} {held}"));
    }

    fn update_video_bitrate(&self, kbps: i32) -> Result<(), String> {
        self.note(format!("bitrate {kbps}"));
        Ok(())
    }

    fn update_link_rate(&self, kbps: i32) -> Result<(), String> {
        self.note(format!("link {kbps}"));
        Ok(())
    }

    fn update_framerate(&self, fps: f64) -> Result<(), String> {
        self.note(format!("framerate {fps}"));
        Ok(())
    }

    fn update_display_rate(&self, fps: f64) -> Result<(), String> {
        self.note(format!("display rate {fps}"));
        Ok(())
    }

    fn update_tunables(&self, _settings: &CaptureSettings) -> Result<(), String> {
        self.note("tunables".into());
        Ok(())
    }

    fn update_capture_region(&self, x: i32, y: i32, w: i32, h: i32) -> Result<(), String> {
        self.note(format!("region {x} {y} {w} {h}"));
        Ok(())
    }

    fn active_codec(&self) -> Option<String> {
        self.active.lock().clone()
    }

    fn set_cursor_sink(&self, _sink: Option<Arc<dyn CursorSink>>) {}

    fn realized_geometry(&self, _output: u32) -> RealizedGeometry {
        self.geometry.lock().clone()
    }

    fn capture_state(&self, _output: u32) -> (String, Option<String>) {
        self.state.lock().clone()
    }
}

/// One `FakeCapture` per display.
#[derive(Default)]
pub struct FakeCaptures {
    pub made: Mutex<Vec<(String, Arc<FakeCapture>)>>,
}

impl FakeCaptures {
    pub fn of(&self, display_id: &str) -> Option<Arc<FakeCapture>> {
        self.made
            .lock()
            .iter()
            .find(|(d, _)| d == display_id)
            .map(|(_, c)| c.clone())
    }

    pub fn any_runs(&self) -> bool {
        self.made.lock().iter().any(|(_, c)| c.is_capturing_now())
    }
}

impl CaptureFactory for FakeCaptures {
    fn capture(&self, display_id: &str) -> Arc<dyn CaptureHandle> {
        let capture = Arc::new(FakeCapture::default());
        self.made
            .lock()
            .push((display_id.to_string(), capture.clone()));
        capture
    }
}

/// A display server whose every request is realized, or refused at `root`. With `fits`, the
/// extended layout is fitted to `root` in place, as the logical-monitor path does. A layout of
/// the size the outputs already show sets no mode, as on that path.
#[derive(Default)]
pub struct FakeDisplay {
    pub root: Mutex<Option<(i32, i32)>>,
    pub calls: Mutex<Vec<String>>,
    pub fits: Mutex<bool>,
    /// The refresh the outputs run at: what the last mode-set or refresh request carried.
    pub refresh: Mutex<Option<f64>>,
    /// The size the last mode-set gave the outputs.
    pub shown: Mutex<Option<(i32, i32)>>,
    /// Holds the next layout request, once it is taken, until notified: a pass in flight.
    pub hold_layout: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Whether the desktop refuses a density.
    pub refuses_dpi: Mutex<bool>,
    /// The host's monitors, how many, where the displays are those; the first keeps the size
    /// `root` names.
    pub monitors: Mutex<Option<usize>>,
    /// Whether the root takes the size of each layout, as an X server's does, rather than keeping
    /// `root`.
    pub root_follows: Mutex<bool>,
    /// Whether the host was arranged for clients (`ensure_virtual_primary`) and not put back.
    pub arranged: Mutex<bool>,
}

#[async_trait]
impl Display for FakeDisplay {
    async fn ensure_window_manager(&self, _display_count: usize) {}

    async fn retire_displays(&self) {
        self.calls.lock().push("retire".into());
    }

    fn host_monitors(&self) -> bool {
        self.monitors.lock().is_some()
    }

    async fn host_monitor_count(&self) -> Option<usize> {
        *self.monitors.lock()
    }

    async fn ensure_virtual_primary(&self) {
        *self.arranged.lock() = true;
    }

    async fn restore_virtual_primary(&self) {
        *self.arranged.lock() = false;
        self.calls.lock().push("put back".into());
    }

    async fn current_root_size(&self) -> Option<(i32, i32)> {
        Some(self.root.lock().unwrap_or((1920, 1080)))
    }

    async fn grow_framebuffer(&self, _w: i32, _h: i32) -> bool {
        true
    }

    async fn apply_extended_layout(&self, layouts: &mut Layouts, w: i32, h: i32, fps: f64) -> bool {
        self.calls.lock().push(format!("layout {w}x{h}"));
        let hold = self.hold_layout.lock().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        if self.shown.lock().replace((w, h)) != Some((w, h)) {
            *self.refresh.lock() = Some(fps);
        }
        if *self.root_follows.lock() {
            *self.root.lock() = Some((w, h));
        }
        let root = *self.root.lock();
        if self.host_monitors()
            && let Some((w, h)) = root
            && let Some(primary) = layouts.get_mut(crate::core::PRIMARY_DISPLAY)
        {
            (primary.w, primary.h) = (w, h);
        }
        if *self.fits.lock()
            && let Some((rw, rh)) = root
        {
            crate::display::geometry::reconcile_realized_layout(layouts, rw, rh);
        }
        true
    }

    async fn read_realized_root(&self, fallback: (i32, i32)) -> (i32, i32) {
        if self.host_monitors() {
            return fallback;
        }
        self.root.lock().unwrap_or(fallback)
    }

    async fn refresh_output_mode(&self, fps: f64) {
        *self.refresh.lock() = Some(fps);
    }

    async fn set_dpi(&self, dpi: i32) -> bool {
        self.calls.lock().push(format!("dpi {dpi}"));
        !*self.refuses_dpi.lock()
    }

    async fn set_cursor_size(&self, _size: i32) -> bool {
        true
    }

    fn applied_dpi(&self) -> Option<i32> {
        Some(96)
    }

    async fn wayland_layout_before_start(
        &self,
        _l: &mut Layouts,
        _k: &HashSet<String>,
        _s: f64,
    ) -> LayoutOutcome {
        let hold = self.hold_layout.lock().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        LayoutOutcome::default()
    }

    async fn wayland_layout_after_primary(
        &self,
        _l: &mut Layouts,
        _d: &HashMap<String, String>,
    ) -> LayoutOutcome {
        LayoutOutcome::default()
    }

    async fn wayland_size_screen(&self, w: i32, h: i32, _s: f64, grow_only: bool) {
        self.calls
            .lock()
            .push(format!("screen {w}x{h} grow_only={grow_only}"));
    }

    async fn wayland_scale_screen(&self, _s: f64) {}

    async fn wayland_destroy_output(&self, _d: &str) {}

    async fn retire_session_screens(&self, secondaries: &[String]) {
        self.calls.lock().push(format!("retire {secondaries:?}"));
    }

    async fn wayland_set_cursor_size(&self, _size: i32) -> bool {
        true
    }

    async fn realize_wayland_dpi(&self, dpi: &str, d: &str, size: Option<(i32, i32)>) -> f64 {
        self.calls
            .lock()
            .push(format!("realize {dpi} {d} {size:?}"));
        1.0
    }

    async fn host_output_capacity(&self) -> Option<i64> {
        None
    }

    fn session_screen_capability(&self) -> (bool, String) {
        (true, String::new())
    }

    async fn probe_session_screen_capability(&self) -> (bool, String) {
        (true, String::new())
    }

    fn schedule_session_screen_layout(&self, _layouts: &Layouts) {}
}

pub struct FakeMic;

#[async_trait]
impl MicUplink for FakeMic {
    async fn open(&mut self) -> bool {
        true
    }
    async fn write(&mut self, _packet: &[u8]) -> MicWrite {
        MicWrite::Written
    }
    async fn close(&mut self) {}
}

pub struct FakeAudio {
    pub capturing: Mutex<bool>,
    /// Holds the next stop, once it is asked for, until notified.
    pub hold_stop: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub bitrates: Mutex<Vec<i32>>,
    pub formats: Mutex<Vec<(Option<String>, Option<String>)>>,
    pub decodes: Mutex<Vec<(ClientId, AudioDecodes)>>,
    pub left: Mutex<Vec<(ClientId, bool)>>,
    pub tx: broadcast::Sender<AudioPacket>,
}

impl Default for FakeAudio {
    fn default() -> Self {
        FakeAudio {
            capturing: Mutex::new(false),
            hold_stop: Mutex::new(None),
            bitrates: Mutex::new(Vec::new()),
            formats: Mutex::new(Vec::new()),
            decodes: Mutex::new(Vec::new()),
            left: Mutex::new(Vec::new()),
            tx: broadcast::channel(16).0,
        }
    }
}

#[async_trait]
impl Audio for FakeAudio {
    async fn start(&self) -> bool {
        *self.capturing.lock() = true;
        true
    }
    async fn stop(&self) {
        let hold = self.hold_stop.lock().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        *self.capturing.lock() = false;
    }
    fn is_capturing(&self) -> bool {
        *self.capturing.lock()
    }
    fn set_bitrate(&self, bps: i32) {
        self.bitrates.lock().push(bps);
    }
    fn set_format(&self, codec: Option<&str>, frame_ms: Option<&str>) {
        let pick = (codec.map(str::to_string), frame_ms.map(str::to_string));
        self.formats.lock().push(pick);
    }
    fn red_distance(&self) -> usize {
        0
    }
    fn subscribe(&self) -> broadcast::Receiver<AudioPacket> {
        self.tx.subscribe()
    }
    fn client_joined(&self, _id: ClientId) {}
    fn client_decodes(&self, id: ClientId, decodes: AudioDecodes) {
        self.decodes.lock().push((id, decodes));
    }
    async fn client_left(&self, id: ClientId, ends: bool) {
        self.left.lock().push((id, ends));
    }
    async fn apply_initial_policy(&self, _d: &str, _v: bool, _o: bool) {}
    fn mic_uplink(&self, _peer: &str) -> Box<dyn MicUplink> {
        Box::new(FakeMic)
    }
}

pub struct FakeWebcam;

#[async_trait]
impl Webcam for FakeWebcam {
    fn uplink_allowed(&self, is_viewer: bool, collaborator: bool) -> bool {
        !is_viewer || collaborator
    }
    async fn push(&self, _page: &str, _message: Bytes) -> Option<bool> {
        Some(true)
    }
    async fn demand_sync(&self, _port: Arc<dyn DemandTransport>) {}
    fn demand_detach(&self, _port: &Arc<dyn DemandTransport>) {}
}

pub struct FakeStats;

#[async_trait]
impl Stats for FakeStats {
    fn start_monitor(
        &self,
        _w: Arc<dyn Fn() -> bool + Send + Sync>,
        _t: Arc<dyn Fn() + Send + Sync>,
    ) {
    }
    async fn stop_monitor(&self) {}
    async fn rush(&self) {}
    fn host_stats(&self) -> Map<String, Json> {
        let mut host = Map::new();
        host.insert("cpu_percent".into(), json!(12.5));
        host
    }
}

#[derive(Default)]
pub struct FakeSupervisor {
    pub pending: Mutex<Vec<(String, serde_json::Value)>>,
    /// Whether a page is connected, as it was told each time.
    pub present: Mutex<Vec<bool>>,
}

impl Supervisor for FakeSupervisor {
    fn current_mode(&self) -> Option<String> {
        Some("websockets".into())
    }
    fn set_clients_present(&self, present: bool) {
        self.present.lock().push(present);
    }
    fn pending_announcements(&self) -> Vec<(String, serde_json::Value)> {
        self.pending.lock().clone()
    }
}

/// The token table, secure when a table was given.
#[derive(Default)]
pub struct FakeTokens {
    pub table: Mutex<Option<Vec<(String, TokenEntry)>>>,
    /// The table that replaces it once an entry was next looked up.
    pub next: Mutex<Option<Vec<(String, TokenEntry)>>>,
    pub mk: Mutex<Option<String>>,
}

#[async_trait]
impl Tokens for FakeTokens {
    fn is_secure(&self) -> bool {
        self.table.lock().is_some()
    }
    async fn wait_config_gate(&self) {}
    fn lookup(&self, token: &str) -> Option<TokenEntry> {
        let mut table = self.table.lock();
        let entry = table
            .as_ref()?
            .iter()
            .find(|(t, _)| t == token)
            .map(|(_, e)| e.clone());
        if let Some(next) = self.next.lock().take() {
            *table = Some(next);
        }
        entry
    }
    fn active_mk_token(&self) -> Option<String> {
        self.mk.lock().clone()
    }
}

#[derive(Default)]
pub struct FakeInput {
    pub messages: Mutex<Vec<(String, String, ClientId)>>,
    pub released: Mutex<u32>,
    /// Holds the next release of what is held, once it is asked for, until notified.
    pub hold_release: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub gamepads: Mutex<Vec<ClientId>>,
    pub lost_slots: Mutex<Vec<(ClientId, Vec<u32>)>>,
    pub lost_midi: Mutex<Vec<ClientId>>,
    pub lost_windows: Mutex<Vec<ClientId>>,
    /// Every color scheme handed to the desktop, in order.
    pub color_schemes: Mutex<Vec<String>>,
    /// Whether the host lacks a gamepad driver.
    pub without_gamepads: Mutex<bool>,
}

#[async_trait]
impl Input for FakeInput {
    async fn on_message(&self, message: &str, display_id: &str, conn_id: ClientId) {
        self.messages
            .lock()
            .push((message.to_string(), display_id.to_string(), conn_id));
    }
    async fn release_held_input(&self) {
        let hold = self.hold_release.lock().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        *self.released.lock() += 1;
    }
    async fn release_gamepads_for_conn(&self, conn_id: ClientId) {
        self.gamepads.lock().push(conn_id);
    }
    async fn release_gamepad_slots_for_conn(&self, conn_id: ClientId, lost: &[u32]) {
        self.lost_slots.lock().push((conn_id, lost.to_vec()));
    }
    fn release_midi_for_conn(&self, conn_id: ClientId) {
        self.lost_midi.lock().push(conn_id);
    }
    fn withdraw_windows(&self, conn_id: ClientId) {
        self.lost_windows.lock().push(conn_id);
    }
    async fn apply_client_keyboard_layout(&self, _layout: &str) {}
    fn apply_client_color_scheme(&self, scheme: &str) {
        self.color_schemes.lock().push(scheme.to_string());
    }
    fn finger_scroll_available(&self) -> bool {
        false
    }
    fn pen_available(&self) -> bool {
        false
    }
    fn touch_available(&self) -> bool {
        false
    }
    fn gamepads_available(&self) -> bool {
        !*self.without_gamepads.lock()
    }
    fn gamepad_motion_available(&self) -> bool {
        false
    }
    async fn current_cursor(&self) -> Option<Json> {
        None
    }
    fn current_caret(&self) -> Option<String> {
        None
    }
    fn set_system_dpi(&self, _dpi: f64) {}
    fn cursor_size_cap(&self) -> i32 {
        64
    }
    fn apps_available(&self) -> bool {
        true
    }
}

pub struct FakeClipboard;

#[async_trait]
impl Clipboard for FakeClipboard {
    async fn set_binary_enabled(&self, _enabled: bool) {}
}

/// The server-side metrics, recording each count as `(display, label)` per family.
#[derive(Default)]
pub struct FakeMetrics {
    pub keyframe_requests: Mutex<Vec<(String, &'static str)>>,
    pub gate_events: Mutex<Vec<(String, &'static str, u32)>>,
    pub relay_runs: Mutex<Vec<(String, &'static str)>>,
}

impl FakeMetrics {
    /// The key frame requests counted for `display` by `cause`.
    pub fn keyframe_requests(&self, display: &str, cause: &str) -> usize {
        self.keyframe_requests
            .lock()
            .iter()
            .filter(|(d, c)| d == display && *c == cause)
            .count()
    }

    /// Every key frame request counted for `display`, whatever its cause.
    pub fn all_keyframe_requests(&self, display: &str) -> usize {
        self.keyframe_requests
            .lock()
            .iter()
            .filter(|(d, _)| d == display)
            .count()
    }
}

impl Metrics for FakeMetrics {
    fn set_fps(&self, _fps: f64) {}

    fn set_latency(&self, _ms: f64) {}

    fn count_keyframe_request(&self, display: &str, cause: KeyFrameCause) {
        self.keyframe_requests
            .lock()
            .push((display.to_string(), cause.label()));
    }

    fn count_gate_events(&self, display: &str, event: &'static str, count: u32) {
        self.gate_events
            .lock()
            .push((display.to_string(), event, count));
    }

    fn count_relay_run(&self, display: &str, event: crate::ws::relay::RunEvent) {
        self.relay_runs
            .lock()
            .push((display.to_string(), event.label()));
    }
}

/// A service over the stand-ins, with short periods, and its pages.
pub struct Rig {
    pub service: Arc<WsService>,
    pub captures: Arc<FakeCaptures>,
    pub metrics: Arc<FakeMetrics>,
    pub display: Arc<FakeDisplay>,
    pub audio: Arc<FakeAudio>,
    pub tokens: Arc<FakeTokens>,
    pub input: Arc<FakeInput>,
    pub supervisor: Arc<FakeSupervisor>,
}

/// One page connected to the rig's service.
pub struct RigPage {
    pub page: Page,
    pub conn: Connection,
}

impl RigPage {
    pub fn client(&self) -> &Arc<Client> {
        &self.page.client
    }

    pub fn id(&self) -> ClientId {
        self.page.client.id
    }

    /// The texts this page was sent, once its queued frames were read.
    pub async fn texts(&self) -> Vec<String> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.page.texts()
    }

    pub async fn has(&self, text: &str) -> bool {
        self.texts().await.iter().any(|t| t == text)
    }

    pub async fn clear(&self) {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.page.sent.lock().clear();
    }

    pub async fn say(&mut self, text: &str) {
        let _ = self.conn.handle_text(text).await;
    }

    /// The binary frames this page was sent.
    pub fn binaries(&self) -> Vec<Bytes> {
        self.page
            .sent
            .lock()
            .iter()
            .filter_map(|f| match f {
                Frame::Binary(b) => Some(b.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Rig {
    pub fn new() -> Rig {
        Self::with_timings(Timings {
            reconnect_grace_s: 0.05,
            hidden_owner_handoff_s: 0.05,
            idle_owner_handoff_s: 3.0,
            backpressure_check_s: 3600.0,
            liveness: Liveness::default(),
        })
    }

    pub fn with_timings(timings: Timings) -> Rig {
        Rig::with(timings, |_| {}, |_, fake| fake)
    }

    /// A rig whose service is wired with what `edit` leaves of the stand-ins and fed the input
    /// `stack` builds over it, or the stand-in it is handed.
    pub fn with(
        timings: Timings,
        edit: impl FnOnce(&mut WsDeps),
        stack: impl FnOnce(&Arc<WsService>, Arc<dyn Input>) -> Arc<dyn Input>,
    ) -> Rig {
        settings_installed();
        let captures = Arc::new(FakeCaptures::default());
        let display = Arc::new(FakeDisplay::default());
        let audio = Arc::new(FakeAudio::default());
        let tokens = Arc::new(FakeTokens::default());
        let input = Arc::new(FakeInput::default());
        let metrics = Arc::new(FakeMetrics::default());
        let supervisor = Arc::new(FakeSupervisor::default());
        let mut deps = WsDeps {
            places: Default::default(),
            tokens: tokens.clone(),
            clipboard: Arc::new(FakeClipboard),
            display: display.clone(),
            captures: captures.clone(),
            audio: audio.clone(),
            webcam: Arc::new(FakeWebcam),
            stats: Arc::new(FakeStats),
            supervisor: supervisor.clone(),
            metrics: Some(metrics.clone()),
        };
        edit(&mut deps);
        let service = WsService::with_timings(deps, timings);
        service.attach_input(stack(&service, input.clone()));
        Rig {
            service,
            captures,
            metrics,
            display,
            audio,
            tokens,
            input,
            supervisor,
        }
    }

    /// A page as the handshake leaves it, without its pushes on the wire yet read.
    pub async fn connect(&self, token: &str, role: &str, slot: Option<&str>) -> Option<RigPage> {
        let page = Page::new(self.service.next_client_id(), "controller");
        self.seat(page, token, role, slot).await
    }

    /// `connect`, for a page the test made.
    pub async fn seat(
        &self,
        page: Page,
        token: &str,
        role: &str,
        slot: Option<&str>,
    ) -> Option<RigPage> {
        let who = Handshake {
            token: token.into(),
            role: role.into(),
            slot: slot.map(str::to_owned),
            ..Handshake::default()
        };
        self.enter(page, who).await.ok()
    }

    /// `seat`, for a page that says more of itself; a page that is turned away comes back with what
    /// it was told.
    pub async fn enter(&self, page: Page, who: Handshake) -> Result<RigPage, Page> {
        let mut conn = Connection::new(self.service.clone(), page.client.clone());
        if !conn.handshake(who).await {
            return Err(page);
        }
        Ok(RigPage { page, conn })
    }

    /// A legacy controller whose frames go through the socket's own writer
    /// (`Page::over_a_writer`), with the settings of tab `tab` said.
    pub async fn written(&self, tab: &str) -> RigPage {
        self.service.st.lock().last_connections.clear();
        let page = Page::over_a_writer(self.service.next_client_id(), "controller");
        let mut page = self
            .seat(page, "", "", None)
            .await
            .expect("a legacy controller connects");
        page.say(&format!(
            r#"SETTINGS,{{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"{tab}","encoder":"h264enc"}}"#
        ))
        .await;
        page
    }

    pub async fn controller(&self) -> RigPage {
        self.service.st.lock().last_connections.clear();
        self.connect("", "", None)
            .await
            .expect("a legacy controller connects")
    }

    pub async fn viewer(&self) -> RigPage {
        self.service.st.lock().last_connections.clear();
        self.connect("", "viewer", None)
            .await
            .expect("a legacy viewer connects")
    }

    /// A controller seated on the primary at 1280x720 from tab `tab`.
    pub async fn owner(&self, tab: &str) -> RigPage {
        let mut page = self.controller().await;
        page.say(&format!(
            r#"SETTINGS,{{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"{tab}","encoder":"h264enc"}}"#
        ))
        .await;
        page
    }

    pub fn primary_capture(&self) -> Arc<FakeCapture> {
        self.captures
            .of("primary")
            .expect("the primary has a capture")
    }

    pub fn layout(&self, display_id: &str) -> Option<Layout> {
        self.service.st.lock().layouts.get(display_id).copied()
    }
}

/// A SETTINGS frame's `displayPosition`-less body for a secondary.
pub fn secondary_settings(display: &str, position: &str) -> String {
    format!(
        r#"SETTINGS,{{"displayId":"{display}","displayPosition":"{position}","initialClientWidth":800,"initialClientHeight":600}}"#
    )
}

/// The `type`d JSON message a page was sent, last first.
pub fn typed(texts: &[String], kind: &str) -> Option<Json> {
    texts
        .iter()
        .rev()
        .filter_map(|t| serde_json::from_str::<Json>(t).ok())
        .find(|v| v["type"] == json!(kind))
}
