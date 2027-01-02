/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The service and engine suites: real engines and real peers, which gather on this host and
//! stop at their offer, over stand-ins for the display server and the captures. The browser's
//! side is the suites under `tests/e2e`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use parking_lot::Mutex;
use selkies_rtc::ice::IceTopology;
use selkies_rtc::sctp::Message;
use selkies_rtc::signaling::{ClientType, Inbound, Outbound, socket};
use serde_json::{Map, Value as Json, json};
use tokio::sync::broadcast;

use crate::audio::AudioPacket;
use crate::clipboard::outbound::ClipboardHost;
use crate::clipboard::{Clipboard, Payload, Policy as ClipboardPolicy, Session};
use crate::core::Role;
use crate::display::{Layout, Layouts};
use crate::http::testing::rerun_alone;
use crate::input::InputHost;
use crate::places::{Page, Places};
use crate::remote::display::RemoteDisplay;
use crate::remote::{ONE_DISPLAY, tests as remote};
use crate::session_screens::ScreenTransport;
use crate::stats::StreamWatch;
use crate::webrtc::channel::{ChannelOut, ChannelTx};
use crate::webrtc::engine::{EngineHost, PeerRequest, RtcEngine};
use crate::webrtc::host::{DisplayPlane, PipelineFactory, PixelPipelines, ServerPlane, WebRtcDeps};
use crate::webrtc::peer::{ChannelKind, PeerState};
use crate::webrtc::pipeline::{
    MediaPipeline, PipelineAudio, PipelineConfig, PipelineHost, PixelPipeline,
};
use crate::webrtc::service::{Timings, WebRtcService};
use crate::webrtc::wiring::{RtcClipboardHost, RtcInputHost};
use crate::ws::host::{CaptureHandle, LayoutOutcome};
use crate::ws::steer::{RateHold, START_KBPS, start_kbps};
use crate::ws::testkit::{
    FakeCapture, FakeCaptures, FakeClipboard, FakeInput, FakeStats, FakeSupervisor, FakeTokens,
    FakeWebcam, settings_installed,
};
use crate::ws::wiring::{Captures, DispatcherInput};

type Log = Arc<Mutex<Vec<String>>>;
type Rect = (i32, i32, i32, i32);

fn logged(log: &Log) -> Vec<String> {
    log.lock().clone()
}

/// A `MediaPipeline` stand-in logging what the service asked of it.
struct FakePipeline {
    log: Log,
    display: String,
    width: Mutex<i32>,
    height: Mutex<i32>,
    region: Mutex<Option<(i32, i32)>>,
    running: AtomicBool,
    video: AtomicBool,
    audio: AtomicBool,
    bitrate: Mutex<f64>,
    rc_mode: Mutex<String>,
    watch: Mutex<Option<Arc<StreamWatch>>>,
    fail_start: AtomicBool,
    fps: Mutex<f64>,
    /// The Wayland screen as it stands, where the capture has yet to take its size.
    standing: Mutex<Option<(i32, i32)>>,
    /// Holds the next stop, once it is asked for, until told.
    hold_stop: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakePipeline {
    fn new(
        log: &Log,
        display: &str,
        w: i32,
        h: i32,
        region: Option<(i32, i32)>,
    ) -> Arc<FakePipeline> {
        Arc::new(FakePipeline {
            log: log.clone(),
            display: display.to_string(),
            width: Mutex::new(w),
            height: Mutex::new(h),
            region: Mutex::new(region),
            running: AtomicBool::new(false),
            video: AtomicBool::new(false),
            audio: AtomicBool::new(false),
            bitrate: Mutex::new(8000.0),
            rc_mode: Mutex::new("cbr".into()),
            watch: Mutex::new(None),
            fail_start: AtomicBool::new(false),
            fps: Mutex::new(60.0),
            standing: Mutex::new(None),
            hold_stop: Mutex::default(),
        })
    }

    fn capturing(self: Arc<Self>) -> Arc<FakePipeline> {
        self.running.store(true, Ordering::Relaxed);
        self.video.store(true, Ordering::Relaxed);
        self
    }

    fn note(&self, what: String) {
        self.log.lock().push(what);
    }
}

#[async_trait]
impl MediaPipeline for FakePipeline {
    async fn start(&self, video: bool, audio: bool) -> Result<(), String> {
        self.note(format!("start {video} {audio}"));
        if self.fail_start.load(Ordering::Relaxed) {
            return Err("refused".into());
        }
        if !self.running.swap(true, Ordering::Relaxed) {
            self.video.store(video, Ordering::Relaxed);
            self.audio.store(audio, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn stop(&self) {
        self.note("stop".into());
        let hold = self.hold_stop.lock().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        self.running.store(false, Ordering::Relaxed);
        self.video.store(false, Ordering::Relaxed);
        self.audio.store(false, Ordering::Relaxed);
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn is_screen_capturing(&self) -> bool {
        self.running.load(Ordering::Relaxed) && self.video.load(Ordering::Relaxed)
    }

    async fn pause_screen(&self) -> bool {
        self.note("pause_video".into());
        let was = self.is_screen_capturing();
        self.video.store(false, Ordering::Relaxed);
        was
    }

    async fn resume_screen(&self) -> bool {
        self.note("resume_video".into());
        if !self.is_running() || self.video.load(Ordering::Relaxed) {
            return false;
        }
        self.video.store(true, Ordering::Relaxed);
        true
    }

    async fn pause_audio(&self) -> bool {
        self.note("pause_audio".into());
        let was = self.is_running() && self.audio.load(Ordering::Relaxed);
        self.audio.store(false, Ordering::Relaxed);
        was
    }

    async fn resume_audio(&self) -> bool {
        self.note("resume_audio".into());
        if !self.is_running() || self.audio.load(Ordering::Relaxed) {
            return false;
        }
        self.audio.store(true, Ordering::Relaxed);
        true
    }

    async fn revive_screen(&self) -> bool {
        self.note(format!("revive {}", self.display));
        false
    }

    async fn restart_screen(&self) {
        self.note("restart".into());
    }

    async fn update_capture_region(&self, x: i32, y: i32, w: i32, h: i32) {
        self.note(format!("region {} {x} {y} {w} {h}", self.display));
        *self.region.lock() = Some((x, y));
        *self.width.lock() = w;
        *self.height.lock() = h;
    }

    async fn follow_root(&self) {
        self.note(format!("follow {}", self.display));
        *self.region.lock() = None;
    }

    fn geometry(&self) -> (i32, i32, Option<(i32, i32)>) {
        (*self.width.lock(), *self.height.lock(), *self.region.lock())
    }

    fn set_geometry(&self, w: i32, h: i32, region: Option<(i32, i32)>) {
        *self.width.lock() = w;
        *self.height.lock() = h;
        *self.region.lock() = region;
    }

    fn framerate(&self) -> f64 {
        *self.fps.lock()
    }

    fn video_bitrate(&self) -> f64 {
        *self.bitrate.lock()
    }

    fn rc_mode(&self) -> String {
        self.rc_mode.lock().clone()
    }

    async fn apply_setting(&self, key: &str, value: &Json) {
        self.note(format!("set {key} {value}"));
        if let ("framerate", Some(fps)) = (key, value.as_f64()) {
            *self.fps.lock() = fps;
        }
    }

    async fn set_video_bitrate(&self, kbps: f64) {
        self.note(format!("bitrate {kbps}"));
        *self.bitrate.lock() = kbps;
    }

    fn set_audio_bitrate(&self, _bps: i32) {}

    async fn set_pointer_visible(&self, _visible: bool) {}

    async fn set_stereo_companion(&self, _wanted: bool) {}

    fn request_idr(&self) {
        self.note("idr".into());
    }

    fn request_still(&self) {
        self.note("still".into());
    }

    fn idr_pending(&self) -> bool {
        false
    }

    fn invalidate_reference(&self, frame_id: u16, withheld: bool) {
        self.note(format!("invalidate {frame_id} {withheld}"));
    }

    fn acknowledge_reference(&self, _frame_id: u16, _held: bool) {}

    fn set_link_rate(&self, _kbps: i64) {}

    fn shed_framerate(&self, fps: Option<f64>) {
        self.note(format!("shed {fps:?}"));
    }

    fn set_scale(&self, _scale: f64) {}

    fn scale(&self) -> f64 {
        1.0
    }

    fn refresh_tunables(&self) {}

    fn stream_watch(&self) -> Option<Arc<StreamWatch>> {
        self.watch.lock().clone()
    }

    async fn realized_geometry(&self, _output: u32) -> Option<(i32, i32, f64)> {
        let (w, h) = self
            .standing
            .lock()
            .unwrap_or((*self.width.lock(), *self.height.lock()));
        Some((w, h, 1.0))
    }

    async fn capture_state(&self, _output: u32) -> (String, Option<String>) {
        ("capturing".into(), None)
    }
}

/// A display server starting at `root`, realizing modes in `rounding`-pixel cells.
struct FakePlane {
    log: Log,
    root: Mutex<(i32, i32)>,
    rounding: i32,
    refuse_grow: AtomicBool,
    capability: Mutex<(bool, String)>,
    /// The refresh the outputs run at: what the last resize or refresh request carried.
    refresh: Mutex<Option<f64>>,
    /// Holds the next resize, once it is logged as `resizing`, until notified: a mode-set in
    /// flight.
    hold_resize: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// The size every resize comes to, whatever it asked for.
    refuses: Mutex<Option<(i32, i32)>>,
    /// The most displays an extended layout may have, where the server bounds them.
    most: Mutex<Option<usize>>,
    /// Whether the displays are the monitors of a host.
    monitors: AtomicBool,
    /// Whether the host was arranged for pages and not put back.
    arranged: AtomicBool,
}

impl FakePlane {
    fn new(log: &Log, root: (i32, i32)) -> Arc<FakePlane> {
        Arc::new(FakePlane {
            log: log.clone(),
            root: Mutex::new(root),
            rounding: 8,
            refuse_grow: AtomicBool::new(false),
            capability: Mutex::new((true, String::new())),
            refresh: Mutex::new(None),
            hold_resize: Mutex::new(None),
            refuses: Mutex::new(None),
            most: Mutex::new(None),
            monitors: AtomicBool::new(false),
            arranged: AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl DisplayPlane for FakePlane {
    fn host_monitors(&self) -> bool {
        self.monitors.load(Ordering::Relaxed)
    }

    async fn ensure_virtual_primary(&self) {
        self.arranged.store(true, Ordering::Relaxed);
    }

    async fn restore_virtual_primary(&self) {
        self.log.lock().push("restore".into());
        self.arranged.store(false, Ordering::Relaxed);
    }

    async fn ensure_window_manager(&self, _display_count: usize) {}

    async fn retire_displays(&self) {}

    async fn root_size(&self) -> Option<(i32, i32)> {
        Some(*self.root.lock())
    }

    async fn grow_framebuffer(&self, w: i32, h: i32) -> bool {
        if self.refuse_grow.load(Ordering::Relaxed) {
            self.log.lock().push(format!("refused {w} {h}"));
            return false;
        }
        self.log.lock().push(format!("grow {w} {h}"));
        *self.root.lock() = (w, h);
        true
    }

    async fn resize_display(&self, res: &str, fps: f64) -> Option<(i32, i32)> {
        let (w, h) = crate::display::geometry::parse_resize_dims(res)?;
        let w = (w + self.rounding - 1) / self.rounding * self.rounding;
        let hold = self.hold_resize.lock().take();
        if let Some(hold) = hold {
            self.log.lock().push("resizing".into());
            hold.notified().await;
        }
        *self.refresh.lock() = Some(fps);
        let (w, h) = self.refuses.lock().unwrap_or((w, h));
        self.log.lock().push(format!("root {w} {h}"));
        *self.root.lock() = (w, h);
        Some((w, h))
    }

    async fn apply_extended_layout(
        &self,
        layouts: &mut Layouts,
        w: i32,
        h: i32,
        _fps: f64,
    ) -> bool {
        if self.most.lock().is_some_and(|most| layouts.len() > most) {
            return false;
        }
        self.log.lock().push(format!("layout {w} {h}"));
        *self.root.lock() = (w, h);
        true
    }

    async fn refresh_output_mode(&self, fps: f64) {
        *self.refresh.lock() = Some(fps);
    }

    async fn set_dpi(&self, dpi: i32) -> bool {
        self.log.lock().push(format!("dpi {dpi}"));
        true
    }

    async fn set_cursor_size(&self, _size: i32) -> bool {
        true
    }

    fn applied_dpi(&self) -> Option<i32> {
        None
    }

    async fn wayland_layout_before_start(
        &self,
        _layouts: &mut Layouts,
        _keep: &HashSet<String>,
        _primary_scale: f64,
    ) -> LayoutOutcome {
        self.log.lock().push("wayland-before".into());
        LayoutOutcome::default()
    }

    async fn wayland_layout_after_primary(
        &self,
        _layouts: &mut Layouts,
        _dpis: &HashMap<String, String>,
    ) -> LayoutOutcome {
        self.log.lock().push("wayland-after".into());
        LayoutOutcome::default()
    }

    async fn wayland_size_screen(&self, w: i32, h: i32, _scale: f64, grow_only: bool) {
        self.log.lock().push(if grow_only {
            format!("grow-screen {w} {h}")
        } else {
            format!("fit-screen {w} {h}")
        });
    }

    async fn wayland_destroy_output(&self, _display_id: &str) {}

    async fn wayland_set_cursor_size(&self, _size: i32) -> bool {
        true
    }

    async fn realize_wayland_dpi(
        &self,
        _dpi: &str,
        _display_id: &str,
        _size: Option<(i32, i32)>,
    ) -> f64 {
        1.0
    }

    async fn host_output_capacity(&self) -> Option<i64> {
        None
    }

    fn session_screen_capability(&self) -> (bool, String) {
        self.capability.lock().clone()
    }

    async fn probe_session_screen_capability(&self) -> (bool, String) {
        self.capability.lock().clone()
    }

    fn schedule_session_screen_layout(&self, _layouts: &Layouts) {}

    async fn retire_session_screens(&self, _secondaries: &[String]) {}
}

/// Hands out stand-ins, the first for the primary.
struct FakeFactory {
    log: Log,
    made: Mutex<HashMap<String, Arc<FakePipeline>>>,
}

impl PipelineFactory for FakeFactory {
    fn pipeline(
        &self,
        config: PipelineConfig,
        _audio: Option<Arc<dyn PipelineAudio>>,
        _host: Weak<dyn PipelineHost>,
    ) -> Arc<dyn MediaPipeline> {
        let pipeline = FakePipeline::new(
            &self.log,
            &config.display_id,
            config.width,
            config.height,
            config.capture_region,
        );
        *pipeline.rc_mode.lock() = config.rc_mode;
        self.made.lock().insert(config.display_id, pipeline.clone());
        pipeline
    }
}

struct Rig {
    service: Arc<WebRtcService>,
    log: Log,
    plane: Arc<FakePlane>,
    factory: Arc<FakeFactory>,
    input: Arc<FakeInput>,
    tokens: Arc<FakeTokens>,
    supervisor: Arc<FakeSupervisor>,
}

impl Rig {
    fn new(root: (i32, i32), timings: Timings) -> Rig {
        Rig::with(root, timings, |_| {})
    }

    /// A rig whose service is wired with what `edit` leaves of the stand-ins.
    fn with(root: (i32, i32), timings: Timings, edit: impl FnOnce(&mut WebRtcDeps)) -> Rig {
        settings_installed();
        let log: Log = Log::default();
        let plane = FakePlane::new(&log, root);
        let factory = Arc::new(FakeFactory {
            log: log.clone(),
            made: Mutex::new(HashMap::new()),
        });
        let input = Arc::new(FakeInput::default());
        let tokens = Arc::new(FakeTokens::default());
        let supervisor = Arc::new(FakeSupervisor::default());
        let mut deps = WebRtcDeps {
            places: Default::default(),
            tokens: tokens.clone(),
            clipboard: Arc::new(FakeClipboard),
            display: plane.clone(),
            pipelines: factory.clone(),
            audio: None,
            webcam: Arc::new(FakeWebcam),
            stats: Arc::new(FakeStats),
            supervisor: supervisor.clone(),
            metrics: None,
            rtc_metrics: None,
        };
        edit(&mut deps);
        let service = WebRtcService::with_timings(deps, IceTopology::default(), timings)
            .expect("the service builds");
        service.attach_input(input.clone());
        {
            let mut policy = service.policy.lock();
            policy.wayland = false;
            policy.second_screen = true;
            policy.enable_resize = true;
            policy.manual_resolution = false;
            policy.congestion_control = true;
        }
        Rig {
            service,
            log,
            plane,
            factory,
            input,
            tokens,
            supervisor,
        }
    }

    fn primary(&self) -> Arc<FakePipeline> {
        self.factory
            .made
            .lock()
            .get("primary")
            .cloned()
            .expect("built")
    }

    fn set_primary(&self, pipeline: Arc<FakePipeline>) {
        self.factory
            .made
            .lock()
            .insert("primary".into(), pipeline.clone());
        self.service
            .st
            .lock()
            .pipelines
            .insert("primary".into(), pipeline);
    }

    fn set_display(&self, display: &str, pipeline: Arc<FakePipeline>) {
        self.service
            .st
            .lock()
            .pipelines
            .insert(display.into(), pipeline);
    }

    fn steps(&self) -> Vec<String> {
        logged(&self.log)
    }

    /// Wait for the service's signaling client to take an offer to `id`.
    async fn signaling_up(&self, id: &str) {
        for _ in 0..1000 {
            if EngineHost::send_sdp(&*self.service, "offer", "", id)
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A real peer of the service's engine, stopping at its offer; `begin` gives it a signaling
    /// client, whose relay finds no such peer and drops the offer. That client connects in its own
    /// time, and an offer it cannot take ends the peer, so one it can is waited for.
    async fn peer(&self, id: &str, client_type: ClientType, display: &str) {
        self.signaling_up(id).await;
        self.service
            .engine
            .start_rtc_connection(PeerRequest::new(id, client_type, display))
            .await;
        assert!(
            self.service.engine.peers.lock().get(id).is_some(),
            "{id} started"
        );
    }

    fn set_flags(&self, id: &str, video_paused: bool, audio_paused: bool) {
        let mut peers = self.service.engine.peers.lock();
        let entry = peers.get_mut(id).expect("peer");
        entry.video_paused = video_paused;
        entry.audio_paused = audio_paused;
    }
}

fn quick() -> Timings {
    Timings {
        reconnect_grace_s: 0.2,
        ..Timings::default()
    }
}

/// Replay the steps, and list every moment a pinned capture lay past the root.
fn region_past_root(log: &[String], root: (i32, i32), rects: &[(&str, Rect)]) -> Vec<String> {
    let mut root = root;
    let mut rects: HashMap<String, Rect> = rects.iter().map(|(d, r)| (d.to_string(), *r)).collect();
    let mut bad = Vec::new();
    for step in log {
        let parts: Vec<&str> = step.split(' ').collect();
        match parts[0] {
            "root" | "grow" => root = (parts[1].parse().unwrap(), parts[2].parse().unwrap()),
            "region" => {
                let n = |i: usize| parts[i].parse::<i32>().unwrap();
                rects.insert(parts[1].to_string(), (n(2), n(3), n(4), n(5)));
            }
            _ => {}
        }
        for (did, (x, y, w, h)) in &rects {
            if x + w > root.0 || y + h > root.1 {
                bad.push(format!("{step}: {did} past {root:?}"));
            }
        }
    }
    bad
}

// The capture region.

#[tokio::test]
async fn capture_region_shrink_moves_before_the_root() {
    let rig = Rig::new((2368, 1304), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 2366, 1300, Some((0, 0))).capturing());
    rig.service.resize_primary_display("1918x1000").await;
    let steps = rig.steps();
    assert_eq!(
        steps[0], "region primary 0 0 1918 1000",
        "the pinned region moves first: {steps:?}"
    );
    assert!(steps[1].starts_with("root "), "{steps:?}");
    assert!(region_past_root(&steps, (2368, 1304), &[("primary", (0, 0, 2366, 1300))]).is_empty());
    assert_eq!(rig.primary().geometry(), (1918, 1000, Some((0, 0))));
    assert_eq!(*rig.plane.root.lock(), (1920, 1000));
    assert!(
        steps.iter().any(|s| s == "revive primary"),
        "a capture that ended is looked at after"
    );
}

#[tokio::test]
async fn capture_region_grow_moves_after_the_root() {
    let rig = Rig::new((1920, 1000), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1918, 1000, Some((0, 0))).capturing());
    rig.service.resize_primary_display("2366x1300").await;
    let steps = rig.steps();
    assert!(steps[0].starts_with("root "), "{steps:?}");
    assert!(steps[1].starts_with("region "), "{steps:?}");
    assert!(region_past_root(&steps, (1920, 1000), &[("primary", (0, 0, 1918, 1000))]).is_empty());
}

#[tokio::test]
async fn retiring_secondary_crops_non_8_aligned_primary_to_requested_size() {
    let rig = Rig::new((3792, 1406), quick());
    rig.set_primary(
        FakePipeline::new(&rig.log, "primary", 2506, 1406, Some((1280, 0))).capturing(),
    );
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let mut primary_entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        primary_entry.width = 2506;
        primary_entry.height = 1406;
        st.displays.insert("primary".into(), primary_entry);
        let mut secondary_entry = crate::ws::state::DisplayState::new(&seeds, None, false, None);
        secondary_entry.width = 1280;
        secondary_entry.height = 1024;
        st.displays.insert("display2".into(), secondary_entry);
        st.pipelines.insert(
            "display2".into(),
            FakePipeline::new(&rig.log, "display2", 1280, 1024, Some((0, 0))).capturing(),
        );
        st.primary_dims = Some((2506, 1406));
        st.layouts
            .insert("primary".into(), Layout::new(1280, 0, 2506, 1406));
        st.layouts
            .insert("display2".into(), Layout::new(0, 0, 1280, 1024));
    }

    rig.service.stop_display_media("display2").await;

    let steps = rig.steps();
    assert!(
        region_past_root(&steps, (3792, 1406), &[("primary", (1280, 0, 2506, 1406))]).is_empty(),
        "primary capture never lies past the shrinking root: {steps:?}"
    );
    assert_eq!(
        *rig.plane.root.lock(),
        (2512, 1406),
        "X11 mode-set rounds 2506 up to 2512 (8-pixel cell)"
    );
    assert_eq!(
        rig.primary().geometry(),
        (2506, 1406, Some((0, 0))),
        "primary stream stays cropped 1:1 to 2506x1406 instead of streaming 2512x1406"
    );
    let st = rig.service.st.lock();
    assert_eq!(st.last_resize_request, Some((2506, 1406)));
    assert_eq!(
        st.displays.get("primary").map(|d| (d.width, d.height)),
        Some((2506, 1406))
    );
}

// A change beside a layout pass.

/// A lone primary whose secondary just left, its layout still standing: the pass that retires
/// it, held inside its resize.
async fn retiring_pass(rig: &Rig) -> (Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1920, 1080, None).capturing());
    rig.service
        .st
        .lock()
        .layouts
        .insert("primary".into(), Layout::new(0, 0, 1920, 1080));
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.plane.hold_resize.lock() = Some(hold.clone());
    let service = rig.service.clone();
    let pass = tokio::spawn(async move { service.reconfigure_displays().await });
    while !rig.steps().iter().any(|s| s == "resizing") {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    (hold, pass)
}

#[tokio::test]
async fn a_rate_change_during_a_layout_pass_is_the_refresh_the_display_keeps() {
    let rig = Rig::new((1920, 1080), quick());
    let (hold, pass) = retiring_pass(&rig).await;
    let service = rig.service.clone();
    let verb = tokio::spawn(async move { service.handle_fps_change(90.0, "primary").await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        rig.primary().framerate(),
        90.0,
        "the capture takes the rate without waiting for the pass"
    );
    hold.notify_one();
    pass.await.unwrap();
    verb.await.unwrap();
    assert_eq!(
        *rig.plane.refresh.lock(),
        Some(90.0),
        "the pass's mode-set cannot leave the display at the rate it read before the change"
    );
}

/// The X outputs run at the fastest display of the layout, as WebSockets keeps them: a
/// secondary faster than the primary raises their refresh, and a primary set below it leaves
/// the refresh at the secondary's rate.
#[tokio::test]
async fn the_outputs_refresh_at_the_fastest_display_of_the_layout() {
    let rig = Rig::new((1920, 1080), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1920, 1080, None).capturing());
    rig.set_display(
        "display2",
        FakePipeline::new(&rig.log, "display2", 1280, 720, Some((1920, 0))).capturing(),
    );
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        st.displays.insert("display2".into(), entry);
        st.layouts
            .insert("primary".into(), Layout::new(0, 0, 1920, 1080));
        st.layouts
            .insert("display2".into(), Layout::new(1920, 0, 1280, 720));
    }
    rig.service.handle_fps_change(90.0, "display2").await;
    assert_eq!(
        *rig.plane.refresh.lock(),
        Some(90.0),
        "a secondary faster than the primary raises the outputs' refresh"
    );
    rig.service.handle_fps_change(30.0, "primary").await;
    assert_eq!(
        *rig.plane.refresh.lock(),
        Some(90.0),
        "a primary set below it leaves the refresh at the secondary's rate"
    );
}

#[tokio::test]
async fn a_resize_during_a_layout_pass_is_the_size_the_display_keeps() {
    let rig = Rig::new((1920, 1080), quick());
    let (hold, pass) = retiring_pass(&rig).await;
    let service = rig.service.clone();
    let verb = tokio::spawn(async move { service.on_resize_handler("1600x900", "primary").await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    hold.notify_one();
    pass.await.unwrap();
    verb.await.unwrap();
    assert_eq!(
        *rig.plane.root.lock(),
        (1600, 900),
        "the pass's mode-set cannot leave the display at the size it read before the resize"
    );
    assert_eq!(rig.primary().geometry(), (1600, 900, None));
}

#[tokio::test]
async fn capture_region_wider_and_shorter_grows_to_the_union() {
    let rig = Rig::new((1920, 1080), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1918, 1080, Some((0, 0))).capturing());
    rig.service.resize_primary_display("2366x900").await;
    let steps = rig.steps();
    assert_eq!(steps[0], "grow 2366 1080", "{steps:?}");
    assert!(steps[1].starts_with("region "), "{steps:?}");
    assert!(steps[2].starts_with("root "), "{steps:?}");
    assert!(region_past_root(&steps, (1920, 1080), &[("primary", (0, 0, 1918, 1080))]).is_empty());
}

#[tokio::test]
async fn capture_region_root_follow_and_no_capture_move_nothing() {
    let rig = Rig::new((1920, 1080), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1920, 1080, None).capturing());
    rig.service.resize_primary_display("1280x720").await;
    let steps = rig.steps();
    assert!(
        !steps
            .iter()
            .any(|s| s.starts_with("region") || s.starts_with("grow")),
        "{steps:?}"
    );
    assert_eq!(steps[0], "root 1280 720");

    let rig = Rig::new((2368, 1304), quick());
    rig.set_primary(FakePipeline::new(
        &rig.log,
        "primary",
        2366,
        1300,
        Some((0, 0)),
    ));
    rig.service.resize_primary_display("1918x1000").await;
    assert_eq!(rig.steps()[0], "root 1920 1000", "the root alone changes");
}

#[tokio::test]
async fn capture_region_layout_moves_what_the_narrower_root_leaves_out() {
    let rig = Rig::new((3200, 1080), quick());
    rig.set_primary(
        FakePipeline::new(&rig.log, "primary", 1920, 1080, Some((1280, 0))).capturing(),
    );
    rig.set_display(
        "display2",
        FakePipeline::new(&rig.log, "display2", 1280, 1080, Some((0, 0))).capturing(),
    );
    let rects = HashMap::from([
        ("primary".to_string(), (800, 0, 1920, 1080)),
        ("display2".to_string(), (0, 0, 800, 1080)),
    ]);
    rig.service.retarget_ahead_of_root(&rects, 2720, 1080).await;
    assert_eq!(
        rig.steps(),
        ["region primary 800 0 1920 1080"],
        "no grow needed"
    );

    let rig = Rig::new((3200, 1080), quick());
    rig.set_primary(
        FakePipeline::new(&rig.log, "primary", 1920, 1080, Some((1280, 0))).capturing(),
    );
    let rects = HashMap::from([("primary".to_string(), (800, 0, 1920, 1200))]);
    rig.service.retarget_ahead_of_root(&rects, 2720, 1200).await;
    assert_eq!(
        rig.steps(),
        ["grow 3200 1200", "region primary 800 0 1920 1200"]
    );

    let rig = Rig::new((3200, 1080), quick());
    rig.plane.refuse_grow.store(true, Ordering::Relaxed);
    rig.set_primary(
        FakePipeline::new(&rig.log, "primary", 1920, 1080, Some((1280, 0))).capturing(),
    );
    let rects = HashMap::from([("primary".to_string(), (800, 0, 1920, 1200))]);
    rig.service.retarget_ahead_of_root(&rects, 2720, 1200).await;
    assert_eq!(
        rig.steps(),
        ["refused 3200 1200", "region primary 800 0 1920 1080"]
    );
}

struct FakePipelineHost;

impl PipelineHost for FakePipelineHost {
    fn video_frame(&self, _display_id: &str, _frame: Arc<selkies_rtc::rtp::EncodedFrame>) {}
    fn still(&self, _display_id: &str, _updates: &[pixelflux::sink::StillUpdate]) {}
    fn still_missed(&self, _display_id: &str) {}
    fn audio_sample(&self, _stereo: bool, _sample: crate::webrtc::peer::AudioSample) {}
    fn encoder_demoted(&self, _display_id: &str, _encoder: &str) {}
    fn stream_info(&self, _display_id: &str, _info: serde_json::Map<String, Json>) {}
    fn pipeline_started(&self, _display_id: &str) {}
    fn cursor_sink(&self) -> Option<Arc<dyn pixelflux::sink::CursorSink>> {
        None
    }
    fn cursor_size_cap(&self) -> i32 {
        0
    }
}

fn config(display: &str) -> PipelineConfig {
    PipelineConfig {
        display_id: display.to_string(),
        monitor: None,
        encoder: "h264enc".into(),
        framerate: 30.0,
        video_bitrate: 8000.0,
        audio_bitrate: 128_000,
        width: 1920,
        height: 1080,
        capture_region: None,
        video_crf: 23,
        rc_mode: "cbr".into(),
        video_fullcolor: false,
        video_10bit: false,
        use_cpu: false,
        cpu_encode_threading: true,
        video_streaming_mode: true,
        use_paint_over_quality: true,
        video_lossless_still: false,
        video_paintover_crf: 18,
        video_paintover_burst_frames: 5,
        scale: 1.0,
        capture_cursor: true,
    }
}

fn host_weak() -> (Arc<dyn PipelineHost>, Weak<dyn PipelineHost>) {
    let host: Arc<dyn PipelineHost> = Arc::new(FakePipelineHost);
    let weak = Arc::downgrade(&host);
    (host, weak)
}

#[tokio::test]
async fn capture_region_revive_starts_what_ended_and_leaves_the_rest() {
    settings_installed();
    let (_host, weak) = host_weak();
    let capture = Arc::new(FakeCapture::default());
    let pipeline = PixelPipeline::new(config("primary"), capture.clone(), None, weak).into_dyn();
    pipeline.start(true, false).await.unwrap();
    assert!(capture.is_capturing_now());
    assert!(
        !pipeline.revive_screen().await,
        "a live capture is left alone"
    );
    *capture.capturing.lock() = false;
    assert!(
        pipeline.revive_screen().await,
        "an X11 capture that ended starts again"
    );
    assert!(capture.is_capturing_now());
    pipeline.pause_screen().await;
    assert!(
        !pipeline.revive_screen().await,
        "a paused capture stays paused"
    );
}

#[tokio::test]
async fn capture_region_a_consumer_start_looks_at_the_running_capture() {
    let rig = Rig::new((1920, 1080), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1920, 1080, None).capturing());
    rig.service.primary_sized.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), rig.service.start_primary_media())
        .await
        .unwrap();
    assert!(
        rig.steps().iter().any(|s| s == "revive primary"),
        "{:?}",
        rig.steps()
    );
}

// The secondary display's gate.

fn session_start(
    peer: &str,
    display: &str,
    position: &str,
) -> selkies_rtc::signaling::SessionStart {
    selkies_rtc::signaling::SessionStart {
        peer_id: peer.to_string(),
        client_type: "controller".to_string(),
        display_id: display.to_string(),
        display_position: position.to_string(),
        client_token: None,
        fullcolor_codecs: None,
        tenbit_codecs: None,
    }
}

/// A controller's side of signaling for `display`.
async fn signaling_client(
    registry: &Arc<selkies_rtc::signaling::PeerRegistry>,
    display: &str,
) -> (
    tokio::sync::mpsc::Sender<Inbound>,
    selkies_rtc::signaling::SocketOutbox,
) {
    signaling_page(registry, "controller", 1, display).await
}

/// A browser's side of signaling, in process: its hello and its session request.
async fn signaling_page(
    registry: &Arc<selkies_rtc::signaling::PeerRegistry>,
    client_type: &str,
    slot: i64,
    display: &str,
) -> (
    tokio::sync::mpsc::Sender<Inbound>,
    selkies_rtc::signaling::SocketOutbox,
) {
    let (peer_socket, outbox) = socket();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let registry = registry.clone();
    tokio::spawn(async move { registry.serve(peer_socket, rx, "test", None, None).await });
    let hello = json!({"client_type": client_type, "client_slot": slot, "display_id": display});
    tx.send(Inbound::Text(format!("HELLO client {hello}")))
        .await
        .unwrap();
    tx.send(Inbound::Text("SESSION server".into()))
        .await
        .unwrap();
    (tx, outbox)
}

async fn wait_close(outbox: &mut selkies_rtc::signaling::SocketOutbox) -> Option<(u16, String)> {
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(50), outbox.recv()).await {
            Ok(Some(Outbound::Close { code, reason })) => return Some((code, reason)),
            Ok(None) => return None,
            _ => {}
        }
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_gate_a_refused_display_gets_the_fatal_verdict() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.policy.lock().second_screen = false;
    rig.service.begin().await.unwrap();
    let registry = rig.service.peer_registry().expect("running");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_tx, mut outbox) = signaling_client(&registry, "display2").await;
    let (code, reason) = wait_close(&mut outbox).await.expect("closed");
    assert_eq!(code, 4000, "{reason}");
    assert!(reason.contains("disabled"), "{reason}");
    assert!(!rig.service.st.lock().displays.contains_key("display2"));
    assert!(rig.service.engine.peers.lock().is_empty());
    assert!(!rig.service.engine.displays.lock().contains_key("display2"));
    rig.service.shutdown().await;
}

#[tokio::test]
async fn secondary_gate_a_failed_start_leaves_no_phantom() {
    let rig = Rig::new((1920, 1080), quick());
    // No signaling client: the offer cannot be sent, the signaling socket gone.
    rig.service
        .handle_session_start(session_start("client-2", "display2", "left"))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !rig.service.st.lock().displays.contains_key("display2"),
        "unregistered again"
    );
    assert!(!rig.service.st.lock().pipelines.contains_key("display2"));
    assert!(
        !rig.service.engine.displays.lock().contains_key("display2"),
        "its graph is gone"
    );
    assert_eq!(
        rig.service.display_config_payload()["displays"],
        json!(["primary"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_gate_a_started_display_stays_registered() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.service
        .handle_session_start(session_start("client-3", "display2", "up"))
        .await;
    {
        let st = rig.service.st.lock();
        let entry = st.displays.get("display2").expect("registered");
        assert_eq!(entry.position, "up");
        assert_eq!(entry.encoder, st.seeds.encoder, "seeded");
    }
    assert!(rig.service.engine.peers.lock().get("client-3").is_some());
    rig.service.shutdown().await;
}

/// Register `display` with its page's size and side, as a page that sent both leaves it.
fn sized_display(rig: &Rig, display: &str, (w, h): (i32, i32), side: &str) {
    let mut st = rig.service.st.lock();
    let seeds = st.seeds.clone();
    let mut entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
    (entry.width, entry.height) = (w, h);
    entry.position = side.into();
    st.displays.insert(display.into(), entry);
}

/// One pass lays every display out around the primary and starts each one's capture there.
#[tokio::test]
async fn several_secondaries_are_laid_out_in_one_pass() {
    let rig = Rig::new((1280, 720), quick());
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1280, 720, None).capturing());
    sized_display(&rig, "display2", (800, 600), "right");
    sized_display(&rig, "display3", (640, 480), "right");
    sized_display(&rig, "display4", (800, 600), "down");
    rig.service.reconfigure_displays().await;
    let st = rig.service.st.lock();
    for (display, at) in [
        ("primary", Layout::new(0, 0, 1280, 720)),
        ("display2", Layout::new(1280, 0, 800, 600)),
        ("display3", Layout::new(2080, 0, 640, 480)),
        ("display4", Layout::new(0, 720, 800, 600)),
    ] {
        assert_eq!(st.layouts.get(display), Some(&at), "{display}");
        let (w, h, region) = st.pipelines[display].geometry();
        assert_eq!((w, h, region), (at.w, at.h, Some((at.x, at.y))));
        assert!(st.pipelines[display].is_running() || display == "primary");
    }
}

/// A server with outputs for three displays keeps three: the last placed goes, and the others are
/// laid out without it.
#[tokio::test]
async fn a_display_the_server_has_no_output_for_goes_alone() {
    let rig = Rig::new((1280, 720), quick());
    *rig.plane.most.lock() = Some(3);
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1280, 720, None).capturing());
    for display in ["display2", "display3", "display4"] {
        sized_display(&rig, display, (800, 600), "right");
    }
    rig.service.reconfigure_displays().await;
    let st = rig.service.st.lock();
    let left: Vec<&String> = st.layouts.keys().collect();
    assert_eq!(left, ["display2", "display3", "primary"]);
    assert!(!st.displays.contains_key("display4"));
    assert!(st.pipelines["display3"].is_running());
}

/// Past the limit a page's signaling closes with the fatal verdict, and what is there stays; a
/// page back on a display the session has is no further one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_gate_one_display_past_the_limit_is_refused() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let registry = rig.service.peer_registry().expect("running");
    for display in ["display2", "display3", "display4"] {
        sized_display(&rig, display, (800, 600), "right");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_tx, mut outbox) = signaling_client(&registry, "display5").await;
    let (code, reason) = wait_close(&mut outbox).await.expect("closed");
    assert_eq!(
        (code, reason.as_str()),
        (4000, "This server allows 4 displays.")
    );
    assert_eq!(rig.service.st.lock().displays.len(), 4);
    rig.service
        .handle_session_start(session_start("client-9", "display3", "left"))
        .await;
    assert!(rig.service.engine.peers.lock().get("client-9").is_some());
    let payload = rig.service.server_settings_payload("primary");
    assert_eq!(payload["settings"]["max_displays"]["value"], json!(4));
    rig.service.shutdown().await;
}

/// Of two pages asking at the same moment for the last place one gets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secondary_gate_two_pages_at_once_do_not_pass_the_limit() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    for display in ["display2", "display3"] {
        sized_display(&rig, display, (800, 600), "right");
    }
    let asks = ["display4", "display5", "display6", "display7"].map(|display| {
        let service = rig.service.clone();
        let start = session_start(&format!("client-{display}"), display, "right");
        tokio::spawn(async move { service.handle_session_start(start).await })
    });
    for ask in asks {
        ask.await.unwrap();
    }
    assert_eq!(rig.service.st.lock().displays.len(), 4);
    rig.service.shutdown().await;
}

/// Whether the rig's one viewer comes to stream `display`.
async fn viewer_streams(rig: &Rig, display: &str) -> bool {
    for _ in 0..200 {
        let shown: Vec<String> = {
            let peers = rig.service.engine.peers.lock();
            let viewers = peers
                .iter()
                .filter(|(_, p)| p.client_type == ClientType::Viewer);
            viewers.map(|(_, p)| p.display_id.clone()).collect()
        };
        if shown == [display] {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// A view-only link to a second display shows the primary until a controller streams that one, that
/// one while it does, and the primary again, each move a session its page starts anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_is_shown_what_a_controller_streams() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let registry = rig.service.peer_registry().expect("running");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (_page, mut outbox) = signaling_page(&registry, "viewer", -1, "display2").await;
    assert!(viewer_streams(&rig, "primary").await);
    assert!(
        !rig.service.st.lock().displays.contains_key("display2"),
        "asking for a display opens none"
    );

    let (controller, _verdicts) = signaling_client(&registry, "display2").await;
    let (code, reason) = wait_close(&mut outbox)
        .await
        .expect("sent to sign in again");
    assert_eq!(code, 1001, "{reason}");
    let (_page, mut outbox) = signaling_page(&registry, "viewer", -1, "display2").await;
    assert!(viewer_streams(&rig, "display2").await);

    controller.send(Inbound::CloseFrame).await.unwrap();
    let (code, reason) = wait_close(&mut outbox)
        .await
        .expect("sent to sign in again");
    assert_eq!(code, 1001, "{reason}");
    let (_page, _outbox) = signaling_page(&registry, "viewer", -1, "display2").await;
    assert!(viewer_streams(&rig, "primary").await);
    rig.service.shutdown().await;
}

/// A second display the host cannot hold refuses its controller for good; a viewer of it goes on
/// to the primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_displays_viewer_signs_in_again() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let registry = rig.service.peer_registry().expect("running");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_controller, mut verdicts) = signaling_client(&registry, "display2").await;
    for _ in 0..200 {
        if !rig.service.engine.peers.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_page, mut outbox) = signaling_page(&registry, "viewer", -1, "display2").await;
    assert!(viewer_streams(&rig, "display2").await);
    rig.service
        .drop_secondary("display2", "It does not fit.")
        .await;
    assert_eq!(wait_close(&mut verdicts).await.map(|c| c.0), Some(4000));
    assert_eq!(wait_close(&mut outbox).await.map(|c| c.0), Some(1001));
    rig.service.shutdown().await;
}

// A peer's lifecycle.

/// Records what an engine asks of its service, and takes any offer.
#[derive(Default)]
struct RecordingHost {
    started: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
    fail_sdp: AtomicBool,
    audio: Mutex<Vec<(String, bool)>>,
    video: Mutex<Vec<(String, bool)>>,
    messages: Mutex<Vec<(String, String)>>,
    policy_off: Mutex<HashSet<String>>,
    key_frames: Mutex<Vec<String>>,
    healed: Mutex<Vec<String>>,
    /// Makes the start of a display's media wait until told.
    held: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

#[async_trait]
impl EngineHost for RecordingHost {
    async fn start_display_media(&self, display: &str) {
        self.started.lock().push(display.to_string());
        let held = self.held.lock().clone();
        if let Some(held) = held {
            held.notified().await;
        }
    }
    async fn stop_display_media(&self, display: &str) {
        self.stopped.lock().push(display.to_string());
    }
    async fn send_sdp(&self, _kind: &str, _sdp: &str, _peer: &str) -> Result<(), String> {
        if self.fail_sdp.load(Ordering::Relaxed) {
            return Err("signaling socket gone".into());
        }
        Ok(())
    }
    async fn audio_consumer_active(&self, peer: &str, active: bool) {
        self.audio.lock().push((peer.to_string(), active));
    }
    async fn video_consumer_active(&self, peer: &str, _display: &str, active: bool) {
        self.video.lock().push((peer.to_string(), active));
    }
    async fn data_message(&self, msg: String, _display: &str, peer: &str) {
        self.messages.lock().push((peer.to_string(), msg));
    }
    async fn request_idr(&self, display: &str) {
        self.key_frames.lock().push(display.to_string());
    }
    async fn request_fresh_idr(&self, display: &str) {
        self.key_frames.lock().push(display.to_string());
    }
    fn data_healed(&self, peer: &str, _channel: &ChannelTx) {
        self.healed.lock().push(peer.to_string());
    }
    fn starts_on(&self, pipeline: &str, display: &str, viewer: bool) -> bool {
        // The rule of `settings::pipeline_starts_on`: the policy binds the primary's owner alone.
        viewer || display != "primary" || !self.policy_off.lock().contains(pipeline)
    }
}

fn engine_rig() -> (Arc<RtcEngine>, Arc<RecordingHost>) {
    settings_installed();
    let host = Arc::new(RecordingHost::default());
    let engine = RtcEngine::new(
        Arc::new(FakeTokens::default()),
        Default::default(),
        host.clone(),
        IceTopology::default(),
    )
    .expect("engine");
    (engine, host)
}

async fn start(engine: &Arc<RtcEngine>, id: &str, client_type: ClientType, display: &str) {
    engine
        .start_rtc_connection(PeerRequest::new(id, client_type, display))
        .await;
}

fn has_peer(engine: &RtcEngine, id: &str) -> bool {
    engine.peers.lock().get(id).is_some()
}

fn has_graph(engine: &RtcEngine, display: &str) -> bool {
    engine.displays.lock().contains_key(display)
}

#[tokio::test]
async fn lifecycle_a_controllers_answer_starts_the_media_and_a_viewers_does_not() {
    let (engine, host) = engine_rig();
    start(&engine, "v1", ClientType::Viewer, "primary").await;
    start(&engine, "c1", ClientType::Controller, "primary").await;
    engine.start_media_early("v1").await;
    engine.start_media_early("gone").await;
    assert!(host.started.lock().is_empty());
    engine.start_media_early("c1").await;
    assert_eq!(*host.started.lock(), ["primary"]);
    assert!(host.stopped.lock().is_empty());
    engine.stop_all_rtc_connections().await;
}

#[tokio::test]
async fn lifecycle_a_controller_gone_while_its_media_starts_leaves_none_running() {
    let (engine, host) = engine_rig();
    start(&engine, "c1", ClientType::Controller, "primary").await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *host.held.lock() = Some(hold.clone());
    let early = tokio::spawn({
        let engine = engine.clone();
        async move { engine.start_media_early("c1").await }
    });
    media_starting(&host).await;
    engine.stop_rtc_connection("c1", "controller").await;
    host.stopped.lock().clear();
    hold.notify_one();
    early.await.unwrap();
    assert_eq!(*host.stopped.lock(), ["primary"]);
}

/// Wait until the host was asked to start a display's media.
async fn media_starting(host: &RecordingHost) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.started.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the media's start");
}

#[tokio::test]
async fn lifecycle_a_peer_that_connects_and_goes_before_its_turn_starts_no_media() {
    let (engine, host) = engine_rig();
    start(&engine, "c1", ClientType::Controller, "primary").await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *host.held.lock() = Some(hold.clone());
    let answered = tokio::spawn({
        let engine = engine.clone();
        async move { engine.start_media_early("c1").await }
    });
    media_starting(&host).await;
    let connected = tokio::spawn({
        let engine = engine.clone();
        async move {
            engine.on_connection_state("c1", PeerState::Connected).await;
        }
    });
    // The key frame it asks for comes right before its turn.
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.key_frames.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the connection");
    engine.stop_rtc_connection("c1", "controller").await;
    *host.held.lock() = None;
    hold.notify_one();
    answered.await.unwrap();
    connected.await.unwrap();
    assert_eq!(*host.started.lock(), ["primary"]);
}

#[tokio::test]
async fn lifecycle_a_lone_viewer_and_a_joining_controller_share_the_graph() {
    let (engine, host) = engine_rig();
    start(&engine, "v1", ClientType::Viewer, "primary").await;
    assert!(has_peer(&engine, "v1"));
    assert!(has_graph(&engine, "primary"));
    let before = engine.displays.lock().get("primary").cloned().unwrap();
    start(&engine, "c1", ClientType::Controller, "primary").await;
    assert!(Arc::ptr_eq(
        &before,
        engine.displays.lock().get("primary").unwrap()
    ));
    assert!(has_peer(&engine, "c1"));

    engine.stop_rtc_connection("c1", "controller").await;
    assert!(!has_peer(&engine, "c1"));
    assert!(
        has_graph(&engine, "primary"),
        "the remaining viewer keeps graph and capture"
    );
    assert!(host.stopped.lock().is_empty());

    engine.stop_rtc_connection("v1", "viewer").await;
    assert_eq!(*host.stopped.lock(), ["primary"], "from the explicit stop");
    assert!(engine.displays.lock().is_empty());
}

#[tokio::test]
async fn lifecycle_a_secondary_stays_while_one_of_its_controllers_does() {
    let (engine, host) = engine_rig();
    start(&engine, "a", ClientType::Controller, "display2").await;
    start(&engine, "b", ClientType::Controller, "display2").await;
    start(&engine, "v", ClientType::Viewer, "display2").await;
    engine.stop_rtc_connection("a", "controller").await;
    assert!(has_peer(&engine, "b") && has_peer(&engine, "v"));
    assert!(has_graph(&engine, "display2"));
    assert!(host.stopped.lock().is_empty());
    engine.stop_rtc_connection("b", "controller").await;
    assert_eq!(*host.stopped.lock(), ["display2"], "the last one ends it");
    assert!(!has_graph(&engine, "display2"));
}

#[tokio::test]
async fn lifecycle_a_secondary_goes_with_its_controller() {
    let (engine, host) = engine_rig();
    start(&engine, "c1", ClientType::Controller, "primary").await;
    start(&engine, "c2", ClientType::Controller, "display2").await;
    start(&engine, "v2", ClientType::Viewer, "display2").await;
    assert!(has_graph(&engine, "display2"));
    engine.stop_rtc_connection("c2", "controller").await;
    // The orphaned viewer's connection was closed; its state event reaps it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*host.stopped.lock(), ["display2"]);
    assert!(!has_graph(&engine, "display2"));
    assert!(!has_peer(&engine, "v2"), "its viewer is closed with it");
    assert!(
        has_peer(&engine, "c1") && has_graph(&engine, "primary"),
        "the primary is untouched"
    );

    engine
        .start_rtc_connection(PeerRequest::new("v3", ClientType::Viewer, "display2"))
        .await;
    assert!(
        !has_peer(&engine, "v3"),
        "a viewer without a controller is refused"
    );
    assert!(!has_graph(&engine, "display2"));
    assert_eq!(host.stopped.lock().len(), 1, "no release churn");

    host.fail_sdp.store(true, Ordering::Relaxed);
    start(&engine, "c3", ClientType::Controller, "display2").await;
    assert!(!has_peer(&engine, "c3"));
    assert_eq!(
        host.stopped.lock().last().unwrap(),
        "display2",
        "the registration is dropped"
    );
    assert!(!has_graph(&engine, "display2"));
    assert!(has_graph(&engine, "primary") && has_peer(&engine, "c1"));

    host.fail_sdp.store(false, Ordering::Relaxed);
    start(&engine, "v4", ClientType::Viewer, "primary").await;
    host.fail_sdp.store(true, Ordering::Relaxed);
    let before = host.stopped.lock().clone();
    start(&engine, "c4", ClientType::Controller, "primary").await;
    assert!(
        has_graph(&engine, "primary"),
        "a failed start beside a viewer keeps graph and capture"
    );
    assert_eq!(*host.stopped.lock(), before);
    host.fail_sdp.store(false, Ordering::Relaxed);

    engine.stop_all_rtc_connections().await;
    assert!(engine.peers.lock().is_empty() && engine.displays.lock().is_empty());
    assert_eq!(
        host.stopped
            .lock()
            .iter()
            .filter(|d| *d == "primary")
            .count(),
        1,
        "the primary media stopped exactly once"
    );
}

#[tokio::test]
async fn lifecycle_a_self_closed_peer_is_reaped_by_its_state() {
    let (engine, host) = engine_rig();
    start(&engine, "c1", ClientType::Controller, "primary").await;
    let peer = engine.peers.lock().get("c1").unwrap().peer.clone();
    peer.close();
    for _ in 0..40 {
        if !has_peer(&engine, "c1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!has_peer(&engine, "c1"));
    assert_eq!(*host.stopped.lock(), ["primary"]);
    assert!(engine.displays.lock().is_empty());
}

// The reconnect grace.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grace_a_reload_keeps_the_capture_and_a_departure_stops_it() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let primary = rig.primary();
    primary.running.store(true, Ordering::Relaxed);
    rig.service.primary_sized.send_replace(true);

    // A reload: stop, then a consumer reclaims within the grace.
    rig.service.schedule_primary_stop_grace();
    assert!(primary.is_running());
    assert!(rig.service.st.lock().stop_grace.is_some());
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.service.start_primary_media().await;
    assert!(
        rig.service.st.lock().stop_grace.is_none(),
        "reclaiming cancels the pending stop"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(primary.is_running(), "kept warm");
    assert!(!rig.steps().iter().any(|s| s == "stop"));

    // A real departure: nobody reclaims.
    rig.service.schedule_primary_stop_grace();
    assert!(primary.is_running(), "still running within the grace");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!primary.is_running(), "stopped once the grace elapses");
    assert_eq!(rig.steps().iter().filter(|s| *s == "stop").count(), 1);

    // A consumer present at expiry keeps it, even without a cancel.
    primary.running.store(true, Ordering::Relaxed);
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.service.schedule_primary_stop_grace();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(primary.is_running());

    // A canceled grace stops nothing.
    rig.service.schedule_primary_stop_grace();
    rig.service.cancel_primary_stop_grace();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(primary.is_running());
    assert!(rig.service.st.lock().stop_grace.is_none());
    rig.service.shutdown().await;
}

#[tokio::test]
async fn grace_a_secondarys_stop_is_immediate() {
    let rig = Rig::new((1920, 1080), quick());
    let secondary = FakePipeline::new(&rig.log, "display2", 1280, 720, Some((1280, 0)));
    secondary.running.store(true, Ordering::Relaxed);
    rig.set_display("display2", secondary.clone());
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let mut entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        entry.width = 1280;
        entry.height = 720;
        st.displays.insert("display2".into(), entry);
    }
    EngineHost::stop_display_media(&*rig.service, "display2").await;
    assert!(!secondary.is_running());
    assert!(!rig.service.st.lock().displays.contains_key("display2"));
    assert!(!rig.service.st.lock().pipelines.contains_key("display2"));
}

// A declined video track.

#[tokio::test]
async fn a_channel_takes_still_updates_once_asked_clears_at_once_and_tiles_as_it_drains() {
    use crate::ws::protocol::still_message;
    use pixelflux::sink::StillUpdate;
    let tile = StillUpdate::Tile {
        stamp: 2,
        width: 64,
        height: 32,
        rect: [0, 0, 16, 16],
        png: vec![1],
        more: false,
    };
    let clear = StillUpdate::Clear {
        stamp: 3,
        width: 64,
        height: 32,
        rects: vec![[0, 0, 16, 16]],
    };
    let (channel, mut rx) = ChannelTx::recording();
    channel.send_still(&clear, still_message(&clear));
    assert!(
        rx.try_recv().is_err(),
        "a page that did not ask is sent none"
    );
    channel.start_still();
    channel.send_still(&tile, still_message(&tile));
    channel.send_still(&clear, still_message(&clear));
    assert_eq!(
        rx.try_recv().unwrap(),
        ChannelOut::Binary(still_message(&clear)),
        "the clear goes at once"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        rx.try_recv().unwrap(),
        ChannelOut::Binary(still_message(&tile)),
        "the tile once the channel drained"
    );

    let (channel, mut rx) = ChannelTx::recording();
    channel.join_still_parts();
    channel.start_still();
    channel.send_still(&tile, still_message(&tile));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut part = vec![0x08, 4, 3];
    part.extend_from_slice(&still_message(&tile));
    assert_eq!(
        rx.try_recv().unwrap(),
        ChannelOut::Binary(part.into()),
        "a page that joins parts is sent the tile as its first and last"
    );
}

/// What a display sent while a page's path was cut never reaches it, and on a still screen nothing
/// follows: a path that heals on the same connection asks for a key frame, which brings the video
/// up to date and resets the still screen's tiles, where the display sent anything through the cut.
/// So does a first connection, whose page a running capture's still screen would otherwise show
/// nothing; a repeated one, and a heal through which nothing was sent, do not.
#[tokio::test]
async fn a_peer_that_connects_or_heals_asks_its_display_for_a_key_frame() {
    let (engine, host) = engine_rig();
    start(&engine, "p", ClientType::Controller, "primary").await;
    engine.on_connection_state("p", PeerState::Connected).await;
    assert_eq!(std::mem::take(&mut *host.key_frames.lock()), ["primary"]);
    engine.on_connection_state("p", PeerState::Connected).await;
    engine
        .on_connection_state("p", PeerState::Disconnected)
        .await;
    engine.on_connection_state("p", PeerState::Connected).await;
    assert!(
        host.key_frames.lock().is_empty(),
        "{:?}",
        host.key_frames.lock()
    );
    engine
        .on_connection_state("p", PeerState::Disconnected)
        .await;
    engine.consume_still(
        "primary",
        &[pixelflux::sink::StillUpdate::Reset {
            stamp: 1,
            width: 64,
            height: 32,
        }],
    );
    engine
        .on_connection_state("p", PeerState::Disconnected)
        .await;
    engine.on_connection_state("p", PeerState::Connected).await;
    assert_eq!(*host.key_frames.lock(), ["primary"]);
    engine.stop_all_rtc_connections().await;
}

/// A peer whose path healed on the same connection is told its state again, which may have changed
/// while every message to it was skipped; a connection made or one that was never cut is not.
#[tokio::test]
async fn a_peer_whose_path_heals_is_told_its_state_again() {
    use crate::webrtc::peer::PeerState;
    let (engine, host) = engine_rig();
    start(&engine, "p", ClientType::Controller, "primary").await;
    let (channel, _rx) = ChannelTx::recording();
    engine.peers.lock().get_mut("p").unwrap().channel = Some(channel);
    engine.on_connection_state("p", PeerState::Connected).await;
    engine.on_connection_state("p", PeerState::Connected).await;
    assert!(host.healed.lock().is_empty());
    engine
        .on_connection_state("p", PeerState::Disconnected)
        .await;
    engine.on_connection_state("p", PeerState::Connected).await;
    assert_eq!(*host.healed.lock(), ["p"]);
    engine.stop_all_rtc_connections().await;
}

/// What answers one page reaches no other, also where that page is gone by the time.
#[tokio::test]
async fn an_answer_reaches_its_own_page_alone() {
    let (engine, _host) = engine_rig();
    let mut pages = Vec::new();
    for id in ["asked", "beside"] {
        start(&engine, id, ClientType::Controller, "primary").await;
        let (channel, rx) = ChannelTx::recording();
        let mut peers = engine.peers.lock();
        let entry = peers.get_mut(id).unwrap();
        entry.channel = Some(channel.clone());
        pages.push((entry.conn, channel, rx));
    }
    let (_, _, mut beside) = pages.pop().unwrap();
    let (conn, channel, mut asked) = pages.pop().unwrap();

    engine.answer(conn, "midi_unavailable");
    assert_eq!(
        typed(&mut asked),
        [json!({"type": "system", "data": {"action": "midi_unavailable"}})]
    );
    channel.mark_closed();
    engine.answer(conn, "midi_unavailable");
    engine.stop_rtc_connection("asked", "controller").await;
    engine.answer(conn, "midi_unavailable");
    let heard = typed(&mut beside);
    assert!(
        !heard
            .iter()
            .any(|m| m["data"]["action"] == "midi_unavailable"),
        "{heard:?}"
    );
    engine.stop_all_rtc_connections().await;
}

#[tokio::test]
async fn video_declined_is_said_once_the_channel_is_open() {
    let (engine, _host) = engine_rig();
    start(&engine, "declined", ClientType::Controller, "primary").await;
    start(&engine, "fine", ClientType::Controller, "primary").await;
    engine
        .peers
        .lock()
        .get_mut("declined")
        .unwrap()
        .video_declined = Some("video/H265".into());

    let (closed, mut closed_rx) = ChannelTx::recording();
    closed.mark_closed();
    engine.send_video_declined(&closed, "declined");
    assert!(
        closed_rx.try_recv().is_err(),
        "nothing before the channel opens"
    );

    let (open, mut open_rx) = ChannelTx::recording();
    engine.send_video_declined(&open, "declined");
    let ChannelOut::Text(text) = open_rx.try_recv().unwrap() else {
        panic!("text");
    };
    assert_eq!(
        serde_json::from_str::<Json>(&text).unwrap(),
        json!({"type": "system", "data": {"action": "video_declined,video/H265"}})
    );
    engine.send_video_declined(&open, "fine");
    engine.send_video_declined(&open, "unknown");
    assert!(
        open_rx.try_recv().is_err(),
        "a peer whose codec was taken hears nothing"
    );
    engine.stop_all_rtc_connections().await;
}

// The rate a stream starts at.

#[test]
fn start_rate_hold_and_remembered_rate() {
    let mut hold = RateHold::default();
    let told: Vec<Option<i64>> = [
        (0.0, 2000.0),
        (4.0, 2050.0),
        (9.9, 1960.0),
        (10.0, 2040.0),
        (15.0, 2000.0),
    ]
    .iter()
    .map(|(t, k)| hold.note(*k, *t))
    .collect();
    assert_eq!(told, [None, None, None, Some(2000), None]);
    let mut hold = RateHold::default();
    let told: Vec<Option<i64>> = [(0.0, 2000.0), (6.0, 2300.0), (12.0, 2300.0), (16.0, 2310.0)]
        .iter()
        .map(|(t, k)| hold.note(*k, *t))
        .collect();
    assert_eq!(told, [None, None, None, Some(2300)]);
    let (lo, hi) = (100.0, 100_000.0);
    assert_eq!(start_kbps(Some(&json!(2500)), lo, hi), 2500.0);
    assert_eq!(start_kbps(Some(&json!(40)), lo, hi), lo);
    assert_eq!(start_kbps(Some(&json!(5_000_000)), lo, hi), hi);
    for bad in [
        json!(null),
        json!("fast"),
        json!(-3),
        json!(0),
        json!([2000]),
    ] {
        assert_eq!(start_kbps(Some(&bad), lo, hi), START_KBPS, "{bad}");
    }
}

async fn seeded(remembered: Option<Json>, others: usize, ceiling: f64, cc: bool) -> Vec<String> {
    seeded_in("cbr", 8000.0, remembered, others, ceiling, cc).await
}

/// The bitrate steps seeding a display in `mode` asks of its pipeline, which holds `current`.
async fn seeded_in(
    mode: &str,
    current: f64,
    remembered: Option<Json>,
    others: usize,
    ceiling: f64,
    cc: bool,
) -> Vec<String> {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.service.policy.lock().congestion_control = cc;
    {
        let mut st = rig.service.st.lock();
        let d = st.displays.get_mut("primary").unwrap();
        d.video_bitrate = ceiling;
        d.rate_control_mode = mode.into();
    }
    {
        let made = rig.factory.made.lock();
        let pipeline = made.get("primary").unwrap();
        *pipeline.rc_mode.lock() = mode.into();
        *pipeline.bitrate.lock() = current;
    }
    rig.peer("me", ClientType::Controller, "primary").await;
    for i in 0..others {
        rig.peer(&format!("other{i}"), ClientType::Controller, "primary")
            .await;
    }
    rig.log.lock().clear();
    rig.service
        .seed_start_rate("me", "primary", remembered)
        .await;
    let steps: Vec<String> = rig
        .steps()
        .into_iter()
        .filter(|s| s.starts_with("bitrate"))
        .collect();
    rig.service.shutdown().await;
    steps
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_rate_seeds_the_only_controller() {
    assert_eq!(
        seeded(Some(json!(2000)), 0, 8000.0, true).await,
        ["bitrate 2000"]
    );
    assert!(
        seeded(Some(json!(2000)), 1, 8000.0, true).await.is_empty(),
        "not beside another"
    );
    assert!(
        seeded(Some(json!(12000)), 0, 8000.0, true).await.is_empty(),
        "nor above the ceiling"
    );
    assert_eq!(
        seeded(Some(json!(2000)), 0, 1500.0, true).await,
        ["bitrate 1500"]
    );
    assert!(
        seeded(Some(json!(2000)), 0, 8000.0, false).await.is_empty(),
        "nor without congestion control"
    );
    assert_eq!(
        seeded(None, 0, 8000.0, true).await,
        [format!("bitrate {START_KBPS:.0}")],
        "nothing remembered climbs from the start rate"
    );
}

/// A raised bitrate reaches a steered display's encoder as a start to climb from, where the path
/// has shown no room for it, and whole where nothing steers it or no page streams it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raised_bitrate_climbs_from_the_start_rate() {
    settings_installed();
    let raised = async |steered: bool, watched: bool, current: f64, to: i64| {
        let rig = Rig::new((1920, 1080), quick());
        rig.service.policy.lock().congestion_control = steered;
        rig.service.begin().await.unwrap();
        rig.service
            .st
            .lock()
            .displays
            .get_mut("primary")
            .unwrap()
            .video_bitrate = 1000.0;
        *rig.factory.made.lock()["primary"].bitrate.lock() = current;
        rig.service.st.lock().shed_fps.insert("primary".into(), 2.0);
        if watched {
            rig.peer("me", ClientType::Controller, "primary").await;
        }
        rig.log.lock().clear();
        rig.service.handle_video_bitrate_change(to, "primary").await;
        let steps: Vec<String> = rig
            .steps()
            .into_iter()
            .filter(|s| s.contains("bitrate") || s.starts_with("shed"))
            .collect();
        rig.service.shutdown().await;
        steps
    };
    assert_eq!(
        raised(true, true, 1000.0, 16000).await,
        ["shed None".to_string(), format!("bitrate {START_KBPS:.0}")],
        "at the configured frame rate again"
    );
    assert_eq!(
        raised(true, true, 1000.0, 2000).await,
        ["shed None", "bitrate 2000"]
    );
    assert!(raised(true, true, 600.0, 16000).await.is_empty());
    let whole = ["set video_bitrate 16000"];
    assert_eq!(raised(false, true, 1000.0, 16000).await, whole);
    assert_eq!(raised(true, false, 1000.0, 16000).await, whole);
}

/// A display's capture leaves the cursor to the page, which draws it from the cursor updates,
/// until a page asks for it composited; a display started while one does composites it as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_composites_the_cursor_only_while_a_page_asks_for_it() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let composited = |display: &str| {
        let st = rig.service.st.lock();
        WebRtcService::pipeline_config(&st, display, 1280, 720, None).capture_cursor
    };
    assert!(!composited("primary"), "the page draws the cursor");
    rig.service.handle_pointer_visible(true).await;
    assert!(
        composited("display2"),
        "a pointer lock covers a display started under it"
    );
    rig.service.handle_pointer_visible(false).await;
    assert!(!composited("display2"));
    rig.service.shutdown().await;
}

/// A run of the service, as a switch from WebSockets starts one, leaves the cursor to its pages
/// though a page of the run before held a pointer lock when it went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_starts_with_the_cursor_left_to_the_page() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.st.lock().pointer_visible = true;
    rig.service.begin().await.unwrap();
    let composited = {
        let st = rig.service.st.lock();
        WebRtcService::pipeline_config(&st, "primary", 1280, 720, None).capture_cursor
    };
    assert!(!composited, "the page draws the cursor");
    rig.service.shutdown().await;
}

/// A page that leaves under a pointer lock sends no `p,0`: the cursor stays in the video while
/// another page is left, which may hold the lock, and goes back to the pages once none is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_page_leaving_under_a_lock_leaves_the_cursor_to_the_next() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let composited = || {
        let st = rig.service.st.lock();
        WebRtcService::pipeline_config(&st, "primary", 1280, 720, None).capture_cursor
    };
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.peer("v1", ClientType::Viewer, "primary").await;
    rig.service.handle_pointer_visible(true).await;
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    assert!(composited(), "a page is left");
    rig.service.engine.stop_rtc_connection("v1", "viewer").await;
    assert!(!composited(), "no page is left");
    rig.peer("c2", ClientType::Controller, "primary").await;
    assert!(!composited(), "the next page draws its own");
    rig.service.shutdown().await;
}

/// A CRF pipeline under congestion control opens capped at the steer's start, never at the range's
/// high end; a CBR one at the bitrate its client chose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crf_pipeline_opens_at_the_steers_start() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let opened = |mode: &str| {
        let mut st = rig.service.st.lock();
        let d = st.displays.get_mut("primary").unwrap();
        d.rate_control_mode = mode.into();
        d.video_bitrate = 12000.0;
        WebRtcService::pipeline_config(&st, "primary", 1280, 720, None).video_bitrate
    };
    assert_eq!(opened("cbr"), 12000.0);
    if crate::settings::settings().congestion_control().on {
        assert_eq!(opened("crf"), START_KBPS);
    }
    rig.service.shutdown().await;
}

/// Congestion control steers a CBR display, and a CRF one unless its capture says its encoder
/// reads no peak; a capture not described yet is taken to take one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crf_display_is_steered_unless_its_encoder_reads_no_peak() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let pipeline = rig.factory.made.lock().get("primary").unwrap().clone();
    assert!(rig.service.steers("primary", true));
    assert!(!rig.service.steers("primary", false));
    *pipeline.rc_mode.lock() = "crf".into();
    assert!(rig.service.steers("primary", true));
    let described = |capped: bool| {
        let watch = StreamWatch::new(
            "primary",
            Arc::new(|_: String, _: Map<String, Json>| Box::pin(async {})),
        );
        let mut info = Map::new();
        info.insert("capped".into(), json!(capped));
        watch.describe(info);
        watch
    };
    *pipeline.watch.lock() = Some(described(false));
    assert!(!rig.service.steers("primary", true));
    *pipeline.watch.lock() = Some(described(true));
    assert!(rig.service.steers("primary", true));
    *pipeline.rc_mode.lock() = "cbr".into();
    *pipeline.watch.lock() = Some(described(false));
    assert!(
        rig.service.steers("primary", true),
        "a constant rate is steered whatever it says of a peak"
    );
    rig.service.shutdown().await;
}

/// A capped CRF display takes the rate its page remembered either way from the start it opened
/// at, under the range's high end rather than the CBR bitrate its dashboard hides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_rate_seeds_a_crf_peak_above_its_start() {
    settings_installed();
    let (_, hi) = crate::webrtc::service::bitrate_range();
    assert_eq!(
        seeded_in("crf", START_KBPS, Some(json!(20000)), 0, 8000.0, true).await,
        ["bitrate 20000"],
        "above the start, and above the CBR bitrate"
    );
    assert_eq!(
        seeded_in("crf", 30000.0, Some(json!(2000)), 0, 8000.0, true).await,
        ["bitrate 2000"]
    );
    assert!(
        seeded_in("crf", START_KBPS, None, 0, 8000.0, true)
            .await
            .is_empty(),
        "nothing remembered stays at the start"
    );
    assert_eq!(
        seeded_in("crf", START_KBPS, Some(json!(hi * 2.0)), 0, 8000.0, true).await,
        [format!("bitrate {hi:.0}")]
    );
}

// The port range setting.

#[test]
fn port_range_setting() {
    use selkies_rtc::ice::parse_port_range;
    assert_eq!(parse_port_range("").unwrap(), None);
    assert_eq!(parse_port_range("  ").unwrap(), None);
    assert_eq!(
        parse_port_range("50000-50100").unwrap(),
        Some((50000, 50100))
    );
    assert_eq!(parse_port_range("1024-1024").unwrap(), Some((1024, 1024)));
    for bad in [
        "50000",
        "a-b",
        "50000:50100",
        "50000-",
        "80-90",
        "50100-50000",
        "1024-70000",
    ] {
        assert!(parse_port_range(bad).is_err(), "{bad}");
    }
}

// The transport probe.

mod probe {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::ws::host::Supervisor;

    struct Mode(Mutex<Option<String>>);

    impl Supervisor for Mode {
        fn current_mode(&self) -> Option<String> {
            self.0.lock().clone()
        }
        fn set_clients_present(&self, _present: bool) {}
        fn pending_announcements(&self) -> Vec<(String, serde_json::Value)> {
            Vec::new()
        }
    }

    async fn status(router: axum::Router, path: &str) -> StatusCode {
        router
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_probe_of_each_state() {
        settings_installed();
        let log: Log = Log::default();
        let mode = Arc::new(Mode(Mutex::new(Some("webrtc".into()))));
        let service = WebRtcService::new(
            WebRtcDeps {
                places: Default::default(),
                tokens: Arc::new(FakeTokens::default()),
                clipboard: Arc::new(FakeClipboard),
                display: FakePlane::new(&log, (1920, 1080)),
                pipelines: Arc::new(FakeFactory {
                    log,
                    made: Mutex::new(HashMap::new()),
                }),
                audio: None,
                webcam: Arc::new(FakeWebcam),
                stats: Arc::new(FakeStats),
                supervisor: mode.clone(),
                metrics: None,
                rtc_metrics: None,
            },
            IceTopology::default(),
        )
        .unwrap();
        let router = || {
            crate::webrtc::routes()
                .with_state(service.clone())
                .into_router()
        };
        assert_eq!(
            status(router(), "/api/ws").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "503 while the service starts"
        );
        // A socket is held for the start instead. The request carries no connection to upgrade,
        // so a served one is refused as 426 here.
        let socket = tokio::spawn({
            let request = Request::get("/api/ws")
                .header("connection", "upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap();
            let router = router();
            async move { router.oneshot(request).await.unwrap().status() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!socket.is_finished(), "held while the service starts");
        service.set_rtc_config(Some("{}".into()), Vec::new());
        assert_eq!(socket.await.unwrap(), StatusCode::UPGRADE_REQUIRED);
        service.begin().await.unwrap();
        assert_eq!(status(router(), "/api/ws").await, StatusCode::NO_CONTENT);
        assert_eq!(
            status(router(), "/api/webrtc/signaling").await,
            StatusCode::NO_CONTENT
        );
        service.shutdown().await;
        assert_eq!(
            status(router(), "/api/ws").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        service.begin().await.unwrap();
        *mode.0.lock() = Some("websockets".into());
        assert_eq!(status(router(), "/api/ws").await, StatusCode::CONFLICT);
        service.shutdown().await;
    }
}

// What a session starts with.

#[derive(Default)]
struct FakeAudioEngine {
    capturing: AtomicBool,
    log: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl PipelineAudio for FakeAudioEngine {
    async fn start(&self) -> bool {
        self.log.lock().push("audio+");
        self.capturing.store(true, Ordering::Relaxed);
        true
    }
    async fn stop(&self) {
        self.log.lock().push("audio-");
        self.capturing.store(false, Ordering::Relaxed);
    }
    fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Relaxed)
    }
    fn set_bitrate(&self, _bps: i32) {}
    async fn set_stereo_companion(&self, _wanted: bool) {}
    fn subscribe(&self) -> broadcast::Receiver<AudioPacket> {
        broadcast::channel(1).1
    }
    fn device_name(&self) -> String {
        "output.monitor".into()
    }
}

#[tokio::test]
async fn media_pipeline_starts_only_what_was_asked() {
    settings_installed();
    let (_host, weak) = host_weak();
    let make = |audio: Option<Arc<FakeAudioEngine>>| {
        let capture = Arc::new(FakeCapture::default());
        let audio_dyn = audio.map(|a| a as Arc<dyn PipelineAudio>);
        let pipeline =
            PixelPipeline::new(config("primary"), capture.clone(), audio_dyn, weak.clone())
                .into_dyn();
        (pipeline, capture)
    };
    let audio = Arc::new(FakeAudioEngine::default());
    let (p, capture) = make(Some(audio.clone()));
    p.start(false, false).await.unwrap();
    assert!(p.is_running(), "running with both captures left off");
    assert!(!p.is_screen_capturing());
    assert!(audio.log.lock().is_empty());
    assert!(
        p.resume_audio().await,
        "a paused-at-start audio capture resumes on demand"
    );
    assert_eq!(*audio.log.lock(), ["audio+"]);
    assert!(
        p.resume_screen().await,
        "a paused-at-start screen capture resumes on demand"
    );
    assert!(capture.is_capturing_now());
    assert!(p.pause_audio().await, "audio pauses alone");
    assert!(p.is_screen_capturing());
    assert!(!p.pause_audio().await, "a second pause is a no-op");
    p.stop().await;
    assert!(!p.is_running());
    assert_eq!(
        *audio.log.lock(),
        ["audio+", "audio-"],
        "nothing stopped twice"
    );
    assert!(
        !p.resume_audio().await,
        "resume on a stopped pipeline is a no-op"
    );
    assert!(!p.resume_screen().await);

    let audio = Arc::new(FakeAudioEngine::default());
    let (p, capture) = make(Some(audio.clone()));
    p.start(true, false).await.unwrap();
    assert!(capture.is_capturing_now());
    assert!(audio.log.lock().is_empty(), "video wanted, audio not");
    p.stop().await;

    let (p, _) = make(None);
    p.start(false, true).await.unwrap();
    assert!(
        !p.resume_audio().await,
        "audio disabled never starts through a resume"
    );
    p.stop().await;

    let audio = Arc::new(FakeAudioEngine::default());
    let (p, capture) = make(Some(audio.clone()));
    p.start(true, true).await.unwrap();
    assert!(capture.is_capturing_now());
    assert_eq!(
        *audio.log.lock(),
        ["audio+"],
        "the default start opens both"
    );
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_box_whose_origin_is_no_number_is_ignored() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    rig.service
        .st
        .lock()
        .layouts
        .insert("primary".into(), Default::default());
    let kept = || {
        let st = rig.service.st.lock();
        st.displays["primary"].client_stream_box
    };
    for (x, y) in [(f64::NAN, 0.0), (0.0, f64::NAN), (f64::INFINITY, 0.0)] {
        rig.service.set_client_stream_box("primary", x, y, 1.0, 1.0);
        assert!(kept().is_none(), "{x} {y}");
    }
    rig.service
        .set_client_stream_box("primary", 10.0, 20.0, 1.0, 1.0);
    assert_eq!(kept(), Some((10.0, 20.0, 1.0, 1.0)));
}

/// A page beside the owner that pauses and resumes its video over and over has the display's
/// encoder make no more key frames than its other requests would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_video_asks_for_key_frames_at_the_peers_rate() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c", ClientType::Controller, "primary").await;
    rig.peer("v", ClientType::Viewer, "primary").await;
    {
        let mut st = rig.service.st.lock();
        st.peer_tabs.insert("c".into(), Some("tab".into()));
        st.owner_tabs.insert("primary".into(), "tab".into());
    }
    for (peer, most) in [("v", 1), ("c", 3)] {
        rig.log.lock().clear();
        for _ in 0..3 {
            rig.service.st.lock().last_idr.clear();
            rig.service
                .handle_video_consumer_active(peer, "primary", true)
                .await;
        }
        let asked = rig.steps().iter().filter(|s| *s == "idr").count();
        assert_eq!(asked, most, "{peer}");
    }
    rig.service.shutdown().await;
}

/// The mode a page asks for passes the operator's list, as its other settings do.
#[tokio::test]
async fn a_rate_control_mode_off_the_list_is_not_taken() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let mode = || {
        rig.service.st.lock().displays["primary"]
            .rate_control_mode
            .clone()
    };
    for (asked, taken) in [("crf", "crf"), ("vbr", "cbr")] {
        rig.service
            .handle_rate_control_change(asked, "primary")
            .await;
        assert_eq!(mode(), taken, "{asked}");
    }
    rig.service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_service_settles_captures_on_consumers() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let p = rig.primary();
    rig.service.primary_sized.send_replace(true);
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.set_flags("c1", true, true);
    rig.log.lock().clear();

    rig.service.start_primary_media().await;
    assert_eq!(
        rig.steps()[0],
        "start false false",
        "a paused peer starts both captures off"
    );
    assert!(!p.is_screen_capturing() && !p.audio.load(Ordering::Relaxed));

    rig.service.handle_audio_consumer_active("c1", true).await;
    assert!(
        p.audio.load(Ordering::Relaxed),
        "START_AUDIO restarts the audio capture"
    );
    assert!(
        !rig.service
            .engine
            .peers
            .lock()
            .get("c1")
            .unwrap()
            .audio_paused
    );
    assert!(!p.is_screen_capturing(), "video stays off");
    rig.service
        .handle_video_consumer_active("c1", "primary", true)
        .await;
    assert!(
        p.is_screen_capturing(),
        "START_VIDEO resumes the screen capture"
    );

    rig.peer("v1", ClientType::Viewer, "primary").await;
    rig.service.handle_audio_consumer_active("c1", false).await;
    assert!(
        p.audio.load(Ordering::Relaxed),
        "STOP_AUDIO pauses that peer's sender only"
    );
    assert!(
        rig.service
            .engine
            .peers
            .lock()
            .get("c1")
            .unwrap()
            .audio_paused
    );
    rig.service.handle_audio_consumer_active("v1", false).await;
    assert!(
        !p.audio.load(Ordering::Relaxed),
        "the last listener's stop stops it"
    );
    assert_eq!(rig.steps().last().unwrap(), "pause_audio");
    rig.service.handle_audio_consumer_active("v1", true).await;
    assert!(
        p.audio.load(Ordering::Relaxed),
        "any listener returning restarts it"
    );

    rig.service.engine.stop_rtc_connection("v1", "viewer").await;
    assert!(
        !p.audio.load(Ordering::Relaxed),
        "the listening viewer leaving pauses audio"
    );
    rig.peer("v2", ClientType::Viewer, "primary").await;
    EngineHost::consumers_changed(&*rig.service, "primary").await;
    assert!(
        p.audio.load(Ordering::Relaxed),
        "a joining unpaused viewer resumes audio"
    );
    rig.service.shutdown().await;

    // A paused reconnect onto a warm pipeline stops both captures.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let p = rig.primary();
    p.running.store(true, Ordering::Relaxed);
    p.video.store(true, Ordering::Relaxed);
    p.audio.store(true, Ordering::Relaxed);
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.set_flags("c1", true, true);
    rig.service.primary_sized.send_replace(true);
    rig.service.start_primary_media().await;
    assert!(!p.is_screen_capturing() && !p.audio.load(Ordering::Relaxed));
    rig.service.shutdown().await;

    // Each capture starts when any peer receives it.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.peer("v1", ClientType::Viewer, "primary").await;
    rig.set_flags("c1", true, false);
    rig.set_flags("v1", false, true);
    rig.log.lock().clear();
    rig.service.primary_sized.send_replace(true);
    rig.service.start_primary_media().await;
    assert_eq!(rig.steps()[0], "start true true");
    rig.service.shutdown().await;

    // No primary consumer registered yet starts everything.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.start_primary_media().await;
    assert_eq!(rig.steps()[0], "start true true");
}

#[tokio::test]
async fn media_rtc_reads_the_policy_per_page() {
    let (engine, host) = engine_rig();
    host.policy_off
        .lock()
        .extend(["video".to_string(), "audio".to_string()]);
    start(&engine, "c1", ClientType::Controller, "primary").await;
    start(&engine, "v1", ClientType::Viewer, "primary").await;
    {
        let peers = engine.peers.lock();
        let c1 = peers.get("c1").unwrap();
        assert!(
            c1.video_paused && c1.audio_paused,
            "the owner is registered paused"
        );
        let v1 = peers.get("v1").unwrap();
        assert!(
            !v1.video_paused && !v1.audio_paused,
            "a viewer whatever the policy"
        );
    }
    engine
        .on_input_channel_message(
            Message::Text("START_AUDIO".into()),
            ChannelKind::Input,
            "c1",
        )
        .await;
    engine
        .on_input_channel_message(Message::Text("STOP_AUDIO".into()), ChannelKind::Input, "v1")
        .await;
    assert_eq!(
        *host.audio.lock(),
        [("c1".to_string(), true), ("v1".to_string(), false)],
        "they reach the audio hook per peer, viewers included"
    );
    engine.stop_rtc_connection("c1", "controller").await;
    engine.stop_rtc_connection("v1", "viewer").await;

    host.policy_off.lock().remove("video");
    start(&engine, "c1", ClientType::Controller, "primary").await;
    {
        let peers = engine.peers.lock();
        let c1 = peers.get("c1").unwrap();
        assert!(!c1.video_paused && c1.audio_paused, "read per pipeline");
    }
    host.policy_off.lock().insert("video".to_string());
    start(&engine, "c2", ClientType::Controller, "display2").await;
    {
        let peers = engine.peers.lock();
        let c2 = peers.get("c2").unwrap();
        assert!(
            !c2.video_paused,
            "a second display page starts its video whatever the policy"
        );
        assert!(!c2.has_audio, "and carries no audio");
    }
    engine.stop_all_rtc_connections().await;
}

fn started(rig: &Rig) -> bool {
    rig.steps().iter().any(|s| s.starts_with("start"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_size_holds_a_first_capture_for_its_page() {
    // Its resize starts the capture.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.log.lock().clear();
    let starter = {
        let service = rig.service.clone();
        tokio::spawn(async move { service.start_primary_media().await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !started(&rig),
        "a controller's first capture waits for its page's size"
    );
    rig.service.on_resize_handler("1280x720", "primary").await;
    tokio::time::timeout(Duration::from_secs(1), starter)
        .await
        .unwrap()
        .unwrap();
    assert!(started(&rig), "its resize starts the capture");
    rig.service.shutdown().await;

    // So do the settings of a page that keeps the server's size.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.log.lock().clear();
    let starter = {
        let service = rig.service.clone();
        tokio::spawn(async move { service.start_primary_media().await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!started(&rig));
    rig.service
        .handle_update_settings(&json!({}), "primary")
        .await;
    tokio::time::timeout(Duration::from_secs(1), starter)
        .await
        .unwrap()
        .unwrap();
    assert!(started(&rig));
    rig.service.shutdown().await;

    // The size a page's hello names starts its capture at once, at that size.
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.log.lock().clear();
    rig.service.apply_hello_size(Some((1280, 720))).await;
    tokio::time::timeout(
        Duration::from_millis(200),
        rig.service.start_primary_media(),
    )
    .await
    .expect("at once");
    assert!(started(&rig));
    assert!(
        rig.steps().iter().any(|s| s == "root 1280 720"),
        "{:?}",
        rig.steps()
    );
    rig.service.shutdown().await;

    // A page that sends neither is started once the wait ends.
    let rig = Rig::new(
        (1920, 1080),
        Timings {
            primary_size_wait_s: 0.3,
            ..quick()
        },
    );
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    let began = std::time::Instant::now();
    rig.service.start_primary_media().await;
    let waited = began.elapsed().as_secs_f64();
    assert!(started(&rig));
    assert!((0.25..1.0).contains(&waited), "{waited}");
    rig.service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_waiting_for_a_size_does_not_start_once_the_service_ended() {
    let rig = Rig::new(
        (1920, 1080),
        Timings {
            primary_size_wait_s: 0.3,
            ..quick()
        },
    );
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    let service = rig.service.clone();
    let waiting = tokio::spawn(async move { service.start_primary_media().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.service.shutdown().await;
    waiting.await.unwrap();
    assert!(!started(&rig), "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_size_wayland_grows_the_screen_first_and_fits_it_after() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.policy.lock().wayland = true;
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    rig.log.lock().clear();
    rig.service.apply_hello_size(Some((1280, 720))).await;
    tokio::time::timeout(
        Duration::from_millis(500),
        rig.service.start_primary_media(),
    )
    .await
    .expect("at once");
    let steps: Vec<String> = rig
        .steps()
        .into_iter()
        .filter(|s| s.contains("-screen") || s.starts_with("start"))
        .collect();
    assert_eq!(steps[0], "grow-screen 1280 720", "{steps:?}");
    assert!(steps[1].starts_with("start"), "{steps:?}");
    assert_eq!(steps.last().unwrap(), "fit-screen 1280 720", "{steps:?}");
    rig.service.shutdown().await;
}

/// A Wayland primary that narrows or shortens where it stands takes its rectangle, and has its
/// screen fitted, before the secondary is placed in the room it frees: the compositor refuses an
/// output that overlaps the primary's screen, which gives the room up only once the capture
/// carries it. A screen the rectangle outgrows in the other dimension is grown first.
#[tokio::test]
async fn wayland_a_shrinking_primary_fits_its_screen_before_the_secondary_is_placed() {
    for (res, grown) in [
        ("1600x838", None),
        ("1600x1200", Some("grow-screen 1600 1200")),
    ] {
        let rig = Rig::new((1920, 1080), quick());
        rig.service.policy.lock().wayland = true;
        rig.set_primary(FakePipeline::new(&rig.log, "primary", 1920, 1080, None).capturing());
        rig.set_display(
            "display2",
            FakePipeline::new(&rig.log, "display2", 1280, 720, Some((1920, 0))).capturing(),
        );
        {
            let mut st = rig.service.st.lock();
            let seeds = st.seeds.clone();
            let mut entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
            entry.width = 1280;
            entry.height = 720;
            st.displays.insert("display2".into(), entry);
        }
        rig.service.on_resize_handler(res, "primary").await;
        let steps = rig.steps();
        let (w, h) = res.split_once('x').unwrap();
        let at = |step: &str| steps.iter().position(|s| s == step);
        let (Some(region), Some(fit), Some(placed)) = (
            at(&format!("region primary 0 0 {w} {h}")),
            at(&format!("fit-screen {w} {h}")),
            at("wayland-before"),
        ) else {
            panic!("{res}: {steps:?}");
        };
        assert!(region < fit && fit < placed, "{res}: {steps:?}");
        if let Some(grown) = grown {
            assert!(at(grown).is_some_and(|i| i < region), "{res}: {steps:?}");
        }
        assert!(
            steps[placed..]
                .iter()
                .all(|s| !s.starts_with("region primary")),
            "{res}: {steps:?}"
        );
    }
}

/// A Wayland primary fits its screen at the end of its start, after its sound: a second display
/// opened before then is placed beside a screen fitted to the picture that runs already, not
/// refused for overlapping the size the screen began at.
#[tokio::test]
async fn wayland_a_second_display_does_not_wait_out_the_first_ones_start() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.policy.lock().wayland = true;
    rig.set_primary(FakePipeline::new(&rig.log, "primary", 1280, 720, None).capturing());
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let mut entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        entry.width = 1280;
        entry.height = 720;
        st.displays.insert("display2".into(), entry);
    }
    rig.service.reconfigure_displays().await;
    let steps = rig.steps();
    let at = |step: &str| steps.iter().position(|s| s == step);
    let (fit, placed) = (at("fit-screen 1280 720"), at("wayland-before"));
    assert!(fit.is_some() && fit < placed, "{steps:?}");
}

/// A second display laid out before the first one's capture runs stands beside the screen as it
/// is, and moves up to the picture once that capture took its size.
#[tokio::test]
async fn wayland_a_second_display_opened_with_the_first_moves_up_once_it_runs() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.policy.lock().wayland = true;
    let primary = FakePipeline::new(&rig.log, "primary", 1920, 1080, None);
    *primary.standing.lock() = Some((1920, 1080));
    rig.set_primary(primary.clone());
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let mut entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        entry.width = 1280;
        entry.height = 720;
        st.displays.insert("display2".into(), entry);
    }
    let left = || rig.service.st.lock().layouts.get("display2").map(|l| l.x);
    rig.service.on_resize_handler("1280x720", "primary").await;
    assert_eq!(left(), Some(1920), "{:?}", rig.steps());
    assert_eq!(primary.geometry().0, 1280, "the capture starts at its size");
    // Its capture took the size.
    let primary = primary.capturing();
    *primary.standing.lock() = None;
    rig.service.reconfigure_displays().await;
    assert_eq!(left(), Some(1280), "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_size_starts_at_once_where_nothing_waits() {
    for case in ["viewers", "unresizable", "locked", "warm"] {
        let rig = Rig::new((1920, 1080), quick());
        rig.service.begin().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        match case {
            "viewers" => rig.peer("v1", ClientType::Viewer, "primary").await,
            _ => rig.peer("c1", ClientType::Controller, "primary").await,
        }
        match case {
            "unresizable" => rig.service.policy.lock().enable_resize = false,
            "locked" => {
                rig.service.policy.lock().manual_resolution = true;
                rig.service.st.lock().manual_dims = Some((1024, 768));
            }
            "warm" => {
                rig.primary().running.store(true, Ordering::Relaxed);
                rig.primary().video.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        rig.log.lock().clear();
        tokio::time::timeout(
            Duration::from_millis(200),
            rig.service.start_primary_media(),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: at once"));
        assert!(started(&rig), "{case}");
        rig.service.shutdown().await;
    }
}

// A mode switch's teardown: a stop leaves no capture running and no cursor sink behind.

#[tokio::test]
async fn teardown_stops_the_capture_and_withdraws_its_sink() {
    settings_installed();
    let (_host, weak) = host_weak();
    let capture = Arc::new(FakeCapture::default());
    let pipeline = PixelPipeline::new(config("primary"), capture.clone(), None, weak).into_dyn();
    pipeline.start(true, false).await.unwrap();
    assert!(capture.is_capturing_now());
    pipeline.stop().await;
    assert!(!capture.is_capturing_now(), "the capture is stopped");
    assert!(capture.has("stop"), "{:?}", capture.calls.lock());
    assert!(!pipeline.is_running());
    capture.set_cursor_sink(None);
}

// The clipboard: a newer copy supersedes an older one, and a secret carries its mark.

struct NoSession;

impl Session for NoSession {
    fn is_wayland(&self) -> bool {
        false
    }
    fn app_display(&self) -> String {
        String::new()
    }
    fn has_separate_app_compositor(&self) -> bool {
        false
    }
    fn invalidate_app_display_if_dead(&self, _display: &str) -> bool {
        false
    }
}

/// An engine with channels recording what the clipboard's frames become.
struct ClipRig {
    clipboard: Arc<Clipboard>,
    engine: Arc<RtcEngine>,
}

fn clip_rig() -> ClipRig {
    let (engine, _host) = engine_rig();
    let host: Arc<dyn ClipboardHost> = RtcClipboardHost::new(engine.clone());
    let clipboard = Clipboard::new(
        host,
        Arc::new(NoSession),
        None,
        ClipboardPolicy {
            clipboard: "true".into(),
            binary: true,
        },
    );
    ClipRig { clipboard, engine }
}

async fn clip_peer(
    rig: &ClipRig,
    id: &str,
    client_type: ClientType,
) -> (u64, tokio::sync::mpsc::UnboundedReceiver<ChannelOut>) {
    start(&rig.engine, id, client_type, "primary").await;
    let (channel, rx) = ChannelTx::recording();
    let mut peers = rig.engine.peers.lock();
    let entry = peers.get_mut(id).unwrap();
    entry.channel = Some(channel);
    (entry.conn, rx)
}

fn typed(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ChannelOut>) -> Vec<Json> {
    let mut out = Vec::new();
    while let Ok(ChannelOut::Text(text)) = rx.try_recv() {
        out.push(serde_json::from_str(&text).unwrap());
    }
    out
}

/// A chunk its channel did not take ends that payload for the client, not the ones after it.
#[tokio::test]
async fn clip_a_payload_after_a_stalled_one_is_sent() {
    let rig = clip_rig();
    let host = RtcClipboardHost::new(rig.engine.clone());
    let (conn, _stalled) = clip_peer(&rig, "p", ClientType::Controller).await;
    let channel = |open: bool| {
        let (channel, rx) = ChannelTx::recording();
        if !open {
            channel.mark_closed();
        }
        rig.engine.peers.lock().get_mut("p").unwrap().channel = Some(channel);
        rx
    };
    let _closed = channel(false);
    host.bulk_window(conn, 1).await;
    let mut rx = channel(true);
    for rest in ["clipboard_data,AAAA", "clipboard_finish"] {
        assert!(!host.send_text(conn, rest.into()).await, "{rest}");
    }
    assert!(host.send_text(conn, "clipboard,aGk=".into()).await);
    assert_eq!(typed(&mut rx).len(), 1);
}

fn types(messages: &[Json]) -> Vec<String> {
    messages
        .iter()
        .map(|m| m["type"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_a_newer_copy_is_the_last_thing_sent() {
    let rig = clip_rig();
    let (conn, mut rx) = clip_peer(&rig, "peer", ClientType::Controller).await;
    let big: Vec<u8> = (0..=255u8).cycle().take(256 * 800).collect();
    let older = {
        let (clipboard, big) = (rig.clipboard.clone(), big.clone());
        tokio::spawn(async move {
            clipboard
                .send(Payload::binary("image/png", big), None, None)
                .await
        })
    };
    // Once the older transfer has started.
    let mut got: Vec<Json> = Vec::new();
    while !got.iter().any(|m| m["type"] == "clipboard-msg-data") {
        tokio::time::sleep(Duration::from_millis(1)).await;
        got.extend(typed(&mut rx));
    }
    rig.clipboard
        .send(Payload::binary("image/png", &b"newer"[..]), None, None)
        .await;
    older.await.unwrap();
    got.extend(typed(&mut rx));
    let got = types(&got);
    let chunks = big.len().div_ceil(crate::clipboard::outbound::CHUNK_SIZE);
    assert_eq!(got[0], "clipboard-msg-start");
    assert_eq!(got.last().unwrap(), "clipboard-msg", "{got:?}");
    assert!(!got.iter().any(|t| t == "clipboard-msg-end"), "{got:?}");
    assert!(
        got.iter().filter(|t| *t == "clipboard-msg-data").count() < chunks,
        "no further chunks"
    );
    let _ = conn;
    rig.engine.stop_all_rtc_connections().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_a_tagged_reply_completes_before_the_copy_that_followed() {
    let rig = clip_rig();
    let (conn, mut rx) = clip_peer(&rig, "peer", ClientType::Controller).await;
    let big: Vec<u8> = (0..=255u8).cycle().take(256 * 800).collect();
    let chunks = big.len().div_ceil(crate::clipboard::outbound::CHUNK_SIZE);
    let reply = {
        let (clipboard, big) = (rig.clipboard.clone(), big.clone());
        tokio::spawn(async move {
            clipboard
                .send(Payload::binary("image/png", big), Some("cr"), Some(conn))
                .await
        })
    };
    tokio::task::yield_now().await;
    reply.await.unwrap();
    rig.clipboard
        .send(Payload::binary("image/png", &b"newer"[..]), None, None)
        .await;
    let got = types(&typed(&mut rx));
    assert_eq!(
        got.iter().filter(|t| *t == "clipboard-msg-data").count(),
        chunks
    );
    assert_eq!(got[got.len() - 2..], ["clipboard-msg-end", "clipboard-msg"]);
    rig.engine.stop_all_rtc_connections().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_a_viewer_is_announced_nothing_and_answered_what_it_asked() {
    let rig = clip_rig();
    let (_conn, mut controller) = clip_peer(&rig, "peer", ClientType::Controller).await;
    let (viewer_conn, mut viewer) = clip_peer(&rig, "viewer", ClientType::Viewer).await;
    rig.clipboard
        .send(Payload::concealed("hunter2"), None, None)
        .await;
    rig.clipboard
        .send(Payload::text("ordinary"), None, None)
        .await;
    rig.clipboard
        .send(Payload::text("asked for"), Some("cr"), Some(viewer_conn))
        .await;
    assert_eq!(types(&typed(&mut controller)).len(), 2);
    let got = typed(&mut viewer);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["data"]["reply_to"], "cr");
    rig.engine.stop_all_rtc_connections().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_a_secret_carries_its_mark() {
    let rig = clip_rig();
    let (_conn, mut rx) = clip_peer(&rig, "peer", ClientType::Controller).await;
    rig.clipboard
        .send(Payload::concealed("hunter2"), None, None)
        .await;
    let got = typed(&mut rx);
    assert_eq!(got[0]["type"], "clipboard-msg");
    assert_eq!(got[0]["data"]["secret"], true);

    rig.clipboard.send(Payload::concealed(""), None, None).await;
    let got = typed(&mut rx);
    assert_eq!(
        got[0]["data"]["secret"], true,
        "an empty secret goes out, marked"
    );
    assert_eq!(got[0]["data"]["content"], "");

    rig.clipboard
        .send(Payload::concealed("x".repeat(70_000)), None, None)
        .await;
    let got = typed(&mut rx);
    let start = got
        .iter()
        .find(|m| m["type"] == "clipboard-msg-start")
        .unwrap();
    assert_eq!(
        start["data"]["secret"], true,
        "a secret too large for one message is marked on its start"
    );

    rig.clipboard
        .send(Payload::text("ordinary"), None, None)
        .await;
    rig.clipboard.send(Payload::text(""), None, None).await;
    let got = typed(&mut rx);
    assert_eq!(got.len(), 1, "an empty ordinary text is not sent: {got:?}");
    assert!(got[0]["data"].get("secret").is_none());
    rig.engine.stop_all_rtc_connections().await;
}

// The channel gates, as `Dispatcher` and the WebSockets plane read the same lists.

#[tokio::test]
async fn gates_hold_a_viewer_to_its_list() {
    let (engine, host) = engine_rig();
    start(&engine, "v1", ClientType::Viewer, "primary").await;
    start(&engine, "c1", ClientType::Controller, "primary").await;
    let send = |id: &'static str, msg: &'static str| {
        let engine = engine.clone();
        async move {
            engine
                .on_input_channel_message(Message::Text(msg.into()), ChannelKind::Input, id)
                .await;
        }
    };
    send("v1", "kd,65").await;
    send("v1", "SETTINGS,{}").await;
    send("c1", "kd,65").await;
    assert_eq!(
        *host.messages.lock(),
        [("c1".to_string(), "kd,65".to_string())]
    );
    send("v1", "STOP_VIDEO").await;
    assert_eq!(
        *host.video.lock(),
        [("v1".to_string(), false)],
        "a viewer pauses its own feed"
    );

    engine
        .on_input_channel_message(
            Message::Binary(Bytes::from_static(b"\x01\x02")),
            ChannelKind::Input,
            "c1",
        )
        .await;
    assert!(
        engine.peers.lock().get("c1").unwrap().binary_dropped,
        "every verb is text"
    );

    let (channel, mut rx) = ChannelTx::recording();
    engine.peers.lock().get_mut("c1").unwrap().channel = Some(channel.clone());
    send("c1", "_gz,1").await;
    assert!(channel.gz(), "the handshake marks the channel");
    assert_eq!(rx.try_recv().unwrap(), ChannelOut::Text("_gz,1".into()));
    channel.send_typed("server_settings", &json!({"blob": "x".repeat(600)}));
    assert!(
        matches!(rx.try_recv().unwrap(), ChannelOut::Binary(_)),
        "gzip past 512 bytes"
    );

    assert!(!engine.peers.lock().get("c1").unwrap().stats);
    send("c1", "_stats,1").await;
    assert!(engine.peers.lock().get("c1").unwrap().stats);
    send("v1", "_stats,1").await;
    assert!(
        !engine.peers.lock().get("v1").unwrap().stats,
        "a viewer's is dropped"
    );
    engine.stop_all_rtc_connections().await;
}

#[tokio::test]
async fn a_sent_probe_is_echoed_on_its_channel_to_any_role() {
    let (engine, host) = engine_rig();
    for (id, role) in [("v1", ClientType::Viewer), ("c1", ClientType::Controller)] {
        start(&engine, id, role, "primary").await;
        let (channel, mut rx) = ChannelTx::recording();
        engine.peers.lock().get_mut(id).unwrap().channel = Some(channel);
        for msg in ["_sent,x", "_sent,-1", "_sent,7"] {
            engine
                .on_input_channel_message(Message::Text(msg.into()), ChannelKind::Input, id)
                .await;
        }
        assert_eq!(rx.try_recv().ok(), Some(ChannelOut::Text("_sent,7".into())));
        assert!(rx.try_recv().is_err(), "only a counter is echoed");
    }
    assert!(
        host.messages.lock().is_empty(),
        "nothing reaches the input stack"
    );
    engine.stop_all_rtc_connections().await;
}

#[tokio::test]
async fn gates_secure_mode_reads_the_live_table() {
    settings_installed();
    let host = Arc::new(RecordingHost::default());
    let tokens = Arc::new(FakeTokens::default());
    *tokens.table.lock() = Some(vec![(
        "tok".to_string(),
        crate::ws::host::TokenEntry {
            role: "controller".into(),
            slot: Json::Null,
        },
    )]);
    let engine = RtcEngine::new(
        tokens.clone(),
        Default::default(),
        host.clone(),
        IceTopology::default(),
    )
    .unwrap();
    engine
        .start_rtc_connection(PeerRequest::new("c1", ClientType::Controller, "primary"))
        .await;
    engine
        .start_rtc_connection(PeerRequest {
            client_token: Some("tok".into()),
            ..PeerRequest::new("c2", ClientType::Controller, "primary")
        })
        .await;
    for peer in ["c1", "c2"] {
        engine
            .on_input_channel_message(Message::Text("kd,65".into()), ChannelKind::Input, peer)
            .await;
    }
    assert_eq!(
        *host.messages.lock(),
        [("c2".to_string(), "kd,65".to_string())],
        "a peer that merely claims controller is held to the token"
    );
    *tokens.mk.lock() = Some("other".to_string());
    engine
        .on_input_channel_message(Message::Text("kd,66".into()), ChannelKind::Input, "c2")
        .await;
    assert_eq!(
        host.messages.lock().len(),
        1,
        "an mk handoff strips it at the next message"
    );
    *tokens.mk.lock() = None;
    *tokens.table.lock() = Some(vec![(
        "tok".to_string(),
        crate::ws::host::TokenEntry {
            role: "viewer".into(),
            slot: Json::Null,
        },
    )]);
    engine
        .on_input_channel_message(Message::Text("vb,1".into()), ChannelKind::Input, "c2")
        .await;
    *tokens.table.lock() = Some(Vec::new());
    engine
        .on_input_channel_message(Message::Text("vb,1".into()), ChannelKind::Input, "c2")
        .await;
    assert_eq!(
        host.messages.lock().len(),
        1,
        "a token made a viewer's or revoked carries no controller verb before reconciling"
    );
    *tokens.table.lock() = Some(vec![(
        "tok".to_string(),
        crate::ws::host::TokenEntry {
            role: "controller".into(),
            slot: Json::Null,
        },
    )]);
    engine
        .on_input_channel_message(Message::Text("vb,1".into()), ChannelKind::Input, "c2")
        .await;
    assert_eq!(
        host.messages.lock().len(),
        2,
        "the token restored, it passes again"
    );
    engine.stop_all_rtc_connections().await;
}

// The owner model, over real peers.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_only_a_page_streaming_beside_the_owner_is_beside_it() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    rig.peer("b", ClientType::Controller, "primary").await;
    rig.peer("v", ClientType::Viewer, "primary").await;
    {
        let mut st = rig.service.st.lock();
        for (peer, tab) in [("a", "tab-a"), ("b", "tab-b"), ("v", "tab-v")] {
            st.peer_tabs.insert(peer.into(), Some(tab.into()));
        }
    }
    let beside = |peer: &str| EngineHost::peer_beside_owner(rig.service.as_ref(), peer);
    assert!(
        !beside("a") && !beside("b") && !beside("v"),
        "with no owner known, every page owns the display"
    );
    rig.service
        .st
        .lock()
        .owner_tabs
        .insert("primary".into(), "tab-a".into());
    assert!(!beside("a"), "the owner");
    assert!(
        beside("b") && beside("v"),
        "a controller and a viewer beside it"
    );
    rig.service
        .engine
        .stop_rtc_connection("a", "controller")
        .await;
    rig.service.engine.stop_rtc_connection("v", "viewer").await;
    assert!(
        !beside("b"),
        "a page left alone, the owner's tab still known, is the one its stream is for"
    );
    rig.service.shutdown().await;
}

/// A page names its tab as it likes: a name that is not ASCII takes and gives a display too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_tabs_of_any_name_take_the_display() {
    // The names are logged, so the log has to take them; lowered, it would drop what the tests
    // beside this one read from it.
    log::set_max_level(log::max_level().max(log::LevelFilter::Info));
    let (first, second) = ("\u{30bf}\u{30d6}\u{4e00}", "\u{30bf}\u{30d6}\u{4e8c}");
    let rig = Rig::new(
        (1920, 1080),
        Timings {
            hidden_owner_handoff_s: 0.0,
            ..quick()
        },
    );
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    rig.peer("b", ClientType::Controller, "primary").await;
    {
        let mut st = rig.service.st.lock();
        st.peer_tabs.insert("a".into(), Some(first.into()));
        st.peer_tabs.insert("b".into(), Some(second.into()));
        st.owner_tabs.insert("primary".into(), first.into());
    }
    rig.service
        .on_peer_data_message("PAGE_SHOWN".into(), "primary", "b")
        .await;
    rig.service
        .on_peer_data_message("PAGE_HIDDEN".into(), "primary", "a")
        .await;
    let owner = rig.service.st.lock().owner_tabs.get("primary").cloned();
    assert_eq!(owner.as_deref(), Some(second));
    rig.service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_a_page_beside_it_is_held_back_until_it_owns_the_display() {
    let rig = Rig::new(
        (1920, 1080),
        Timings {
            hidden_owner_handoff_s: 0.05,
            ..quick()
        },
    );
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    rig.peer("b", ClientType::Controller, "primary").await;
    {
        let mut st = rig.service.st.lock();
        st.peer_tabs.insert("a".into(), Some("tab-a".into()));
        st.peer_tabs.insert("b".into(), Some("tab-b".into()));
        st.owner_tabs.insert("primary".into(), "tab-a".into());
    }
    let conn_a = rig.service.engine.peers.lock().get("a").unwrap().conn;
    let conn_b = rig.service.engine.peers.lock().get("b").unwrap().conn;

    rig.service
        .on_peer_data_message("r,1280x720".into(), "primary", "b")
        .await;
    rig.service
        .on_peer_data_message("vb,1000".into(), "primary", "b")
        .await;
    assert!(
        rig.input.messages.lock().is_empty(),
        "held and dropped, beside the owner"
    );
    rig.service
        .on_peer_data_message("r,800x600".into(), "primary", "a")
        .await;
    assert_eq!(
        rig.input.messages.lock().last().unwrap().2,
        conn_a,
        "the owner's apply"
    );

    // The owner hides; the page beside it, shown, takes the display and what it held applies.
    rig.service
        .on_peer_data_message("PAGE_SHOWN".into(), "primary", "b")
        .await;
    rig.service
        .on_peer_data_message("PAGE_HIDDEN".into(), "primary", "a")
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        rig.service.st.lock().owner_tabs.get("primary").unwrap(),
        "tab-b"
    );
    let replayed = rig
        .input
        .messages
        .lock()
        .iter()
        .any(|(m, _, c)| m == "r,1280x720" && *c == conn_b);
    assert!(replayed, "{:?}", rig.input.messages.lock());
    rig.service.shutdown().await;
}

/// A page that takes the display with no size held is told it owns it, so its page sends one;
/// one whose size was held and replayed is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_an_heir_that_held_no_size_is_told_it_owns_the_display() {
    for held_size in [false, true] {
        let rig = Rig::new(
            (1920, 1080),
            Timings {
                hidden_owner_handoff_s: 0.05,
                ..quick()
            },
        );
        rig.service.begin().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        rig.peer("a", ClientType::Controller, "primary").await;
        rig.peer("b", ClientType::Controller, "primary").await;
        {
            let mut st = rig.service.st.lock();
            st.peer_tabs.insert("a".into(), Some("tab-a".into()));
            st.peer_tabs.insert("b".into(), Some("tab-b".into()));
            st.owner_tabs.insert("primary".into(), "tab-a".into());
        }
        let (channel, mut rx) = ChannelTx::recording();
        rig.service
            .engine
            .peers
            .lock()
            .get_mut("b")
            .unwrap()
            .channel = Some(channel);
        if held_size {
            rig.service
                .on_peer_data_message("r,1280x720".into(), "primary", "b")
                .await;
        }
        rig.service
            .on_peer_data_message("PAGE_SHOWN".into(), "primary", "b")
            .await;
        rig.service
            .on_peer_data_message("PAGE_HIDDEN".into(), "primary", "a")
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            rig.service.st.lock().owner_tabs.get("primary").unwrap(),
            "tab-b"
        );
        let told = types(&typed(&mut rx)).iter().any(|t| t == "display_owner");
        assert_eq!(told, !held_size, "held a size: {held_size}");
        rig.service.shutdown().await;
    }
}

/// A STUN server that never answers, for the peers the engine starts from here on: their start
/// waits the 300 ms an offer waits for one. It answers nothing once dropped either.
fn silent_stun(rig: &Rig) -> std::net::UdpSocket {
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    rig.service
        .engine
        .update_ice_servers(vec![selkies_rtc::ice::IceServer::new(&format!(
            "stun:{addr}"
        ))]);
    silent
}

/// A page that starts as the display's last peer leaves gets the display's media: the graph its
/// sender subscribed to stays while it gathers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_still_gathering_keeps_its_display_consumed() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    let graph = rig.service.engine.displays.lock().get("primary").cloned();
    let _silent = silent_stun(&rig);
    let engine = rig.service.engine.clone();
    tokio::spawn(async move {
        engine
            .start_rtc_connection(PeerRequest::new("b", ClientType::Controller, "primary"))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        rig.service.engine.peers.lock().get("b").is_none(),
        "b is still gathering"
    );
    rig.service
        .engine
        .stop_rtc_connection("a", "controller")
        .await;
    let kept = rig.service.engine.displays.lock().get("primary").cloned();
    assert!(
        matches!((kept, graph), (Some(kept), Some(graph)) if Arc::ptr_eq(&kept, &graph)),
        "the graph b's sender rides stays"
    );
}

/// A start aborted mid-gather, as a service stop aborts it, leaves its display to be released
/// with the last peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_start_leaves_its_display_releasable() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    let _silent = silent_stun(&rig);
    let engine = rig.service.engine.clone();
    let start = tokio::spawn(async move {
        engine
            .start_rtc_connection(PeerRequest::new("b", ClientType::Controller, "primary"))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    start.abort();
    assert!(start.await.is_err_and(|e| e.is_cancelled()));
    rig.service
        .engine
        .stop_rtc_connection("a", "controller")
        .await;
    assert!(
        !rig.service.engine.displays.lock().contains_key("primary"),
        "the display is released with its last peer"
    );
}

/// The owner's reload keeps the display while its new connection gathers against a STUN server
/// that never answers, which outlasts a reconnect grace of 50 ms: its session has started, its
/// peer connection is not in the engine yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_a_reload_still_gathering_keeps_the_display() {
    let timings = Timings {
        reconnect_grace_s: 0.05,
        ..Timings::default()
    };
    let rig = Rig::new((1920, 1080), timings);
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("a", ClientType::Controller, "primary").await;
    rig.peer("b", ClientType::Controller, "primary").await;
    {
        let mut st = rig.service.st.lock();
        st.peer_tabs.insert("a".into(), Some("tab-a".into()));
        st.peer_tabs.insert("b".into(), Some("tab-b".into()));
        st.owner_tabs.insert("primary".into(), "tab-a".into());
    }
    let _silent = silent_stun(&rig);
    rig.service
        .engine
        .stop_rtc_connection("a", "controller")
        .await;
    let registry = rig.service.peer_registry().expect("running");
    let (peer_socket, _outbox) = socket();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move { registry.serve(peer_socket, rx, "test", None, None).await });
    let hello = json!({"client_type": "controller", "client_slot": 1, "display_id": "primary",
                       "client_tab_id": "tab-a"});
    tx.send(Inbound::Text(format!("HELLO client {hello}")))
        .await
        .unwrap();
    tx.send(Inbound::Text("SESSION server".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let reloaded = rig
        .service
        .st
        .lock()
        .peer_tabs
        .iter()
        .any(|(pid, tab)| pid != "a" && tab.as_deref() == Some("tab-a"));
    assert!(reloaded, "the reloaded page's session started");
    assert_eq!(
        rig.service.engine.peers.lock().len(),
        1,
        "and it is still gathering"
    );
    assert_eq!(
        rig.service.st.lock().owner_tabs.get("primary").unwrap(),
        "tab-a",
        "past the grace, the reloading tab still owns the display"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_reconciliation_closes_a_revoked_peer_and_keeps_the_rest() {
    let rig = Rig::new((1920, 1080), quick());
    *rig.tokens.table.lock() = Some(vec![(
        "tok".to_string(),
        crate::ws::host::TokenEntry {
            role: "controller".into(),
            slot: json!(1),
        },
    )]);
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.service
        .engine
        .start_rtc_connection(PeerRequest {
            client_token: Some("tok".into()),
            ..PeerRequest::new("kept", ClientType::Controller, "primary")
        })
        .await;
    rig.service
        .engine
        .start_rtc_connection(PeerRequest {
            client_token: Some("old".into()),
            ..PeerRequest::new("gone", ClientType::Controller, "primary")
        })
        .await;
    let (channel, mut rx) = ChannelTx::recording();
    rig.service
        .engine
        .peers
        .lock()
        .get_mut("kept")
        .unwrap()
        .channel = Some(channel);
    *rig.tokens.table.lock() = Some(vec![(
        "tok".to_string(),
        crate::ws::host::TokenEntry {
            role: "controller".into(),
            slot: json!(2),
        },
    )]);
    rig.service.reconcile_webrtc_peers().await;
    assert!(
        rig.service.engine.peers.lock().get("gone").is_none(),
        "a revoked token closes its peer"
    );
    assert!(rig.service.engine.peers.lock().get("kept").is_some());
    let sent = typed(&mut rx);
    let actions: Vec<&str> = sent
        .iter()
        .filter_map(|m| m["data"]["action"].as_str())
        .collect();
    assert!(
        actions.iter().any(|a| a.starts_with("mk_access,")),
        "{actions:?}"
    );
    assert!(
        actions.iter().any(|a| a.starts_with("role_update,")),
        "a slot change is pushed: {actions:?}"
    );
    assert_eq!(
        rig.input.lost_slots.lock().len(),
        1,
        "the slot it lost is released"
    );
    assert!(rig.input.lost_midi.lock().is_empty(), "it has the input");
    *rig.tokens.mk.lock() = Some("other".into());
    rig.service.reconcile_webrtc_peers().await;
    assert_eq!(
        rig.input.lost_midi.lock().len(),
        1,
        "the input went to another token, which leaves its keys down"
    );
    rig.service.shutdown().await;
}

/// A page that watches for want of a place keeps its session through a change of the table, which
/// still gives its token the role it came with, and its messages are a viewer's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_over_the_limit_is_a_viewer_to_every_gate() {
    let places = Places::new(crate::places::Limits {
        controllers: 1,
        viewers: 0,
        may_watch: true,
    });
    let held = places.clone();
    let rig = Rig::with((1920, 1080), quick(), move |deps| deps.places = held);
    let entry = || crate::ws::host::TokenEntry {
        role: "controller".into(),
        slot: Json::Null,
    };
    *rig.tokens.table.lock() = Some(vec![("one".into(), entry()), ("two".into(), entry())]);
    rig.service.begin().await.unwrap();
    for (id, token) in [("a", "one"), ("b", "two"), ("c", "two")] {
        let page = Page {
            tab: Some(id.into()),
            token: Some(token.into()),
            display: "primary".into(),
            ..Page::default()
        };
        let seat = places.take(id, page, Role::Controller, Role::Controller);
        let limited = seat.unwrap().limited;
        assert_eq!(limited, id != "a");
        let client_type = match limited {
            true => ClientType::Viewer,
            false => ClientType::Controller,
        };
        rig.signaling_up(id).await;
        let request = PeerRequest {
            granted: ClientType::Controller,
            limited,
            client_token: Some(token.into()),
            ..PeerRequest::new(id, client_type, "primary")
        };
        rig.service.engine.start_rtc_connection(request).await;
    }
    let says = async |id: &str, msg: &str| {
        rig.service
            .engine
            .on_input_channel_message(Message::Text(msg.into()), ChannelKind::Input, id)
            .await;
    };
    let heard = || rig.input.messages.lock().len();
    says("b", "kd,97").await;
    says("b", "cmd,xterm").await;
    assert_eq!(heard(), 0);
    says("b", "STOP_VIDEO").await;
    let paused = |id: &str| {
        rig.service
            .engine
            .peers
            .lock()
            .get(id)
            .unwrap()
            .video_paused
    };
    assert!(paused("b"), "what a viewer may say is heard");
    says("a", "kd,97").await;
    assert_eq!(heard(), 1);

    *rig.tokens.mk.lock() = Some("two".into());
    rig.service.reconcile_webrtc_peers().await;
    assert_eq!(
        rig.service.engine.peers.lock().iter().count(),
        3,
        "all stay"
    );
    says("a", "kd,97").await;
    says("c", "kd,97").await;
    assert_eq!(heard(), 1, "the token's other page watches");
    says("b", "kd,97").await;
    assert_eq!(heard(), 2, "the table hands the keyboard over");

    let (channel, mut sent) = ChannelTx::recording();
    let engine = &rig.service.engine;
    engine.send_auth_success(&channel, ClientType::Viewer, true, Some("two"));
    engine.send_collab_state("c", &channel, ClientType::Viewer, Some("two"));
    let told: Vec<_> = typed(&mut sent)
        .iter()
        .map(|m| m["data"]["action"].as_str().unwrap_or("").to_string())
        .collect();
    let verdict = r#"auth_success,{"limited":true,"role":"viewer","slot":null}"#;
    assert_eq!(told, [verdict, "mk_access,0"]);
    rig.service.shutdown().await;
}

// Startup: a manual resolution sizes the pipeline to what the X server realized.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_a_manual_resolution_takes_what_the_x_server_realized() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.st.lock().manual_dims = Some((1366, 768));
    rig.service.begin().await.unwrap();
    assert!(
        rig.steps().iter().any(|s| s == "root 1368 768"),
        "{:?}",
        rig.steps()
    );
    assert_eq!(rig.primary().geometry(), (1368, 768, None));
    assert_eq!(rig.service.st.lock().manual_dims, Some((1368, 768)));
    rig.service.shutdown().await;
}

// `uplink_sessions`: the signaling sockets of browser peers, the server peer left out.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upload_gauge_reads_each_browsers_signaling_socket() {
    use crate::files::SessionDirectory;

    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let registry = rig.service.peer_registry().expect("running");
    let sessions = crate::webrtc::wiring::RtcSessions::default();
    sessions.bind(rig.service.clone());
    assert!(
        sessions.uplink_sessions().is_empty(),
        "the server peer is no session"
    );
    let (_tx, _outbox) = signaling_client(&registry, "primary").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listed = sessions.uplink_sessions();
    assert_eq!(listed.len(), 1);
    let again = sessions.uplink_sessions();
    assert!(
        Arc::ptr_eq(&listed[0].clock, &again[0].clock),
        "one clock per socket"
    );
    rig.service.shutdown().await;
}

// `keep_floors`: a signaling socket is pinged with no transfer on it, and its pong is the floor
// a transfer is then read against.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signaling_sockets_clock_keeps_its_floor_with_no_transfer() {
    use crate::files::SessionDirectory;

    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let registry = rig.service.peer_registry().expect("running");
    let sessions = Arc::new(crate::webrtc::wiring::RtcSessions::default());
    sessions.bind(rig.service.clone());
    sessions.keep_floors();
    let (tx, mut outbox) = signaling_client(&registry, "primary").await;
    let ping = next_ping(&mut outbox).await;
    let clock = sessions.uplink_sessions().remove(0).clock;
    assert_eq!(clock.floor_s(), None, "no floor before a pong");
    tx.send(Inbound::Pong(ping)).await.unwrap();
    for _ in 0..100 {
        if clock.floor_s().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(clock.floor_s().is_some(), "the pong is the socket's floor");
    rig.service.shutdown().await;
}

/// The next ping a signaling socket's peer is sent, within three seconds.
async fn next_ping(outbox: &mut selkies_rtc::signaling::SocketOutbox) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match outbox.recv().await {
                Some(Outbound::Ping(payload)) => break payload,
                Some(_) => {}
                None => panic!("the socket ended"),
            }
        }
    })
    .await
    .expect("a ping")
}

/// Each signaling socket keeps a clock of its own: a pong is resolved against the socket it
/// came on alone, the directory's beat pings a socket no sooner than the floor's interval, and
/// a socket that closes leaves the directory and every gauge over it.
#[tokio::test]
async fn a_signaling_sockets_clock_is_its_own_and_goes_with_it() {
    use crate::files::SessionDirectory;
    use crate::files::pacing::UplinkGauge;

    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let registry = rig.service.peer_registry().expect("running");
    let sessions = Arc::new(crate::webrtc::wiring::RtcSessions::default());
    sessions.bind(rig.service.clone());
    sessions.keep_floors();
    let (first_tx, mut first_out) = signaling_client(&registry, "primary").await;
    let (second_tx, mut second_out) = signaling_client(&registry, "display2").await;
    let (first_ping, second_ping) = (
        next_ping(&mut first_out).await,
        next_ping(&mut second_out).await,
    );
    let listed = sessions.uplink_sessions();
    assert_eq!(listed.len(), 2, "both sockets are listed");
    let (first, second) = (listed[0].clock.clone(), listed[1].clock.clone());
    // Each clock counts its own pings: the two payloads are alike, and the pong is the
    // second socket's alone.
    assert_eq!(first_ping, second_ping);
    second_tx.send(Inbound::Pong(second_ping)).await.unwrap();
    for _ in 0..100 {
        if second.floor_s().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(second.floor_s().is_some(), "the pong is its socket's floor");
    assert_eq!(first.floor_s(), None, "and not the other's");
    // The beat runs each second; no socket is pinged again within the floor's interval.
    let window = Duration::from_millis(2500);
    assert!(UplinkGauge::FLOOR_PING_INTERVAL > window.as_secs_f64());
    assert!(
        tokio::time::timeout(window, next_ping(&mut first_out))
            .await
            .is_err(),
        "a ping within the interval"
    );
    // The first socket closes: a gauge over its clock is left with nothing to gauge, and the
    // directory lists the second alone.
    let mut gauge = UplinkGauge::new([first.clone()]);
    first_tx.send(Inbound::CloseFrame).await.unwrap();
    for _ in 0..300 {
        if sessions.uplink_sessions().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let left = sessions.uplink_sessions();
    assert_eq!(left.len(), 1, "the closed socket leaves the directory");
    assert!(Arc::ptr_eq(&left[0].clock, &second));
    let _ = gauge.sample();
    assert!(!gauge.alive(), "a gauge over the closed socket stops");
    drop(second_tx);
    rig.service.shutdown().await;
}

/// The desktop follows the primary display's page alone, through the shared sanitizer, as over
/// WebSockets.
#[tokio::test]
async fn the_color_scheme_is_the_primary_pages_alone() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        st.displays.insert("display2".into(), entry);
    }
    for (payload, display) in [
        (json!({"color_scheme": "light"}), "display2"),
        (json!({"color_scheme": "dark"}), "primary"),
        (json!({"color_scheme": "sepia"}), "primary"),
    ] {
        rig.service.handle_update_settings(&payload, display).await;
    }
    assert_eq!(
        *rig.input.color_schemes.lock(),
        ["dark", "off"],
        "the primary's page asks, and a scheme outside the list is the server's own"
    );
    rig.service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announcements_reach_the_primary_displays_controllers_alone() {
    let rig = clip_rig();
    let (_, mut controller) = clip_peer(&rig, "c", ClientType::Controller).await;
    let (_, mut viewer) = clip_peer(&rig, "v", ClientType::Viewer).await;
    start(&rig.engine, "d2", ClientType::Controller, "display2").await;
    let (second, mut second_rx) = ChannelTx::recording();
    rig.engine.peers.lock().get_mut("d2").unwrap().channel = Some(second);
    for (_, peer) in rig.engine.peers.lock().iter_mut() {
        peer.state = crate::webrtc::peer::PeerState::Connected;
    }
    let payload = json!({"event": "closed", "id": "x"});
    assert_eq!(
        rig.engine.send_announcement("file_dialog", &payload, None),
        1
    );
    assert_eq!(
        typed(&mut controller),
        vec![json!({"type": "file_dialog", "data": payload})]
    );
    assert!(typed(&mut viewer).is_empty(), "a viewer is told nothing");
    assert!(
        typed(&mut second_rx).is_empty(),
        "nor a second display's page"
    );

    let heals = |state| rig.engine.peers.lock().get_mut("c").unwrap().state = state;
    heals(crate::webrtc::peer::PeerState::Disconnected);
    rig.engine.send_announcement("file_dialog", &payload, None);
    assert_eq!(
        typed(&mut controller).len(),
        1,
        "a connection that drops for a moment misses nothing"
    );
    heals(crate::webrtc::peer::PeerState::Connected);

    let (only, mut only_rx) = ChannelTx::recording();
    assert_eq!(
        rig.engine
            .send_announcement("file_dialog", &payload, Some(&only)),
        1
    );
    assert_eq!(
        typed(&mut only_rx).len(),
        1,
        "a page that connects is told alone"
    );
    assert!(typed(&mut controller).is_empty());
}

/// As over WebSockets: what waits is for the primary display's controllers, as what is announced
/// later is.
#[tokio::test]
async fn what_waits_is_told_the_primary_displays_controllers_as_they_connect() {
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let player = json!({"state": "playing", "title": "Song"});
    *rig.supervisor.pending.lock() = vec![("media_player".into(), player.clone())];
    for (id, client_type, display, told) in [
        ("c", ClientType::Controller, "primary", true),
        ("v", ClientType::Viewer, "primary", false),
        ("d", ClientType::Controller, "display2", false),
    ] {
        rig.peer(id, client_type, display).await;
        let (channel, mut sent) = ChannelTx::recording();
        rig.service.data_open(id, &channel);
        let sent = typed(&mut sent);
        assert!(!sent.is_empty(), "{id} connects");
        let waiting: Vec<&Json> = sent
            .iter()
            .filter(|m| m["type"] == "media_player")
            .collect();
        assert_eq!(waiting.len(), usize::from(told), "{id} on {display}");
        assert!(waiting.iter().all(|m| m["data"] == player));
    }
    rig.service.shutdown().await;
}

/// The point a page names is one of the picture it was sent, which a capture may have scaled.
#[tokio::test]
async fn a_scaled_captures_points_are_named_in_the_desktops_pixels() {
    let captures = Arc::new(FakeCaptures::default());
    let rig = Rig::with((3840, 2160), quick(), |deps| {
        deps.pipelines = Arc::new(PixelPipelines {
            captures: captures.clone(),
        });
    });
    let host = RtcInputHost {
        service: rig.service,
        screens: remote::screens(),
    };
    assert_eq!(host.video_to_native_scale("primary"), None);
    let capture = captures.of("primary").expect("the primary has a capture");
    *capture.native_scale.lock() = Some((2.0, 1.5));
    assert_eq!(host.video_to_native_scale("primary"), Some((2.0, 1.5)));
    assert_eq!(host.video_to_native_scale("display2"), None);
}

// Another machine's screen.

/// A page over WebRTC on a session that shows another machine: its size, input, and clipboard are
/// the machine's, as over WebSockets (`remote::tests`).
#[tokio::test(flavor = "multi_thread")]
async fn a_webrtc_page_shows_and_drives_another_machine() {
    if rerun_alone("webrtc::tests::a_webrtc_page_shows_and_drives_another_machine") {
        return;
    }
    let peer = remote::Peer::serve((1024, 768), true);
    remote::settings_for(&peer);
    let machine = remote::machine();
    let rig = Rig::with((0, 0), quick(), |deps| {
        deps.display = Arc::new(ServerPlane(Arc::new(RemoteDisplay::new(machine.clone()))));
        deps.pipelines = Arc::new(PixelPipelines {
            captures: Arc::new(Captures {
                remote: Some(machine.clone()),
            }),
        });
    });
    let dispatcher = remote::dispatcher(
        &machine,
        Arc::new(RtcInputHost {
            service: rig.service.clone(),
            screens: remote::screens(),
        }),
    );
    dispatcher.connect().await;
    let engine = rig.service.engine().clone();
    let clipboard = Clipboard::new(
        RtcClipboardHost::new(engine.clone()),
        dispatcher.clone(),
        Some(machine.clone()),
        ClipboardPolicy::from_settings(),
    );
    dispatcher.set_clipboard(Arc::new(clipboard.clone()));
    rig.service
        .attach_input(Arc::new(DispatcherInput(dispatcher.clone())));

    rig.service.begin().await.unwrap();
    rig.peer("page", ClientType::Controller, "primary").await;
    let (channel, mut told) = ChannelTx::recording();
    {
        let mut peers = engine.peers.lock();
        let entry = peers.get_mut("page").unwrap();
        entry.channel = Some(channel);
        entry.state = PeerState::Connected;
    }
    let say = async |message: &str| {
        engine
            .on_input_channel_message(Message::Text(message.into()), ChannelKind::Input, "page")
            .await;
    };
    say("r,1280x720").await;
    rig.service.start_primary_media().await;
    remote::shown(&machine, (1280, 720)).await;
    remote::a_page_drives_the_machine(&peer, &clipboard, &say).await;

    typed(&mut told);
    say("r,800x600").await;
    remote::shown(&machine, (800, 600)).await;
    assert_eq!(peer.hears(), [remote::Said::Size(800, 600)]);
    let resized = typed(&mut told)
        .iter()
        .any(|message| message.to_string().contains("800x600"));
    assert!(resized, "the page is told the size it got");
    assert_eq!(
        rig.service.second_screen_availability(),
        (false, ONE_DISPLAY.to_string())
    );

    // What the machine copies reaches the page.
    clipboard.spawn_monitor();
    let copied = BASE64.encode("from the machine");
    let mut arrived = false;
    for _ in 0..50 {
        peer.copies("from the machine");
        tokio::time::sleep(Duration::from_millis(100)).await;
        arrived = typed(&mut told)
            .iter()
            .any(|message| message["data"]["content"] == copied.as_str());
        if arrived {
            break;
        }
    }
    assert!(arrived);
    clipboard.stop();
    engine.stop_all_rtc_connections().await;
}

/// A login asked for over WebRTC soon after a refusal goes out at the end of the wait, if a page is
/// there by then, as over WebSockets (`remote::tests`).
#[tokio::test(flavor = "multi_thread")]
async fn a_login_asked_for_too_early_goes_out_later_for_a_page() {
    if rerun_alone("webrtc::tests::a_login_asked_for_too_early_goes_out_later_for_a_page") {
        return;
    }
    let logins = remote::refusing();
    let machine = remote::machine();
    let rig = Rig::with((0, 0), quick(), |deps| {
        deps.display = Arc::new(ServerPlane(Arc::new(RemoteDisplay::new(machine.clone()))));
        deps.pipelines = Arc::new(PixelPipelines {
            captures: Arc::new(Captures {
                remote: Some(machine.clone()),
            }),
        });
    });
    let told = || {
        let payload = rig.service.server_settings_payload("primary");
        payload["settings"]["machine_trouble"].to_string()
    };
    rig.service.begin().await.unwrap();
    rig.peer("page", ClientType::Controller, "primary").await;
    rig.service.start_primary_media().await;
    remote::refused(&logins, 1, told).await;
    rig.service.connect_machine_again().await;
    remote::refused(&logins, 2, told).await;
    rig.service.connect_machine_again().await;
    assert_eq!(
        (told().as_str(), *logins.lock()),
        (r#"{"value":"away"}"#, 2)
    );
    let transport: Arc<dyn ScreenTransport> = rig.service.clone();
    let watch = tokio::spawn(machine.clone().watch([transport]));
    remote::pass(&machine, Duration::from_secs(3));
    remote::refused(&logins, 3, told).await;

    rig.service.connect_machine_again().await;
    rig.service
        .engine
        .stop_rtc_connection("page", "controller")
        .await;
    remote::pass(&machine, Duration::from_secs(6));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*logins.lock(), 3, "nobody is there");
    watch.abort();
}

/// A host whose displays are its monitors.
async fn monitors_rig() -> Rig {
    let rig = Rig::new((1920, 1080), quick());
    rig.plane.monitors.store(true, Ordering::Relaxed);
    rig.service.st.lock().host_monitors = true;
    rig.service.begin().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    rig
}

async fn page_comes(rig: &Rig, id: &str) {
    rig.service.apply_hello_size(Some((1280, 720))).await;
    rig.peer(id, ClientType::Controller, "primary").await;
    rig.service.start_primary_media().await;
}

fn arranged(rig: &Rig) -> bool {
    rig.plane.arranged.load(Ordering::Relaxed)
}

async fn second_page(rig: &Rig) {
    {
        let mut st = rig.service.st.lock();
        let seeds = st.seeds.clone();
        let entry = crate::ws::state::DisplayState::new(&seeds, None, true, None);
        st.displays.insert("display2".into(), entry);
    }
    rig.peer("c2", ClientType::Controller, "display2").await;
    rig.service.on_resize_handler("800x600", "display2").await;
}

/// Where no limit is set, a few displays past the host's monitors are let in, to have one made or
/// wait for the layout, and under names of monitors alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn displays_without_a_monitor_are_few() {
    let rig = monitors_rig().await;
    for display in ["desk", "display2", "display3", "display4", "display5"] {
        let start = session_start(&format!("client-{display}"), display, "right");
        rig.service.handle_session_start(start).await;
    }
    let mut there: Vec<String> = rig.service.st.lock().displays.keys().cloned().collect();
    there.sort();
    assert_eq!(there, ["display2", "display3", "display4", "primary"]);
    let pages = rig.service.st.lock().peer_tabs.len();
    assert_eq!(pages, 3, "nothing is kept of those refused");
    rig.service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_page_arranges_the_host() {
    let rig = monitors_rig().await;
    page_comes(&rig, "c1").await;
    rig.service.on_resize_handler("1300x700", "primary").await;
    assert!(rig.primary().is_running());
    assert!(arranged(&rig), "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_alone_arranges_the_host() {
    let rig = monitors_rig().await;
    rig.peer("v1", ClientType::Viewer, "primary").await;
    rig.service.start_primary_media().await;
    assert!(rig.primary().is_running());
    assert!(arranged(&rig), "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_second_page_keeps_the_host_arranged() {
    let rig = monitors_rig().await;
    page_comes(&rig, "c1").await;
    second_page(&rig).await;
    assert!(arranged(&rig));
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!rig.service.consumer_flags("display2").is_empty());
    assert!(arranged(&rig), "display2 still streams: {:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_page_puts_the_host_back() {
    let rig = monitors_rig().await;
    page_comes(&rig, "c1").await;
    second_page(&rig).await;
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.service
        .engine
        .stop_rtc_connection("c2", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(rig.service.engine.peers.lock().iter().count(), 0);
    assert!(!arranged(&rig), "nobody is there: {:?}", rig.steps());
}

/// A page resized over a monitor that keeps its size leaves the capture alone; a monitor that changes
/// has it started once for its new size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_is_started_again_only_where_its_monitor_changed() {
    let rig = monitors_rig().await;
    *rig.plane.refuses.lock() = Some((1920, 1080));
    page_comes(&rig, "c1").await;
    let starts = || {
        let anew = |s: &&String| *s == "restart" || s.starts_with("follow");
        rig.steps().iter().filter(anew).count()
    };
    rig.log.lock().clear();
    for size in ["1600x900", "1400x800"] {
        rig.service.on_resize_handler(size, "primary").await;
    }
    assert!(rig.steps().iter().any(|s| s == "root 1920 1080"));
    assert_eq!(starts(), 0, "{:?}", rig.steps());
    *rig.plane.refuses.lock() = None;
    rig.service.on_resize_handler("1500x844", "primary").await;
    assert_eq!(starts(), 1, "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_comes_back_is_sized_again() {
    let rig = monitors_rig().await;
    page_comes(&rig, "c1").await;
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(rig.steps().iter().any(|s| s == "restore"));
    rig.log.lock().clear();
    page_comes(&rig, "c2").await;
    rig.service.on_resize_handler("1280x720", "primary").await;
    assert!(
        rig.steps().iter().any(|s| s.starts_with("root 1280 720")),
        "{:?}",
        rig.steps()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_never_connected_puts_the_host_back() {
    let rig = monitors_rig().await;
    rig.service.apply_hello_size(Some((1280, 720))).await;
    rig.peer("c1", ClientType::Controller, "primary").await;
    assert!(rig.steps().iter().any(|s| s == "root 1280 720"));
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        rig.steps().iter().any(|s| s == "restore"),
        "{:?}",
        rig.steps()
    );
}

/// The size an administrator set makes no monitor before there is a page for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_size_waits_for_the_first_page() {
    let rig = Rig::new((1920, 1080), quick());
    rig.plane.monitors.store(true, Ordering::Relaxed);
    rig.service.st.lock().manual_dims = Some((1600, 900));
    rig.service.begin().await.unwrap();
    let sized = || rig.steps().iter().any(|s| s == "root 1600 900");
    assert!(!sized(), "{:?}", rig.steps());
    page_comes(&rig, "c1").await;
    assert!(sized(), "{:?}", rig.steps());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resize_after_the_shutdown_makes_no_monitor() {
    let rig = monitors_rig().await;
    page_comes(&rig, "c1").await;
    rig.service.shutdown().await;
    rig.log.lock().clear();
    rig.service.apply_hello_size(Some((1400, 800))).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !rig.steps().iter().any(|s| s.starts_with("root")),
        "{:?}",
        rig.steps()
    );
}

/// The first page finds the driver resting, a later one finds it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_size_the_host_refused_is_asked_for_again() {
    let rig = Rig::new((1920, 1080), quick());
    rig.plane.monitors.store(true, Ordering::Relaxed);
    rig.service.st.lock().manual_dims = Some((1600, 900));
    *rig.plane.refuses.lock() = Some((1920, 1080));
    rig.service.begin().await.unwrap();
    page_comes(&rig, "c1").await;
    rig.service
        .engine
        .stop_rtc_connection("c1", "controller")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    *rig.plane.refuses.lock() = None;
    rig.log.lock().clear();
    page_comes(&rig, "c2").await;
    assert!(
        rig.steps().iter().any(|s| s == "root 1600 900"),
        "{:?}",
        rig.steps()
    );
}

/// The size of the hello is for the virtual display, which has to be the primary one by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_is_arranged_before_its_first_resize() {
    let rig = monitors_rig().await;
    rig.service.apply_hello_size(Some((1280, 720))).await;
    assert!(rig.steps().iter().any(|s| s == "root 1280 720"));
    assert!(arranged(&rig), "{:?}", rig.steps());
}

/// A page whose token goes after its hello, before its session starts or while it does, when no
/// reconciliation finds a peer of it, is given no stream.
#[tokio::test]
async fn a_token_revoked_before_its_session_runs_opens_none() {
    let entry = |role: &str| crate::ws::host::TokenEntry {
        role: role.into(),
        slot: Json::Null,
    };
    for left in [vec![], vec![("tok".to_string(), entry("viewer"))]] {
        for during in [false, true] {
            let rig = Rig::new((1920, 1080), quick());
            rig.service.begin().await.unwrap();
            rig.signaling_up("p").await;
            *rig.tokens.table.lock() = Some(vec![("tok".into(), entry("controller"))]);
            let start = selkies_rtc::signaling::SessionStart {
                client_token: Some("tok".into()),
                ..session_start("p", "primary", "")
            };
            if during {
                *rig.tokens.next.lock() = Some(left.clone());
            } else {
                *rig.tokens.table.lock() = Some(left.clone());
                rig.service.reconcile_webrtc_peers().await;
            }
            rig.service.handle_session_start(start).await;
            assert!(
                rig.service.engine.peers.lock().get("p").is_none(),
                "during {during}, left {}: it is streamed to",
                left.len()
            );
            rig.service.shutdown().await;
        }
    }
}

/// What a page signals while its peer's task is busy is held up to a bound, and the end of its
/// session reaches the task all the same.
#[tokio::test]
async fn a_page_s_waiting_signaling_is_bounded() {
    use crate::webrtc::service::{PEER_QUEUE_MAX_BYTES, PeerQueue};
    use selkies_rtc::signaling::{ClientEvent, IceBody};

    let (queue, mut events) = PeerQueue::new();
    let answer = || ClientEvent::Sdp {
        peer_id: "p".into(),
        kind: "answer".into(),
        sdp: "x".repeat(64 * 1024),
    };
    let candidate = || ClientEvent::Ice {
        peer_id: "p".into(),
        ice: IceBody::default(),
    };
    let taken = (0..1000).filter(|_| queue.send(answer())).count();
    assert_eq!(taken, PEER_QUEUE_MAX_BYTES / (64 * 1024) - 1);
    assert!((0..10_000).filter(|_| queue.send(candidate())).count() < 1000);
    assert!(queue.send(ClientEvent::SessionEnd {
        peer_id: "p".into(),
        client_type: "viewer".into(),
    }));
    assert!(matches!(events.recv().await, Some(ClientEvent::Sdp { .. })));
    assert!(queue.send(candidate()), "room again");
}

/// A page of a second display comes back in the place of its own old session while the display that
/// session held is being released: the display is there for the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_displays_page_that_comes_back_keeps_its_display() {
    async fn until(what: &str, reached: impl Fn() -> bool) {
        for _ in 0..500 {
            if reached() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}");
    }
    let rig = Rig::new((1920, 1080), quick());
    rig.service.begin().await.unwrap();
    let registry = rig.service.peer_registry().expect("running");
    let peers = || rig.service.engine.peers.lock().ids();
    let (old, mut old_out) = signaling_client(&registry, "display2").await;
    loop {
        let heard = tokio::time::timeout(Duration::from_secs(5), old_out.recv()).await;
        match heard.expect("the page is answered") {
            Some(Outbound::Text(text)) if text.starts_with("SESSION_OK") => break,
            // The server's own side of signaling is not there yet: the page asks again.
            Some(Outbound::Text(text)) if text.starts_with("ERROR") => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                old.send(Inbound::Text("SESSION server".into()))
                    .await
                    .unwrap();
            }
            other => assert!(other.is_some(), "the page's socket closed"),
        }
    }
    until("the first session starts", || peers().len() == 1).await;
    let first = peers();
    // What the page asks for once its data channel is open.
    rig.service.on_resize_handler("1280x720", "display2").await;
    let pipeline = rig.factory.made.lock().get("display2").cloned();
    let pipeline = pipeline.expect("the display has its pipeline");
    let hold = Arc::new(tokio::sync::Notify::new());
    *pipeline.hold_stop.lock() = Some(hold.clone());

    let (_new, _new_out) = signaling_client(&registry, "display2").await;
    let came = || peers().iter().any(|id| !first.contains(id));
    until("the old display ends or the page is back", || {
        pipeline.hold_stop.lock().is_none() || came()
    })
    .await;
    // Time for the page to come back while the capture of its old display ends.
    for _ in 0..20 {
        if came() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    hold.notify_one();
    until("the page is back", came).await;
    for _ in 0..30 {
        let registered = rig.service.st.lock().displays.contains_key("display2");
        let graph = has_graph(&rig.service.engine, "display2");
        assert!(
            registered && graph,
            "registered {registered}, graph {graph}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    rig.service.shutdown().await;
}
