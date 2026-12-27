/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Reusable building blocks for embedding [`crate::ws::WsService`] inside an application that
//! renders its own video and audio rather than capturing an X11 or Wayland desktop.
//!
//! Applications supply frames through [`AppCaptureHost`] (backed by [`pixelflux::AppPipeline`],
//! supporting both zero-copy GPU DMA-BUFs and CPU/host RGBA/BGRA frames) and audio through
//! [`PushAudioHost`] (backed by [`pcmflux::PushAudioEncoder`]). Desktop-only subsystems
//! (`Clipboard`, `Webcam`, `Display`, `Stats`, `Supervisor`, `Input`, `Tokens`) have lightweight
//! implementations here so an embedder only overrides what it uses.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use pcmflux::{AudioCaptureSettings, PushAudioEncoder};
use pixelflux::encoders::dmabuf::DmabufDesc;
use pixelflux::encoders::reference::ReferenceReport;
use pixelflux::pipeline::Damage;
use pixelflux::sink::CursorSink;
use pixelflux::{AppPipeline, CaptureSettings, LiveTunables, StreamInfo, StreamStats};
use serde_json::{Map, Value as Json};
use tokio::sync::broadcast;

use crate::audio::{AudioCapability, AudioDecodes, AudioPacket, MicWrite, PtsClock, RED_SETTLE};
use crate::capture::FrameBatch;
use crate::display::Layouts;
use crate::stats::StreamSource;
use crate::webcam::demand::DemandTransport;
use crate::ws::client::ClientId;
use crate::ws::host::{
    Audio, CaptureFactory, CaptureHandle, Clipboard, Display, Input, LayoutOutcome, MicUplink,
    Stats, Supervisor, TokenEntry, Tokens, Webcam,
};

/// Encoded video batches a subscriber may fall behind by before it skips ahead.
const VIDEO_CHANNEL_DEPTH: usize = 64;
/// Audio packets a subscriber may fall behind by before it skips ahead.
const AUDIO_CHANNEL_DEPTH: usize = 128;

/// Push-driven video capture implementing [`CaptureHandle`] over [`pixelflux::AppPipeline`].
///
/// The application calls [`Self::push_dmabuf`] (a GPU frame, zero-copy) or [`Self::push_host`]
/// (host-memory RGBA or BGRA) on its render loop, and the encoded batches fan out over a
/// broadcast channel to every relay. The pipeline is the pushing thread's alone: it is locked
/// only there, for the length of a frame, and what the control plane asks of it from the
/// tokio workers (a restart, a key frame, a reference report, a rate, a size) is queued and
/// taken by that thread before its next frame, so no worker waits on an encode or opens an
/// encoder. What the control plane reads back (the size, the codec, what the stream runs on,
/// its counts) comes from atomics and the pipeline's report, which the pushing thread keeps
/// current, without the pipeline's lock.
pub struct AppCaptureHost {
    pipeline: Mutex<Option<AppPipeline>>,
    pending: Mutex<Pending>,
    prefer_dmabuf: AtomicBool,
    capturing: AtomicBool,
    tx: broadcast::Sender<Arc<FrameBatch>>,
    /// The pipeline's encoded size, as `width << 32 | height`; 0 before its first frame.
    size: AtomicU64,
    /// Whether the pipeline takes a dmabuf as it stands.
    zero_copy: AtomicBool,
    /// The codec the pipeline runs, after any fallback.
    codec: Mutex<Option<String>>,
    /// The report the pipeline records into, read for [`StreamSource`].
    report: Mutex<Option<Arc<pixelflux::report::StreamReport>>>,
}

/// What the control plane asked of the pipeline since its last frame.
#[derive(Default)]
struct Pending {
    /// Settings to (re)start the pipeline with.
    restart: Option<CaptureSettings>,
    key_frame: bool,
    reports: Vec<ReferenceReport>,
    bitrate_kbps: Option<i32>,
    link_kbps: Option<i32>,
    fps: Option<f64>,
    tunables: Option<LiveTunables>,
    size: Option<(u32, u32)>,
}

impl AppCaptureHost {
    /// Create a new push-frame capture host.
    ///
    /// When `prefer_dmabuf` is `true`, the pipeline attempts zero-copy GPU DMA-BUF encoding
    /// (VA-API or NVENC) whenever hardware encoding is enabled in `CaptureSettings`, falling back
    /// to host upload or CPU software encoding automatically.
    #[must_use]
    pub fn new(prefer_dmabuf: bool) -> Arc<Self> {
        let (tx, _) = broadcast::channel(VIDEO_CHANNEL_DEPTH);
        Arc::new(Self {
            pipeline: Mutex::new(None),
            pending: Mutex::new(Pending::default()),
            prefer_dmabuf: AtomicBool::new(prefer_dmabuf),
            capturing: AtomicBool::new(false),
            tx,
            size: AtomicU64::new(0),
            zero_copy: AtomicBool::new(prefer_dmabuf),
            codec: Mutex::new(None),
            report: Mutex::new(None),
        })
    }

    /// Whether the pipeline takes a zero-copy GPU dmabuf; before its first frame, whether it
    /// was asked to prefer one.
    #[must_use]
    pub fn supports_dmabuf(&self) -> bool {
        self.zero_copy.load(Ordering::Acquire)
    }

    /// The encoded size `(width, height)`, once a frame has been pushed.
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        let packed = self.size.load(Ordering::Acquire);
        (packed != 0).then_some(((packed >> 32) as u32, packed as u32))
    }

    /// Push one zero-copy Linux DRM PRIME DMA-BUF frame into the encoder and fan out any encoded
    /// batch to subscribers. Returns `Ok(true)` if a batch was emitted, `Ok(false)` if no output
    /// was due (or not capturing), or `Err` if DMA-BUF encoding is unavailable or failed.
    pub fn push_dmabuf(&self, dmabuf: &DmabufDesc, damage: Damage) -> Result<bool, String> {
        self.push_dmabuf_scaled(dmabuf, dmabuf.width, dmabuf.height, damage)
    }

    /// Push one zero-copy Linux DRM PRIME DMA-BUF frame scaled in hardware to
    /// `(target_width, target_height)` and fan out any encoded batch to subscribers.
    pub fn push_dmabuf_scaled(
        &self,
        dmabuf: &DmabufDesc,
        target_width: u32,
        target_height: u32,
        damage: Damage,
    ) -> Result<bool, String> {
        if !self.capturing.load(Ordering::Acquire) {
            return Ok(false);
        }
        let frames = self.with_pipeline(|pipe| {
            pipe.push_dmabuf_scaled(dmabuf, target_width, target_height, damage)
        });
        match frames {
            Some(frames) => Ok(self.publish(frames?)),
            None => Ok(false),
        }
    }

    /// Push one host-memory RGBA (`rgba = true`) or BGRA (`rgba = false`) frame into the encoder
    /// and fan out any encoded batch to subscribers.
    pub fn push_host(
        &self,
        pixels: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        rgba: bool,
        damage: Damage,
    ) -> bool {
        self.push_host_scaled(pixels, stride, width, height, width, height, rgba, damage)
    }

    /// Push one host-memory RGBA (`rgba = true`) or BGRA (`rgba = false`) frame scaled to
    /// `(target_width, target_height)` into the encoder and fan out any encoded batch.
    #[expect(
        clippy::too_many_arguments,
        reason = "the frame's geometry and byte order are the caller's, given as they lie"
    )]
    pub fn push_host_scaled(
        &self,
        pixels: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
        rgba: bool,
        damage: Damage,
    ) -> bool {
        if !self.capturing.load(Ordering::Acquire) {
            return false;
        }
        self.with_pipeline(|pipe| {
            pipe.push_host_scaled(
                pixels,
                stride,
                width,
                height,
                target_width,
                target_height,
                rgba,
                damage,
            )
        })
        .is_some_and(|frames| self.publish(frames))
    }

    /// Run `push` on the pipeline after applying what the control plane queued for it, then
    /// publish what the control plane reads of it; `None` where it was never started.
    fn with_pipeline<R>(&self, push: impl FnOnce(&mut AppPipeline) -> R) -> Option<R> {
        let mut guard = self.pipeline.lock();
        let asked = std::mem::take(&mut *self.pending.lock());
        let prefer_dmabuf = self.prefer_dmabuf.load(Ordering::Relaxed);
        if let Some(mut settings) = asked.restart {
            match guard.as_mut() {
                Some(pipe) => {
                    let (w, h) = pipe.dimensions();
                    settings.width = w as i32;
                    settings.height = h as i32;
                    pipe.reconfigure(settings, prefer_dmabuf);
                }
                None => {
                    let pipe = AppPipeline::new(settings, prefer_dmabuf);
                    *self.report.lock() = Some(pipe.report());
                    *guard = Some(pipe);
                }
            }
        }
        let pipe = guard.as_mut()?;
        for report in asked.reports {
            pipe.take_report(report);
        }
        if asked.key_frame {
            pipe.request_idr();
        }
        if asked.bitrate_kbps.is_some() || asked.fps.is_some() {
            let s = pipe.settings();
            let kbps = asked.bitrate_kbps.unwrap_or(s.video_bitrate_kbps);
            let (vbv, fps) = (s.video_vbv_multiplier, asked.fps.unwrap_or(s.target_fps));
            pipe.update_rate(kbps, vbv, fps);
        }
        if let Some(kbps) = asked.link_kbps {
            pipe.set_link_rate(kbps);
        }
        if let Some(tunables) = &asked.tunables {
            pipe.update_tunables(tunables);
        }
        if let Some((w, h)) = asked.size {
            pipe.reshape(w, h);
        }
        let out = push(pipe);
        let (w, h) = pipe.dimensions();
        self.size
            .store(u64::from(w) << 32 | u64::from(h), Ordering::Release);
        self.zero_copy
            .store(pipe.supports_dmabuf(), Ordering::Release);
        let codec = pipe.codec().name();
        let mut known = self.codec.lock();
        if known.as_deref() != Some(codec) {
            *known = Some(codec.to_string());
        }
        Some(out)
    }

    /// Queue `ask` for the pipeline's next frame.
    fn ask(&self, ask: impl FnOnce(&mut Pending)) {
        ask(&mut self.pending.lock());
    }

    /// Hand an encoded batch to every relay; `false` where the frame made none.
    fn publish(&self, frames: Vec<pixelflux::sink::Frame>) -> bool {
        if frames.is_empty() {
            return false;
        }
        let _ = self.tx.send(Arc::new(FrameBatch {
            frames,
            still: Vec::new(),
            chop: None,
        }));
        true
    }
}

impl StreamSource for AppCaptureHost {
    fn stream_info(&self) -> Option<StreamInfo> {
        let report = self.report.lock().clone()?;
        Some(StreamInfo {
            info: AppPipeline::describe(&report),
            renderer: None,
        })
    }

    fn stream_stats(&self) -> Option<StreamStats> {
        let report = self.report.lock().clone()?;
        Some(StreamStats {
            totals: report.totals(),
            peaks: report.take_peaks(),
        })
    }
}

impl CaptureHandle for AppCaptureHost {
    /// (Re)start the pipeline with `settings` from its next frame. A restart keeps the size it
    /// runs at rather than the control plane's idea of the display's, since the application
    /// sizes the frames it pushes.
    fn start(&self, settings: CaptureSettings) -> Result<(), String> {
        self.ask(|p| p.restart = Some(settings));
        self.capturing.store(true, Ordering::Release);
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        self.capturing.store(false, Ordering::Release);
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<FrameBatch>> {
        self.tx.subscribe()
    }

    fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    fn request_idr_frame(&self) {
        self.ask(|p| p.key_frame = true);
    }

    fn invalidate_reference(&self, frame_id: u16, withheld: bool) {
        let report = if withheld {
            ReferenceReport::Withheld(frame_id)
        } else {
            ReferenceReport::Lost(frame_id)
        };
        self.ask(|p| p.reports.push(report));
    }

    fn acknowledge_reference(&self, frame_id: u16, held: bool) {
        let report = if held {
            ReferenceReport::Held(frame_id)
        } else {
            ReferenceReport::Sent(frame_id)
        };
        self.ask(|p| p.reports.push(report));
    }

    fn update_video_bitrate(&self, kbps: i32) -> Result<(), String> {
        self.ask(|p| p.bitrate_kbps = Some(kbps));
        Ok(())
    }

    fn update_link_rate(&self, kbps: i32) -> Result<(), String> {
        self.ask(|p| p.link_kbps = Some(kbps));
        Ok(())
    }

    fn update_framerate(&self, fps: f64) -> Result<(), String> {
        self.ask(|p| p.fps = Some(fps));
        Ok(())
    }

    fn update_display_rate(&self, _fps: f64) -> Result<(), String> {
        Ok(())
    }

    fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), String> {
        let tunables = LiveTunables::from_settings(settings);
        self.ask(|p| p.tunables = Some(tunables));
        Ok(())
    }

    fn update_capture_region(&self, _x: i32, _y: i32, w: i32, h: i32) -> Result<(), String> {
        if let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h))
            && w > 0
            && h > 0
        {
            self.ask(|p| p.size = Some((w, h)));
        }
        Ok(())
    }

    fn active_codec(&self) -> Option<String> {
        self.codec.lock().clone()
    }

    fn set_cursor_sink(&self, _sink: Option<Arc<dyn CursorSink>>) {}

    fn realized_geometry(&self, _output: u32) -> Result<Option<(i32, i32, f64)>, String> {
        Ok(self.dimensions().map(|(w, h)| (w as i32, h as i32, 1.0)))
    }

    fn capture_state(&self, _output: u32) -> (String, Option<String>) {
        if self.is_capturing() {
            ("running".into(), None)
        } else {
            ("idle".into(), None)
        }
    }
}

/// [`CaptureFactory`] returning a shared [`AppCaptureHost`] for every display request.
pub struct SingleCaptureFactory {
    host: Arc<AppCaptureHost>,
}

impl SingleCaptureFactory {
    /// A factory handing out `host` for every display.
    #[must_use]
    pub fn new(host: Arc<AppCaptureHost>) -> Arc<Self> {
        Arc::new(Self { host })
    }
}

impl CaptureFactory for SingleCaptureFactory {
    fn capture(&self, _display_id: &str) -> Arc<dyn CaptureHandle> {
        Arc::clone(&self.host) as Arc<dyn CaptureHandle>
    }
}

/// Push-driven audio host implementing [`Audio`] over [`pcmflux::PushAudioEncoder`].
///
/// Each packet's RTP timestamp is its frame's own on the desktop engine's continuous 48 kHz
/// clock ([`PtsClock`]): a gated silence advances it as far as the silence lasted, a frame's
/// pause mark and stereo companion share the frame's, and a stop and start re-anchors it by
/// the time that passed between them. The RED distance is the desktop engine's rule too: the
/// configured one while every page that said what it decodes takes Opus+RED and none has stayed
/// silent past [`RED_SETTLE`], plain Opus otherwise, applied from the next frame.
pub struct PushAudioHost {
    encoder: Mutex<PushAudioEncoder>,
    capturing: AtomicBool,
    tx: broadcast::Sender<AudioPacket>,
    clock: Mutex<PtsClock>,
    /// Counts the starts, so the clock re-anchors on the first frame after one.
    epoch: AtomicU64,
    /// The distance the settings asked for, which the pages may hold to 0.
    red_distance: usize,
    /// What each page said about Opus+RED, and when it joined.
    clients: Mutex<HashMap<ClientId, (AudioCapability, std::time::Instant)>>,
    sample_rate: u32,
    /// The duration of one packet, in milliseconds.
    packet_ms: f64,
    /// The channels the encoder codes; a two-channel frame of a surround stream is its stereo
    /// companion.
    channels: usize,
}

impl PushAudioHost {
    /// Create a push-PCM audio host with `settings` (defaults to 48 kHz stereo 128 kbps Opus
    /// with Selkies' WebSocket framing). Raw PCM is not sent from here, since a page may join
    /// that takes none.
    ///
    /// # Errors
    ///
    /// The encoder's, for settings pcmflux refuses.
    pub fn new(settings: AudioCaptureSettings) -> Result<Arc<Self>, pcmflux::Error> {
        let settings = AudioCaptureSettings {
            pcm: false,
            ..settings
        };
        let sample_rate = settings.sample_rate;
        let packet_ms = settings.frame_duration_ms;
        let red_distance = settings.red_distance.max(0) as usize;
        let mut encoder = PushAudioEncoder::new(settings)?;
        encoder.set_red_distance(0);
        let mut clock = PtsClock::new();
        let scale = 48_000 / u64::from(sample_rate.max(1));
        clock.set_frame_samples(
            i64::try_from(encoder.frame_size_per_channel() as u64 * scale).unwrap_or(i64::MAX),
        );
        let channels = encoder.channels();
        let (tx, _) = broadcast::channel(AUDIO_CHANNEL_DEPTH);
        Ok(Arc::new(Self {
            encoder: Mutex::new(encoder),
            capturing: AtomicBool::new(true),
            tx,
            clock: Mutex::new(clock),
            epoch: AtomicU64::new(1),
            red_distance,
            clients: Mutex::new(HashMap::new()),
            sample_rate,
            packet_ms,
            channels,
        }))
    }

    /// Push interleaved `i16` PCM samples at the configured sample rate and channel count.
    pub fn push_i16(&self, samples: &[i16]) {
        if self.capturing.load(Ordering::Acquire) {
            let mut enc = self.encoder.lock();
            enc.set_red_distance(self.gated_distance());
            enc.push_i16(samples, |frame| self.send(&frame));
        }
    }

    /// Push interleaved `f32` PCM samples in `[-1.0, 1.0]`.
    pub fn push_f32(&self, samples: &[f32]) {
        if self.capturing.load(Ordering::Acquire) {
            let mut enc = self.encoder.lock();
            enc.set_red_distance(self.gated_distance());
            enc.push_f32(samples, |frame| self.send(&frame));
        }
    }

    /// Emit the `[0x01, WS_QUIET]` marker when pausing audio output.
    pub fn flush_quiet(&self) {
        self.encoder.lock().flush_quiet(|frame| self.send(&frame));
    }

    /// The RED distance the pages allow now (see the type's documentation).
    fn gated_distance(&self) -> usize {
        let clients = self.clients.lock();
        let plain = clients
            .values()
            .any(|(capability, joined)| match capability {
                AudioCapability::Settled(decodes) => !decodes.red,
                AudioCapability::Unsettled => joined.elapsed() >= RED_SETTLE,
            });
        if clients.is_empty() || plain {
            0
        } else {
            self.red_distance
        }
    }

    /// Hand `frame` to every subscriber, stamped on the continuous 48 kHz clock. A send with no
    /// subscriber is a frame nobody is listening to, which is dropped.
    fn send(&self, frame: &pcmflux::AudioFrame) {
        let scale = 48_000 / u64::from(self.sample_rate.max(1));
        let rtp_pts = self.clock.lock().map(
            frame.pts().saturating_mul(scale),
            std::time::Instant::now(),
            self.epoch.load(Ordering::Acquire),
        );
        let _ = self.tx.send(AudioPacket {
            data: Bytes::copy_from_slice(frame.as_bytes()),
            pts: frame.pts(),
            rtp_pts,
            channels: frame.channels(),
            companion: self.channels > 2 && frame.channels() == 2,
        });
    }
}

/// The microphone of an application host, which takes none.
struct NoopMicUplink;

#[async_trait]
impl MicUplink for NoopMicUplink {
    async fn open(&mut self) -> bool {
        false
    }

    async fn write(&mut self, _packet: &[u8]) -> MicWrite {
        MicWrite::Refused
    }

    async fn close(&mut self) {}
}

#[async_trait]
impl Audio for PushAudioHost {
    async fn start(&self) -> bool {
        if !self.capturing.swap(true, Ordering::AcqRel) {
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        true
    }

    async fn stop(&self) {
        self.capturing.store(false, Ordering::Release);
        self.flush_quiet();
    }

    fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    fn set_bitrate(&self, bps: i32) {
        let _ = self.encoder.lock().set_bitrate(bps);
    }

    /// Nothing: the application's encoder keeps the coding and the packet duration it was
    /// opened with.
    fn set_format(&self, _codec: Option<&str>, _frame_ms: Option<&str>) {}

    fn fixed_packet_ms(&self) -> Option<String> {
        Some(self.packet_ms.to_string())
    }

    fn red_distance(&self) -> usize {
        if self.is_capturing() {
            self.gated_distance()
        } else {
            0
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<AudioPacket> {
        self.tx.subscribe()
    }

    fn client_joined(&self, id: ClientId) {
        self.clients
            .lock()
            .insert(id, (AudioCapability::Unsettled, std::time::Instant::now()));
    }

    fn client_decodes(&self, id: ClientId, decodes: AudioDecodes) {
        if let Some(client) = self.clients.lock().get_mut(&id) {
            client.0 = AudioCapability::Settled(decodes);
        }
    }

    async fn client_left(&self, id: ClientId, ends_capture: bool) {
        self.clients.lock().remove(&id);
        if ends_capture {
            self.flush_quiet();
        }
    }

    async fn apply_initial_policy(&self, _display_id: &str, _viewer: bool, _others_listen: bool) {
        self.start().await;
    }

    fn mic_uplink(&self, _peer: &str) -> Box<dyn MicUplink> {
        Box::new(NoopMicUplink)
    }
}

/// Application-owned display reporting its current source dimensions without X11 or Wayland.
pub struct AppDisplay {
    width: AtomicU32,
    height: AtomicU32,
}

impl AppDisplay {
    /// Create a display adapter seeded with `(width, height)`.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            width: AtomicU32::new(width.max(2)),
            height: AtomicU32::new(height.max(2)),
        })
    }

    /// Update the application's realized pixel dimensions.
    pub fn set_size(&self, width: u32, height: u32) {
        self.width.store(width.max(2), Ordering::Release);
        self.height.store(height.max(2), Ordering::Release);
    }

    /// Current `(width, height)`.
    #[must_use]
    pub fn size(&self) -> (i32, i32) {
        (
            self.width.load(Ordering::Acquire) as i32,
            self.height.load(Ordering::Acquire) as i32,
        )
    }
}

#[async_trait]
impl Display for AppDisplay {
    async fn ensure_window_manager(&self, _display_count: usize) {}
    async fn retire_displays(&self) {}

    async fn current_root_size(&self) -> Option<(i32, i32)> {
        Some(self.size())
    }

    async fn grow_framebuffer(&self, _w: i32, _h: i32) -> bool {
        false
    }

    async fn apply_extended_layout(
        &self,
        layouts: &mut Layouts,
        _w: i32,
        _h: i32,
        _fps: f64,
    ) -> bool {
        let (w, h) = self.size();
        for layout in layouts.values_mut() {
            layout.w = w;
            layout.h = h;
            layout.x = 0;
            layout.y = 0;
        }
        true
    }

    async fn read_realized_root(&self, _fallback: (i32, i32)) -> (i32, i32) {
        self.size()
    }

    async fn refresh_output_mode(&self, _fps: f64) {}
    async fn set_dpi(&self, _dpi: i32) -> bool {
        false
    }
    async fn set_cursor_size(&self, _size: i32) -> bool {
        false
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
        LayoutOutcome::default()
    }

    async fn wayland_layout_after_primary(
        &self,
        _layouts: &mut Layouts,
        _dpis: &HashMap<String, String>,
    ) -> LayoutOutcome {
        LayoutOutcome::default()
    }

    async fn wayland_size_screen(&self, _w: i32, _h: i32, _scale: f64, _grow_only: bool) {}
    async fn wayland_scale_screen(&self, _scale: f64) {}
    async fn wayland_destroy_output(&self, _display_id: &str) {}
    async fn retire_session_screens(&self, _secondaries: &[String]) {}
    async fn wayland_set_cursor_size(&self, _size: i32) -> bool {
        false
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
        Some(1)
    }
    fn session_screen_capability(&self) -> (bool, String) {
        (false, "single-display application host".into())
    }
    async fn probe_session_screen_capability(&self) -> (bool, String) {
        self.session_screen_capability()
    }
    fn schedule_session_screen_layout(&self, _layouts: &Layouts) {}
}

/// Updatable token table for embedded hosts that authenticate stream clients dynamically.
///
/// Where the server's own [`crate::http::tokens::TokenTable`] follows the server's settings
/// (secure where a master token is configured), an embedding application decides for itself
/// whether its sockets take tokens, and provisions them as its own sessions come and go.
pub struct DynamicTokens {
    secure: bool,
    table: RwLock<HashMap<String, TokenEntry>>,
    mk_token: RwLock<Option<String>>,
}

impl DynamicTokens {
    /// Open (unauthenticated) token policy for streams already authorized by an upstream proxy.
    #[must_use]
    pub fn open() -> Arc<Self> {
        Arc::new(Self {
            secure: false,
            table: RwLock::new(HashMap::new()),
            mk_token: RwLock::new(None),
        })
    }

    /// Secure token policy requiring every WebSocket client to present a provisioned token.
    #[must_use]
    pub fn secure() -> Arc<Self> {
        Arc::new(Self {
            secure: true,
            table: RwLock::new(HashMap::new()),
            mk_token: RwLock::new(None),
        })
    }

    /// Replace the provisioned token table atomically.
    pub fn set_tokens(&self, tokens: HashMap<String, TokenEntry>, active_mk: Option<String>) {
        *self.table.write() = tokens;
        *self.mk_token.write() = active_mk;
    }

    /// Insert or update a single token entry.
    pub fn insert(&self, token: String, entry: TokenEntry) {
        self.table.write().insert(token, entry);
    }

    /// Remove a token entry.
    pub fn remove(&self, token: &str) {
        self.table.write().remove(token);
    }
}

#[async_trait]
impl Tokens for DynamicTokens {
    fn is_secure(&self) -> bool {
        self.secure
    }

    async fn wait_config_gate(&self) {}

    fn lookup(&self, token: &str) -> Option<TokenEntry> {
        let table = self.table.read();
        let mut matched: Option<TokenEntry> = None;
        for (k, v) in table.iter() {
            if crate::http::auth::ct_eq(k.as_bytes(), token.as_bytes()) {
                matched = Some(v.clone());
            }
        }
        matched
    }

    fn active_mk_token(&self) -> Option<String> {
        self.mk_token.read().clone()
    }
}

/// Minimal [`Supervisor`] reporting active WebSockets transport mode and tracking client presence.
pub struct AppSupervisor {
    clients_present: AtomicBool,
}

impl AppSupervisor {
    /// A supervisor with no client present yet.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clients_present: AtomicBool::new(false),
        })
    }

    /// Whether at least one streaming client is currently connected.
    #[must_use]
    pub fn clients_present(&self) -> bool {
        self.clients_present.load(Ordering::Acquire)
    }
}

#[async_trait]
impl Supervisor for AppSupervisor {
    fn current_mode(&self) -> Option<String> {
        Some("websockets".into())
    }

    fn set_clients_present(&self, present: bool) {
        self.clients_present.store(present, Ordering::Release);
    }

    fn pending_announcements(&self) -> Vec<(String, Json)> {
        Vec::new()
    }
}

/// No-op [`Clipboard`] for applications that do not bridge a desktop clipboard.
pub struct NoopClipboard;

#[async_trait]
impl Clipboard for NoopClipboard {
    async fn set_binary_enabled(&self, _enabled: bool) {}
}

/// No-op [`Webcam`] for applications that handle webcams outside Selkies' V4L2 sink.
pub struct NoopWebcam;

#[async_trait]
impl Webcam for NoopWebcam {
    fn uplink_allowed(&self, _is_viewer: bool, _collaborator: bool) -> bool {
        false
    }

    async fn push(&self, _page: &str, _message: Bytes) -> Option<bool> {
        None
    }

    async fn demand_sync(&self, _port: Arc<dyn DemandTransport>) {}

    fn demand_detach(&self, _port: &Arc<dyn DemandTransport>) {}
}

/// Embedded [`Stats`] adapter backed by Selkies' [`crate::ws::wiring::MonitorStats`].
///
/// Drives periodic `stream_stats` ticks (video bitrate, encode/pipeline/capture-to-sent ms,
/// RTT, and host CPU/RAM/GPU figures) whenever a connected page opens the stats sidebar or
/// stats overlay, and stays idle when nobody is watching.
pub struct AppStats {
    inner: crate::ws::wiring::MonitorStats,
}

impl AppStats {
    /// Stats sampled while a page watches them, idle until then.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: crate::ws::wiring::MonitorStats::default(),
        })
    }
}

#[async_trait]
impl Stats for AppStats {
    fn start_monitor(
        &self,
        watched: Arc<dyn Fn() -> bool + Send + Sync>,
        on_tick: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.inner.start_monitor(watched, on_tick);
    }

    async fn stop_monitor(&self) {
        self.inner.stop_monitor().await;
    }

    async fn rush(&self) {
        self.inner.rush().await;
    }

    fn host_stats(&self) -> Map<String, Json> {
        self.inner.host_stats()
    }
}

/// No-op [`Input`] for applications that transport input over a dedicated protocol.
pub struct NoopInput;

#[async_trait]
impl Input for NoopInput {
    async fn on_message(&self, _message: &str, _display_id: &str, _conn_id: ClientId) {}
    async fn release_held_input(&self) {}
    async fn release_gamepads_for_conn(&self, _conn_id: ClientId) {}
    async fn release_gamepad_slots_for_conn(&self, _conn_id: ClientId, _lost: &[u32]) {}
    fn release_midi_for_conn(&self, _conn_id: ClientId) {}
    fn withdraw_windows(&self, _conn_id: ClientId) {}
    async fn apply_client_keyboard_layout(&self, _layout: &str) {}
    fn apply_client_color_scheme(&self, _scheme: &str) {}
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
        true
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
        0
    }
    fn apps_available(&self) -> bool {
        false
    }
}

/// Axum WebSocket upgrade handler for an embedding application that mounts
/// [`crate::ws::WsService`] on its own router, with none of this server's HTTP gate in front.
///
/// The application authenticates each request before it reaches the handler, and may leave a
/// [`crate::http::auth::Principal`] of its own in the request's extensions; where it left none,
/// who the handshake is follows from the service's token policy ([`crate::http::auth::Principal`]'s
/// `of_embedding`): the operator where there is none, and the role its token names where there
/// is one.
pub async fn app_websocket_handler(
    state: axum::extract::State<Arc<crate::ws::WsService>>,
    mut parts: http::request::Parts,
    upgrade: Result<crate::ws::upgrade::WebSocketUpgrade, crate::ws::upgrade::UpgradeRejection>,
) -> axum::response::Response {
    if parts
        .extensions
        .get::<crate::http::auth::Principal>()
        .is_none()
    {
        let principal = crate::http::auth::Principal::of_embedding(state.0.deps.tokens.is_secure());
        parts.extensions.insert(principal);
    }
    crate::ws::websocket_handler(state, parts, upgrade).await
}

#[cfg(test)]
mod tests {
    use pixelflux::encoders::Codec;

    use super::*;

    fn software_host() -> Arc<AppCaptureHost> {
        let host = AppCaptureHost::new(false);
        host.start(CaptureSettings {
            width: 64,
            height: 64,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        })
        .expect("started");
        host
    }

    #[test]
    fn a_pushed_frame_reaches_every_subscriber_and_a_stopped_host_takes_none() {
        let host = software_host();
        let mut rx = host.subscribe();
        let frame = vec![128u8; 64 * 64 * 4];
        assert!(host.push_host(&frame, 64 * 4, 64, 64, true, Damage::Area(1.0)));
        let batch = rx.try_recv().expect("a batch");
        assert!(!batch.frames.is_empty());
        host.stop().expect("stopped");
        assert!(!host.push_host(&frame, 64 * 4, 64, 64, true, Damage::Area(1.0)));
        assert!(rx.try_recv().is_err(), "a stopped host sends nothing");
    }

    #[test]
    fn what_the_host_runs_on_comes_from_its_pipeline() {
        let host = software_host();
        let frame = vec![0u8; 64 * 64 * 4];
        host.push_host(&frame, 64 * 4, 64, 64, true, Damage::Area(1.0));
        let info = host.stream_info().expect("a stream").info;
        assert_eq!(info.backend, "app");
        assert_eq!(info.capture, "host");
        assert!(!info.zero_copy);
        assert!(!info.hardware);
        assert_eq!((info.width, info.height), (64, 64));
    }

    #[test]
    fn a_restart_with_the_control_planes_size_keeps_the_pushed_size() {
        let host = software_host();
        let frame = vec![0u8; 96 * 80 * 4];
        host.push_host(&frame, 96 * 4, 96, 80, true, Damage::Area(1.0));
        host.start(CaptureSettings {
            width: 640,
            height: 480,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        })
        .expect("restarted");
        assert_eq!(host.dimensions(), Some((96, 80)));
    }

    #[tokio::test]
    async fn pushed_audio_runs_on_one_clock_and_a_stop_marks_the_pause() {
        let audio = PushAudioHost::new(AudioCaptureSettings {
            sample_rate: 48_000,
            channels: 2,
            frame_duration_ms: 20.0,
            use_silence_gate: false,
            ..Default::default()
        })
        .expect("an encoder");
        let mut rx = audio.subscribe();
        let tone: Vec<i16> = (0..960 * 2 * 2)
            .map(|i| if i % 40 < 20 { 8000 } else { -8000 })
            .collect();
        audio.push_i16(&tone);
        let first = rx.try_recv().expect("a first frame");
        let second = rx.try_recv().expect("a second frame");
        assert_eq!((first.rtp_pts, second.rtp_pts), (0, 960));
        assert_eq!((first.pts, second.pts), (0, 960));
        audio.stop().await;
        let mark = rx.try_recv().expect("the pause mark");
        assert_eq!(&mark.data[..], &[0x01, 0x80]);
        assert_eq!(mark.rtp_pts, 1920);
        audio.push_i16(&tone);
        assert!(rx.try_recv().is_err(), "a stopped host sends nothing");
    }

    #[test]
    fn a_secure_table_knows_only_what_was_provisioned() {
        let open = DynamicTokens::open();
        assert!(!open.is_secure());
        let secure = DynamicTokens::secure();
        assert!(secure.is_secure());
        secure.insert(
            "abc".into(),
            TokenEntry {
                role: "controller".into(),
                slot: Json::Null,
            },
        );
        assert_eq!(
            secure.lookup("abc").map(|e| e.role),
            Some("controller".into())
        );
        assert!(secure.lookup("abx").is_none());
        secure.remove("abc");
        assert!(secure.lookup("abc").is_none());
    }

    #[test]
    fn the_control_plane_never_waits_on_a_frame() {
        let host = software_host();
        let frame = vec![0u8; 64 * 64 * 4];
        host.push_host(&frame, 64 * 4, 64, 64, true, Damage::Area(1.0));
        let _encoding = host.pipeline.lock();
        host.request_idr_frame();
        host.acknowledge_reference(1, true);
        host.invalidate_reference(2, false);
        host.update_video_bitrate(4000).expect("queued");
        host.update_capture_region(0, 0, 128, 96).expect("queued");
        host.start(CaptureSettings::default()).expect("queued");
        assert_eq!(host.dimensions(), Some((64, 64)));
        assert!(host.stream_info().is_some());
        assert_eq!(host.active_codec().as_deref(), Some("h264"));
    }

    fn audio_host(gate: bool, red_distance: i32) -> Arc<PushAudioHost> {
        PushAudioHost::new(AudioCaptureSettings {
            sample_rate: 48_000,
            channels: 2,
            frame_duration_ms: 20.0,
            use_silence_gate: gate,
            red_distance,
            ..Default::default()
        })
        .expect("an encoder")
    }

    fn tone(frames: usize) -> Vec<i16> {
        (0..960 * 2 * frames)
            .map(|i| if i % 40 < 20 { 8000 } else { -8000 })
            .collect()
    }

    #[test]
    fn a_gated_silence_advances_the_rtp_clock_by_its_length() {
        let audio = audio_host(true, 0);
        let mut rx = audio.subscribe();
        audio.push_i16(&tone(1));
        audio.push_i16(&vec![0; 960 * 2 * 3]);
        audio.push_i16(&tone(1));
        let stamps: Vec<u64> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|p| p.data.len() > 2)
            .map(|p| p.rtp_pts)
            .collect();
        assert_eq!(stamps.first(), Some(&0));
        assert_eq!(stamps.last(), Some(&(4 * 960)));
    }

    #[tokio::test]
    async fn a_restart_re_anchors_the_rtp_clock_past_the_pause() {
        let audio = audio_host(false, 0);
        let mut rx = audio.subscribe();
        audio.push_i16(&tone(1));
        let before = rx.try_recv().expect("a frame").rtp_pts;
        audio.stop().await;
        while rx.try_recv().is_ok() {}
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        audio.start().await;
        audio.push_i16(&tone(1));
        let after = rx.try_recv().expect("a frame").rtp_pts;
        assert!(after >= before + 4_800, "{before} then {after}");
    }

    #[test]
    fn redundancy_follows_what_the_pages_decode() {
        let audio = audio_host(false, 2);
        let mut rx = audio.subscribe();
        let mut blocks = |audio: &PushAudioHost| {
            audio.push_i16(&tone(2));
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|p| p.data[1] & 0x7f)
                .collect::<Vec<u8>>()
        };
        assert_eq!(blocks(&audio), vec![0, 0], "no page, plain Opus");
        audio.client_joined(1);
        audio.client_decodes(
            1,
            AudioDecodes {
                red: true,
                pcm: false,
            },
        );
        assert_eq!(blocks(&audio), vec![0, 1], "a page that decodes RED");
        audio.client_joined(2);
        audio.client_decodes(2, AudioDecodes::default());
        assert_eq!(
            blocks(&audio),
            vec![0, 0],
            "a plain page holds the stream plain"
        );
    }
}
