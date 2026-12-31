/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
  ▘    ▜ ▐▘▜
▛▌▌▚▘█▌▐ ▜▘▐ ▌▌▚▘
▙▌▌▞▖▙▖▐▖▐ ▐▖▙▌▞▖
▌
*/

//! # pixelflux
//!
//! A high-performance screen capture and encoding pipeline: a Rust library, and with the
//! `python` feature the `pixelflux` Python extension module built on it (`python`). It
//! supports two independent backends — **X11** (XShm + XFixes) and **Wayland**
//! (a headless [Smithay](https://github.com/Smithay/smithay) compositor) — and a shared
//! encoding layer that dispatches to software (striped JPEG, H.264 through the build's
//! software encoder — libx264 with the `gpl` feature, OpenH264 without — and the other
//! codecs through the software encoders the build links: x265 or kvazaar, libvpx, SVT-AV1) or
//! hardware (NVENC, VA-API, Media Foundation) encoders based on the available GPU and operator settings.
//!
//! ## Crate structure
//!
//! | Module | Purpose |
//! |--------|---------|
//! | [`encoders`] | Encoder backends: software H.264 (libx264 or OpenH264) / JPEG, NVENC, VA-API, Media Foundation, watermark overlay |
//! | [`wayland`] | Headless Smithay compositor, cursor rendering |
//! | [`x11`] | X11/XShm capture loop, XFixes out-of-band cursor monitor, and stripe dispatch |
//! | [`pipeline`] | Frame-processing policy shared by both backends (send/QP/keyframe decisions) |
//! | [`recording_sink`] | Unix-socket H.264 fan-out for external recording |
//! | [`recorder`] | Built-in MP4 recorder (fMP4 muxer + API/env/REST control surfaces) |
//! | [`sink`] | What a capture hands its consumer, and the traits a consumer implements to receive it |
//! | [`still`] | Lossless tiles of a still screen beside a 4:2:0 stream, and where they went stale |
//! | `python` | The Python bridge, with the `python` feature: the classes and functions `import pixelflux` sees |
//! | [`computer_use`] | AI-agent desktop control (screenshots, input injection, the recorder's commands) |
//! | [`nvgpufilter`] | Multi-GPU NVENC device filtering via ioctl |
//! | [`vnc`] | A remote framebuffer captured over VNC in place of a local screen |
//! | [`webcam`] | Virtual camera: client webcam uplink decoded into a V4L2 device (interposer ring, v4l2loopback, PipeWire node) |
//! | [`midi`] | Virtual MIDI inputs: the client's MIDI devices played into a PipeWire node and an ALSA sequencer port |
//!
//! ## Data flow
//!
//! ```text
//! Consumer  ──►  CaptureSettings  ──►  X11 / Wayland backend
//!                                         │
//!                                    frame pixels
//!                                         │
//!                                    ┌────┴────┐
//!                                    │ Encoder │  (NVENC / VAAPI / x264 or OpenH264 / JPEG)
//!                                    └────┬────┘
//!                                         │
//!                                   EncodedStripe(s)
//!                                         │
//!                                    FrameSink (a Rust consumer, or the Python callback)
//! ```

#![allow(dead_code)]

use std::thread;
use std::time::Duration;

/// Capture-agnostic push-frame encoding pipeline for applications embedding `pixelflux`.
#[cfg(target_os = "linux")]
pub mod app_pipeline;
#[cfg(target_os = "linux")]
pub use app_pipeline::AppPipeline;
/// The GPU surface an application's host frames are drawn into at the stream's size.
#[cfg(target_os = "linux")]
mod app_surface;
/// The handle a consumer captures a screen with, on either backend.
#[cfg(target_os = "linux")]
mod capture;
/// The handle of a capture that comes over the network: all of the capture where the platform has
/// no screen capture of its own.
#[cfg(not(target_os = "linux"))]
mod capture_remote;
/// The contract between a system's screen capture and the encoders.
pub mod capturer;
/// Y-X banded visible region masks for transparent click-through seamless mode.
pub mod chop;
/// The clock frames are stamped with.
pub mod clock;
/// Encoder backends and the codec identities, wire framing, and rate-control policy they share.
pub mod encoders;
/// The one error type the public API returns.
pub mod error;
pub use error::Error;
/// The crate version compiled in, for a host that names the pixelflux it links.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The debug switch behind every backend's tagged line.
pub mod log;
/// The Python bridge: the classes and functions the `pixelflux` extension module exports.
#[cfg(feature = "python")]
mod python;

/// The Anthropic Computer Use actions for AI agent desktop control.
pub mod computer_use;
/// The dead keys that spell accented letters on a layout without a key for them.
pub mod dead_keys;
/// The rectangles damage is measured in.
pub mod geometry;
/// Per-block stillness and cleanliness of a region, for refining blocks while others move.
pub mod ledger;
/// When a capture is due a frame, shared by the X11 and Wayland backends.
pub mod pace;
/// Built-in MP4 recorder: independent capture-to-file with API/env/REST control.
pub mod recorder;
/// Unix-socket H.264 recording fan-out for external capture tools.
#[cfg(target_os = "linux")]
pub mod recording_sink;
/// Which GPU renders and encodes.
#[cfg_attr(windows, path = "windows/render_node.rs")]
mod render_node;
/// What each capture streams and how it got there, as values a caller reads.
pub mod report;
/// Per-display visual change counter and quiet-settling wait shared by Wayland and X11.
pub mod screen_change;
/// Reads of a client's shared memory from every thread of an encode.
#[cfg(target_os = "linux")]
mod shm_reads;
/// What a capture hands its consumer, and the traits a consumer implements to receive it.
pub mod sink;
/// The exact pixels of a still screen, laid over a 4:2:0 video stream.
pub mod still;
/// What a consumer reads of a running capture.
mod stream_info;
/// Kernel uinput devices, the first rung of host-capture input injection.
#[cfg(target_os = "linux")]
pub mod uinput;
/// A remote framebuffer captured over VNC (RFB).
pub mod vnc;
/// Headless Wayland compositor and cursor rendering.
#[cfg(target_os = "linux")]
pub mod wayland;
/// Windows desktop capture: Windows.Graphics.Capture frames as D3D11 textures, which NVENC encodes
/// in place.
#[cfg(windows)]
pub mod windows;
/// The window policy interface a window manager implements for the compositor.
pub mod wm;

#[cfg(all(test, target_os = "linux"))]
mod cleanup_bench;
/// Screen content the benchmarks and the cleanup measurements draw.
#[doc(hidden)]
pub mod fixtures;
/// Multi-GPU NVENC device filtering via kernel ioctl.
#[cfg(target_os = "linux")]
pub mod nvgpufilter;
/// Frame-processing policy shared by the X11 and Wayland backends.
pub mod pipeline;
/// Run-time libpipewire binding and SPA pod encoding shared by the webcam sink, host capture, and
/// the MIDI inputs.
#[cfg(target_os = "linux")]
pub mod pipewire;
/// The session's runtime directory, or this user's own where none is set.
#[cfg_attr(windows, path = "windows/runtime_dir.rs")]
pub mod runtime_dir;
/// X11/XShm capture loop, stripe dispatch, and per-stripe change detection.
#[cfg(target_os = "linux")]
pub mod x11;

pub mod webcam;

/// The client's MIDI devices as MIDI inputs of the session.
pub mod midi;

#[cfg(all(target_os = "linux", feature = "computer-use-server"))]
pub use capture::start_computer_use;
#[cfg(target_os = "linux")]
pub use capture::{
    ScreenCapture, recording_status, screenshot_png, shutdown, start_recording,
    start_recording_screens, stop_recording,
};
#[cfg(not(any(target_os = "linux", windows)))]
pub use capture_remote::{ScreenCapture, shutdown};
pub use encoders::nvenc;
pub use encoders::software::StripeState;
pub use render_node::{hardware_encoders, render_node_name, render_node_path};
pub use stream_info::{StreamInfo, StreamStats};
#[cfg(target_os = "linux")]
pub use wayland::compositor::{
    Compositor, OutputDesc, ThreadCommand, WaylandGpuProbe, WindowDesc, XWAYLAND_VAR, desktop_mode,
    desktop_view, ensure_compositor, ensure_wayland_display, install_window_policy,
    probe_wayland_gpu, running_compositor, shown_apart, start_xwayland, wayland_display_name,
    window_request,
};

#[cfg(windows)]
pub use crate::windows::{
    Display, OutputDesc, ScreenCapture, displays, recording_status, screenshot_png, shutdown,
    start_recording, start_recording_screens, stop_recording,
};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

use encoders::{Codec, FrameEncoder};

fn get_process_rss_bytes() -> usize {
    if let Ok(contents) = std::fs::read_to_string("/proc/self/statm")
        && let Some(rss_pages) = contents.split_whitespace().nth(1)
        && let Ok(pages) = rss_pages.parse::<usize>()
    {
        return pages * 4096;
    }
    0
}

/// Blocks actually allocated, not apparent size, so a sparse file is not reported as
/// memory the process took. Feeds the debug log line only.
#[cfg(target_os = "linux")]
fn shm_usage_in(dir: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total_size = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                total_size += metadata.blocks() * 512;
            }
        }
    }
    total_size
}

#[cfg(target_os = "linux")]
fn get_shm_usage_bytes() -> u64 {
    shm_usage_in("/dev/shm")
}

/// The last frame a software session coded: what the next, of a screen that goes on changing, may
/// be taken to cost.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CodedFrame {
    pub frame_id: u16,
    pub bytes: usize,
    /// Seconds its encode took.
    pub took: f64,
    /// How many frames after it are captured already, coded or still to be.
    pub ahead: usize,
}

/// What a consumer answers before a screen is read for a frame of a software session: whether a
/// frame like the last would find room on its path once coded. The capture waits where it would
/// not, no longer than `FRAME_ROOM_WAIT`, and then reads the screen as it is: a frame coded for a
/// path that has no room is left out, and a run of those as long as the encoder's references ends
/// in a key frame, larger than any of them.
#[derive(Clone, Default)]
pub struct FrameRoom(Option<std::sync::Arc<AskFrame>>);

type AskFrame = dyn Fn(CodedFrame) -> bool + Send + Sync;

/// The longest a capture waits for a path to have room for its next frame, should no word come: past
/// the second or so a consumer that fell behind is sent nothing, since a frame coded meanwhile is
/// left out for certain, and past what one at its coarsest takes to cross 2 Mbit/s.
pub(crate) const FRAME_ROOM_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// [`CodedFrame`] as the thread that encodes leaves it to the one that captures; `None` where the
/// session's frames do not wait for room: hardware's, and those a recorder takes too.
#[derive(Default)]
pub(crate) struct LastCoded(std::sync::Mutex<Option<CodedFrame>>);

impl LastCoded {
    /// A frame whose encode took `took_ns`; one that came to nothing leaves the last as it was.
    pub(crate) fn note(&self, stripes: &[encoders::software::EncodedStripe], took_ns: i64) {
        let Some(first) = stripes.first() else {
            return;
        };
        *self.0.lock().unwrap() = Some(CodedFrame {
            frame_id: first.frame_id as u16,
            bytes: stripes.iter().map(|s| s.data.len()).sum(),
            took: took_ns as f64 / 1e9,
            ahead: 0,
        });
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// The last frame coded, `ahead` more being captured. The two are read, and written, under the
    /// pool's lock: a frame done between them would be counted ahead of itself.
    pub(crate) fn get(&self, ahead: usize) -> Option<CodedFrame> {
        self.0
            .lock()
            .unwrap()
            .map(|last| CodedFrame { ahead, ..last })
    }
}

impl FrameRoom {
    /// `ask` runs on the thread that captures, again and again while a frame waits, and must not
    /// block.
    pub fn new(ask: impl Fn(CodedFrame) -> bool + Send + Sync + 'static) -> Self {
        Self(Some(std::sync::Arc::new(ask)))
    }

    /// Whether a frame like `last` may be captured now.
    pub fn takes(&self, last: CodedFrame) -> bool {
        self.0.as_ref().is_none_or(|ask| ask(last))
    }
}

/// Who is asked says nothing of the stream, so settings that differ in it alone are the same.
impl PartialEq for FrameRoom {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for FrameRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "asked" } else { "always" })
    }
}

/// What a consumer answers before a frame of a still screen's cleanup through the rate control is
/// coded: whether its path has room for one of so many bytes. The cleanup waits where there is
/// none, neither coding nor counting the frame, where a consumer that left the coded frame out
/// instead would soon have none left the encoder can predict from, and take a key frame that
/// throws the refined picture away. A frame that changed is coded at once, whatever the answer.
#[derive(Clone, Default)]
pub struct CleanupRoom(Option<std::sync::Arc<dyn Fn(usize) -> bool + Send + Sync>>);

impl CleanupRoom {
    /// `ask` runs on the thread that encodes, once a frame while a cleanup is due or running, and
    /// must not block.
    pub fn new(ask: impl Fn(usize) -> bool + Send + Sync + 'static) -> Self {
        Self(Some(std::sync::Arc::new(ask)))
    }

    /// Whether a cleanup frame of `bytes` may be coded now.
    pub fn takes(&self, bytes: usize) -> bool {
        self.0.as_ref().is_none_or(|ask| ask(bytes))
    }
}

/// Who is asked says nothing of the stream, so settings that differ in it alone are the same.
impl PartialEq for CleanupRoom {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for CleanupRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "asked" } else { "always" })
    }
}

/// The full set of capture + encode parameters a consumer hands the backend.
///
/// A single value configures a capture session end to end: which display and backend, capture
/// geometry and frame rate, the codec (striped JPEG or a full-frame video codec), the video
/// quality and rate-control knobs, cursor and watermark options, the encode-device selection,
/// and the optional recording socket. It derives `PartialEq` so the backend can detect when a
/// live setting actually changed, and `Clone` so each capture pipeline can own its own copy. `Default` is the library's own baseline; the
/// Python `CaptureSettings` class carries the defaults selkies sessions start from.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureSettings {
    /// Wayland display key this capture binds to (0 = primary output), or on Windows the monitor
    /// `ScreenCapture::list_outputs` numbers so (0 = primary); ignored on X11.
    pub display_id: u32,
    /// Backend choice: `Some(true)` or `Some(false)` force Wayland or X11; `None` follows
    /// `WAYLAND_DISPLAY` (`wants_wayland`).
    pub use_wayland: Option<bool>,
    /// Compositor render node (Wayland): an explicit path wins; empty with `auto_gpu` set lets
    /// the library pick one; empty without falls back to the encoder node.
    pub render_node_path: String,
    /// The encoder's render node by path, where the consumer names one beside
    /// `encode_node_index`; the Wayland backend takes it as the fallback render node.
    pub encode_node_path: String,
    /// Auto-GPU request: empty for off, `true` for the first GPU, any other token for the
    /// first GPU whose kernel identity matches (vendor name, driver name, DT prefix, PCI id).
    pub auto_gpu: String,
    /// Compositor cursor-theme size in pixels; `<= 0` keeps the theme default (24).
    pub cursor_size: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub capture_x: i32,
    pub capture_y: i32,
    /// The rate frames are captured and encoded at.
    pub target_fps: f64,
    /// The display's own refresh where it is faster than the stream (`target_fps`), 0 for the
    /// stream's own rate ([`Self::display_rate`]): a consumer that decodes fewer frames than the
    /// display shows thins the stream, and the applications on the display keep drawing at its
    /// refresh rather than slowing to the stream's.
    pub display_fps: f64,
    pub jpeg_quality: i32,
    pub paint_over_jpeg_quality: i32,
    pub use_paint_over_quality: bool,
    /// Still frames before a cleanup, counted at `TRIGGER_FPS` (`paint_over_trigger`).
    pub paint_over_trigger_frames: u32,
    pub damage_block_threshold: u32,
    pub damage_block_duration: u32,
    pub codec: Codec,
    pub video_crf: i32,
    pub video_paintover_crf: i32,
    pub video_paintover_burst_frames: i32,
    pub video_fullcolor: bool,
    /// Bits per sample asked of the encoder, 8 or 10; a session that cannot carry 10 stays at
    /// 8 (`encoders::session_bit_depth` says which it runs).
    pub video_bit_depth: i32,
    pub video_streaming_mode: bool,
    pub capture_cursor: bool,
    /// Longest cursor edge the out-of-band cursor callback delivers; larger images are
    /// downscaled (`<= 0` = uncapped). Compositing via `capture_cursor` is unaffected.
    pub cursor_size_cap: i32,
    pub watermark_path: String,
    pub watermark_location_enum: i32,
    pub encode_node_index: i32,
    pub use_cpu: bool,
    /// Whether a software session threads within a frame (`session::encode_threads`); off,
    /// each software encoder codes and converts on one thread, and JPEG its stripes one after
    /// another.
    pub cpu_encode_threading: bool,
    pub debug_logging: bool,
    pub auto_adjust_screen_capture_size: bool,
    pub recording_socket: String,
    /// Wayland display of an EXTERNAL compositor to capture (host-capture mode);
    /// empty composites own clients as usual.
    pub wayland_host_display: String,
    /// When true, encoders emit the raw payload without the per-stripe header byte block;
    /// stripe metadata is then carried only on the frame attributes.
    pub omit_stripe_headers: bool,
    /// The consumer acknowledges, from the first frame on, the frames every client holds or was
    /// sent (`acknowledge_reference`); the selkies server sets this on every capture. Read when
    /// an NVENC or VA-API session opens: an anchor then predicts from a frame every client was
    /// sent, and where a session keeps two the newest every client holds stays pinned beside the
    /// one the schedule marks. Where its device and buffer admit anchors (`nvenc::anchor_count`),
    /// NVENC keeps two for H.265, two for AV1 only when this is set (one otherwise), and one for
    /// H.264; VA-API H.264 and H.265 keep them on radeonsi only (`keeps_anchors`), one and two.
    /// Every session also acts on each acknowledgement it is handed, set or not; of those that
    /// never read this, libvpx, VA-API VP8, and SVT-AV1 at a constant rate pin the anchor buffer
    /// holding the newest frame every client holds (`ReferenceSlots::acknowledge`), and OpenH264
    /// (builds without the `gpl` feature) confirms the long-term reference it marked. x264 keeps
    /// none.
    pub acknowledge_references: bool,
    /// The most frames an H.264 or H.265 stream keeps for reference (its decoded picture
    /// buffer), 0 for as many as the level admits up to `REFERENCE_FRAMES`: a decoder that holds
    /// its whole buffer before it shows a picture (GStreamer's hardware decoders in WebKitGTK and
    /// WPE) shows each that many frames later.
    pub video_reference_frames: u32,
    pub video_cbr_mode: bool,
    /// Whether a constant-rate video stream runs desktop still-screen cleanup
    /// (`pipeline::cleanup_due`: convergence bursts, band sweeps, reconstruction readbacks, and
    /// per-frame cleanup caps) even when `use_paint_over_quality` is `false`. True by default for
    /// desktop sessions; continuous-motion applications (such as games) may set this `false` and
    /// pair it with `keyframe_interval_s` for light periodic IDR cleanup instead.
    pub video_cbr_cleanup: bool,
    /// Request spatial adaptive quantization where the encoder exposes it (NVENC, x264, and
    /// OpenH264).
    ///
    /// Off by default to preserve desktop text PSNR; continuous-motion 3D scenes benefit from
    /// smoother gradients and reduced shadow banding. Encoders whose APIs do not expose a spatial
    /// AQ toggle (VA-API, V4L2 M2M, Tegra, Media Foundation, x265, kvazaar, SVT-AV1, and libvpx,
    /// which already selects cyclic-refresh AQ under CBR) ignore this flag.
    pub video_spatial_aq: bool,
    pub video_bitrate_kbps: i32,
    /// VBV size as a multiple of one frame's bit budget (bitrate/framerate), so it rescales with
    /// live bitrate/fps changes. Under CBR, `<= 0` selects the policy default: 1.5 on an
    /// infinite GOP, 3 when scheduled keyframes are enabled; software x264 takes 8
    /// (`encoders::software::CBR_VBV_FRAMES`), and software x265 a thirtieth of a second where
    /// the rate leaves a frame room. Under CRF, a positive value caps
    /// the session at a peak of `video_bitrate_kbps` with this buffer, which a live bitrate
    /// change moves without a key frame (`encoders::CAPPED_VBV_FRAMES`), and `<= 0` leaves it
    /// uncapped. Whether a session is capped is fixed when it opens.
    pub video_vbv_multiplier: f64,
    /// The rate the path a stream crosses carries, as its transport measures it, which a still
    /// screen's constant-rate cleanup may run at (`pipeline::cleanup_rate`); 0 where none was
    /// said, which keeps the cleanup to the session's rate. Live, through `update_link_rate`.
    pub video_link_kbps: i32,
    /// Whether the path has room for one more frame of a still screen's constant-rate cleanup
    /// (`CleanupRoom`), asked before each is coded; room always by default.
    pub cleanup_room: CleanupRoom,
    /// Who says whether a frame of a software session finds room (`FrameRoom`), asked before the
    /// screen is read for it; room always by default.
    pub frame_room: FrameRoom,
    /// Whether a video session whose chroma is subsampled hands its consumer the exact pixels of
    /// a still screen as well (`FrameSink::still`, the `still` module). Only a capture told every
    /// change its source made sends them: every Wayland one, whose zero-copy session reads the
    /// still frame back once, and the X11 shared framebuffer's; XDamage misses directly rendered
    /// GL, which would leave a tile standing over a change.
    pub still_lossless: bool,
    /// Maximum combined PNG size of one lossless refresh in MiB, clamped to 1 through 8.
    pub still_max_mib: u8,
    /// Seconds between scheduled recovery keyframes; `<= 0` keeps the GOP infinite
    /// (IDRs only on demand: client join / reset, recorder connect).
    pub keyframe_interval_s: f64,
    /// Rate-controlled (CBR) QP clamp: `video_max_qp` bounds the quality FLOOR (screen text stays
    /// legible under motion at the cost of overshooting impossible targets), `video_min_qp` bounds
    /// bit WASTE on easy content. 0 keeps the encoder's own default, which for the software
    /// H.264 session is the paint-over quality while the screen moves and none while a still
    /// screen is cleaned up (`encoders::software::encode_cpu`); CRF/CQP modes pin their QP
    /// directly and ignore these.
    pub video_min_qp: i32,
    pub video_max_qp: i32,
    /// The VNC server whose picture is streamed in place of a local screen (`vnc`):
    /// `tcp://host:port`, or `ws://host:port/path` behind a WebSocket bridge, `wss://` for one
    /// over TLS in a build with the `tls` feature. Empty, the default, captures the display and backend the other settings name. With it set those are
    /// left unread, the capture's position, size, and scale among them: the stream is the
    /// server's framebuffer at its own size.
    pub vnc_url: String,
    /// The password for a VNC server that asks for one, empty for none.
    pub vnc_password: vnc::Password,
    /// The user name for a VNC server that asks for one beside the password, which it is given
    /// over TLS alone: with one set, nothing but an encrypted connection is taken.
    pub vnc_username: String,
    /// The SHA-256 fingerprint of the one certificate a VNC server may show, whoever issued it;
    /// nothing is then sent to a server that does not encrypt with it. `trusted` asks for the same
    /// encryption with a certificate for the host that leads to a root the system trusts; empty,
    /// such a one is taken where the server offers it.
    pub vnc_certificate: String,
    /// Give a VNC server that does not encrypt the user name and the password by a login that hides
    /// them, but not from whoever answers in the server's place, nor, where it is MS-Logon II, from
    /// whoever reads the connection. A certificate asked for, or an earlier session that was
    /// encrypted, still refuses such a server.
    pub vnc_weak_login: bool,
}

/// The per-frame decision/quality knobs every encoder re-reads from the settings on each
/// tick, so they retune a running capture: x264, x265, and libvpx reconfigure, NVENC and
/// VA-API retarget their constant quantizer, kvazaar and SVT-AV1 re-open, JPEG is stateless.
/// A changed reference depth (`video_reference_frames`) re-opens an x264 session, on a key
/// frame, and a deeper one a VA-API session of H.264 or H.265; NVENC keeps the depth it opened
/// with. Applied on the thread that owns the settings copy. Structural switches (encoder, chroma,
/// RC mode, device) still need a capture restart.
#[derive(Clone, Copy, Debug)]
pub struct LiveTunables {
    pub jpeg_quality: i32,
    pub paint_over_jpeg_quality: i32,
    pub use_paint_over_quality: bool,
    pub video_cbr_cleanup: bool,
    pub paint_over_trigger_frames: u32,
    pub video_crf: i32,
    pub video_paintover_crf: i32,
    pub video_paintover_burst_frames: i32,
    pub video_streaming_mode: bool,
    pub keyframe_interval_s: f64,
    pub capture_cursor: bool,
    pub cursor_size_cap: i32,
    pub video_reference_frames: u32,
}

impl LiveTunables {
    /// Snapshot the live-tunable subset out of a full settings value.
    pub fn from_settings(s: &CaptureSettings) -> Self {
        Self {
            jpeg_quality: s.jpeg_quality,
            paint_over_jpeg_quality: s.paint_over_jpeg_quality,
            use_paint_over_quality: s.use_paint_over_quality,
            video_cbr_cleanup: s.video_cbr_cleanup,
            paint_over_trigger_frames: s.paint_over_trigger_frames,
            video_crf: s.video_crf,
            video_paintover_crf: s.video_paintover_crf,
            video_paintover_burst_frames: s.video_paintover_burst_frames,
            video_streaming_mode: s.video_streaming_mode,
            keyframe_interval_s: s.keyframe_interval_s,
            capture_cursor: s.capture_cursor,
            cursor_size_cap: s.cursor_size_cap,
            video_reference_frames: s.video_reference_frames,
        }
    }

    /// Write these live tunables back into a full settings value in place.
    pub fn apply_to(&self, s: &mut CaptureSettings) {
        s.jpeg_quality = self.jpeg_quality;
        s.paint_over_jpeg_quality = self.paint_over_jpeg_quality;
        s.use_paint_over_quality = self.use_paint_over_quality;
        s.video_cbr_cleanup = self.video_cbr_cleanup;
        s.paint_over_trigger_frames = self.paint_over_trigger_frames;
        s.video_crf = self.video_crf;
        s.video_paintover_crf = self.video_paintover_crf;
        s.video_paintover_burst_frames = self.video_paintover_burst_frames;
        s.video_streaming_mode = self.video_streaming_mode;
        s.keyframe_interval_s = self.keyframe_interval_s;
        s.cursor_size_cap = self.cursor_size_cap;
        s.capture_cursor = self.capture_cursor;
        s.video_reference_frames = self.video_reference_frames;
    }
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            display_id: 0,
            use_wayland: None,
            render_node_path: String::new(),
            encode_node_path: String::new(),
            auto_gpu: String::new(),
            cursor_size: -1,
            width: 1024,
            height: 768,
            scale: 1.0,
            capture_x: 0,
            capture_y: 0,
            target_fps: 60.0,
            display_fps: 0.0,
            jpeg_quality: 75,
            paint_over_jpeg_quality: 95,
            use_paint_over_quality: true,
            paint_over_trigger_frames: 15,
            damage_block_threshold: 10,
            damage_block_duration: 30,
            codec: Codec::Jpeg,
            video_crf: 25,
            video_paintover_crf: 18,
            video_paintover_burst_frames: 5,
            video_fullcolor: false,
            video_bit_depth: 8,
            video_streaming_mode: false,
            capture_cursor: false,
            cursor_size_cap: 128,
            watermark_path: String::new(),
            watermark_location_enum: 0,
            encode_node_index: -2,
            use_cpu: false,
            cpu_encode_threading: true,
            debug_logging: false,
            auto_adjust_screen_capture_size: false,
            recording_socket: String::new(),
            wayland_host_display: String::new(),
            omit_stripe_headers: false,
            acknowledge_references: false,
            video_reference_frames: 0,
            video_cbr_mode: false,
            video_cbr_cleanup: true,
            video_spatial_aq: false,
            video_bitrate_kbps: 4000,
            video_vbv_multiplier: 0.0,
            video_link_kbps: 0,
            cleanup_room: CleanupRoom::default(),
            frame_room: FrameRoom::default(),
            still_lossless: false,
            still_max_mib: crate::still::DEFAULT_MAX_MIB,
            keyframe_interval_s: 0.0,
            video_min_qp: 0,
            video_max_qp: 0,
            vnc_url: String::new(),
            vnc_password: vnc::Password::default(),
            vnc_username: String::new(),
            vnc_certificate: String::new(),
            vnc_weak_login: false,
        }
    }
}

/// The frame rate `paint_over_trigger_frames` is counted at.
const TRIGGER_FPS: f64 = 60.0;

impl CaptureSettings {
    /// The display's refresh: the rate a Wayland output's mode advertises and its clients'
    /// frame callbacks keep, and the X server's fake vblank. `display_fps` where it is faster
    /// than the stream, else the stream's own rate.
    pub fn display_rate(&self) -> f64 {
        self.target_fps.max(self.display_fps)
    }

    /// Whether this capture is told to send fewer frames than its display draws.
    pub fn thins_stream(&self) -> bool {
        self.display_fps > self.target_fps
    }

    /// Whether this capture goes through the Wayland backend: an explicit `use_wayland` wins
    /// (selkies forwards --wayland / SELKIES_WAYLAND there); left unset, capture goes through
    /// Wayland exactly when the session exposes a `WAYLAND_DISPLAY`.
    pub fn wants_wayland(&self) -> bool {
        if let Some(explicit) = self.use_wayland {
            return explicit;
        }
        std::env::var("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// Whether a still screen is cleaned up (`pipeline::cleanup_due`): a constant-rate video
    /// stream with `video_cbr_cleanup` enabled always, whose rate control alone stops short of a
    /// clean picture where the rate is low for the frame rate, to the paint-over quality
    /// (`video_paintover_crf`), the finest a still screen is refined to, as fast as its path
    /// carries; otherwise only with the paint-over on.
    pub fn cleans_up(&self) -> bool {
        self.use_paint_over_quality
            || (self.video_cbr_cleanup && self.video_cbr_mode && self.codec.is_video())
    }

    /// `paint_over_trigger_frames` at the session's frame rate: below `TRIGGER_FPS` the same
    /// time (2 frames of 15 at 8 fps), above it the same frames.
    pub fn paint_over_trigger(&self) -> u32 {
        let frames = self.paint_over_trigger_frames.max(1);
        let scaled = (f64::from(frames) * self.target_fps / TRIGGER_FPS).ceil();
        (scaled as u32).clamp(1, frames)
    }
}

#[cfg(test)]
mod display_rate_tests {
    use super::*;

    /// A rate near zero has the period of the slowest stream: its own fits in no `Duration`, and
    /// the compositor's thread ended on it.
    #[test]
    fn any_rate_has_a_period() {
        for fps in [1e-300, 1e-19, 0.5, 1.0] {
            assert_eq!(frame_period(fps), Duration::from_secs(1), "{fps}");
        }
        assert_eq!(frame_period(1e300), Duration::from_millis(1));
        for fps in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(frame_period(fps), frame_period(DEFAULT_FPS), "{fps}");
        }
    }

    /// The display runs at its own rate only where it is faster than the stream; a display rate
    /// that is unset, equal, or slower leaves the stream's rate as the display's and thins
    /// nothing.
    #[test]
    fn a_display_is_faster_than_its_stream_or_runs_at_its_rate() {
        let at = |target_fps, display_fps| CaptureSettings {
            target_fps,
            display_fps,
            ..CaptureSettings::default()
        };
        let thinned = at(20.0, 60.0);
        assert_eq!(thinned.display_rate(), 60.0);
        assert!(thinned.thins_stream());
        for settings in [at(60.0, 0.0), at(60.0, 60.0), at(60.0, 30.0)] {
            assert_eq!(settings.display_rate(), 60.0);
            assert!(!settings.thins_stream());
        }
    }

    #[test]
    fn cleans_up_follows_paint_over_and_cbr_cleanup_flags() {
        let base = CaptureSettings {
            codec: Codec::H264,
            video_cbr_mode: true,
            use_paint_over_quality: false,
            ..CaptureSettings::default()
        };
        assert!(base.video_cbr_cleanup);
        assert!(!base.video_spatial_aq);
        assert!(base.cleans_up());

        let no_cbr_cleanup = CaptureSettings {
            video_cbr_cleanup: false,
            ..base.clone()
        };
        assert!(!no_cbr_cleanup.cleans_up());

        let explicit_paint_over = CaptureSettings {
            use_paint_over_quality: true,
            ..no_cbr_cleanup.clone()
        };
        assert!(explicit_paint_over.cleans_up());

        let jpeg = CaptureSettings {
            codec: Codec::Jpeg,
            ..base.clone()
        };
        assert!(!jpeg.cleans_up());

        let mut target = base;
        LiveTunables::from_settings(&no_cbr_cleanup).apply_to(&mut target);
        assert!(!target.video_cbr_cleanup);
        assert!(!target.cleans_up());
    }
}

/// One sample of a pen on the seat's tablet, in the terms of Pointer Events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PenSample {
    /// Physical union-layout coordinates, as `inject_mouse_move` takes them.
    pub x: f64,
    pub y: f64,
    /// 0 to 1.
    pub pressure: f64,
    /// Degrees from the vertical toward +x and +y, -90 to 90.
    pub tilt: (f64, f64),
    /// Degrees clockwise about the pen's axis, 0 to 359.
    pub twist: f64,
    /// The tip, or the eraser's end, touches.
    pub contact: bool,
    /// The eraser end is the one in range.
    pub eraser: bool,
    /// Barrel buttons down: bit 0 the first, bit 1 the second.
    pub barrel: u8,
    /// The pen left the tablet's range; the rest of the sample means nothing.
    pub out: bool,
    /// Which pen: each has tools of its own.
    pub pen: u64,
    /// The pen sends no more samples, as its `out` one: its tools are removed.
    pub gone: bool,
}

/// `memfd_create(2)` through the raw system call: glibc wraps it only from 2.27, and the wheels
/// hold to the glibc 2.17 manylinux floor. The descriptor, or -1 with `errno` set.
#[cfg(target_os = "linux")]
pub(crate) fn memfd_create(name: &std::ffi::CStr, flags: libc::c_uint) -> libc::c_int {
    unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), flags) as libc::c_int }
}

/// Upper bounds for consumer-supplied capture geometry: keeps a hostile or buggy setting from
/// turning into a multi-GB `vec![]` allocation that would abort the process. 16384 covers every
/// real display wall; the fps/scale bounds keep timing math finite and sane.
const MAX_CAPTURE_DIM: i32 = 16384;
const MAX_FPS: f64 = 1000.0;
/// A picture a second is the slowest stream: the period of a rate near zero fits in no `Duration`.
const MIN_FPS: f64 = 1.0;
const DEFAULT_FPS: f64 = 60.0;

/// The frame period for a target rate. Settings are sanitized at the API boundary; a rate
/// outside the sane range takes the default here so a non-finite one never reaches
/// `Duration::from_secs_f64`.
fn frame_period(fps: f64) -> Duration {
    let fps = if fps.is_finite() && fps > 0.0 {
        fps.clamp(MIN_FPS, MAX_FPS)
    } else {
        DEFAULT_FPS
    };
    Duration::from_secs_f64(1.0 / fps)
}

const MAX_SCALE: f64 = 8.0;
/// Compose the encoder half of the 1 s debug log line (backend, colorspace, rate control) for
/// whichever thread owns the encoders.
fn encoder_desc(
    settings: &CaptureSettings,
    video_encoder: Option<&FrameEncoder>,
    zero_copy: bool,
) -> String {
    if !settings.codec.is_video() {
        return format!("JPEG Q:{}", settings.jpeg_quality);
    }
    let copy_mode = if zero_copy { "ZeroCopy" } else { "Readback" };
    let backend = match video_encoder {
        Some(enc) if enc.is_hardware() => format!("{} ({})", enc.backend_name(), copy_mode),
        Some(enc) => format!("CPU {}", enc.backend_name()),
        None => format!("CPU {}", encoders::software_library(Codec::H264)),
    };
    let is_444 = encoders::session_fullcolor(video_encoder, settings);
    let cs_str = if is_444 { "CS_IN:I444" } else { "CS_IN:I420" };
    let range_str = if encoders::session_full_range(video_encoder, settings) {
        "FR"
    } else {
        "LR"
    };
    format!(
        "{} ({}) {} {} {}",
        settings.codec.display(),
        backend,
        cs_str,
        range_str,
        encoders::rate_desc(
            settings,
            video_encoder.and_then(FrameEncoder::fixed_rate_control),
            encoders::session_capped(video_encoder, settings)
        )
    )
}

/// One-shot "Stream settings active" line, printed by the thread that owns the encoders
/// once the selection is final (calloop for zero-copy, encode thread for readback, the
/// X11 zero-copy backends at their start), tagged for the backend that prints it.
pub(crate) fn log_stream_settings(
    tag: &str,
    settings: &CaptureSettings,
    n_stripes: usize,
    video_encoder: Option<&FrameEncoder>,
) {
    let backend = video_encoder.map(|enc| (enc.backend_name(), enc.is_hardware()));
    let fixed_rate = video_encoder.and_then(FrameEncoder::fixed_rate_control);
    let holds = video_encoder.map_or_else(
        || encoders::software::stripes_hold_quantizer(settings),
        FrameEncoder::holds_quantizer,
    );
    let fullcolor = encoders::session_fullcolor(video_encoder, settings);
    let full_range = encoders::session_full_range(video_encoder, settings);
    let capped = encoders::session_capped(video_encoder, settings);
    log_stream_settings_of(
        tag, settings, n_stripes, backend, fixed_rate, holds, capped, fullcolor, full_range,
    );
    report::bit_depth(encoders::session_bit_depth(video_encoder, settings));
    report::capped(capped);
}

/// The "Stream settings active" line for a backend named outright, `(name, hardware)`, where
/// the session is not a `FrameEncoder` (NvFBC's own NVENC session); `None` is the CPU path, `fixed_rate` is the backend's one rate control where it has one
/// (`FrameEncoder::fixed_rate_control`), `holds` says whether the session holds a cleanup at
/// the quantizer asked for (`FrameEncoder::holds_quantizer`), and `capped` whether a constant
/// quality runs under the peak of `video_bitrate_kbps` (`encoders::session_capped`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn log_stream_settings_of(
    tag: &str,
    settings: &CaptureSettings,
    n_stripes: usize,
    backend: Option<(&str, bool)>,
    fixed_rate: Option<&str>,
    holds: bool,
    capped: bool,
    fullcolor: bool,
    full_range: bool,
) {
    report::stream(settings, n_stripes, backend, fullcolor, full_range);
    println!(
        "{}",
        stream_settings_line(
            tag, settings, n_stripes, backend, fixed_rate, holds, capped, fullcolor, full_range
        )
    );
}

/// The text of the "Stream settings active" line, which says what the session applies rather
/// than what it was asked for (`encoders::rate_desc`, `encoders::paint_over_desc`).
#[allow(clippy::too_many_arguments)]
fn stream_settings_line(
    tag: &str,
    settings: &CaptureSettings,
    n_stripes: usize,
    backend: Option<(&str, bool)>,
    fixed_rate: Option<&str>,
    holds: bool,
    capped: bool,
    fullcolor: bool,
    full_range: bool,
) -> String {
    let mut log_msg = format!(
        "[{tag}] Stream settings active -> Res: {}x{} | FPS: {:.1} | Stripes: {}",
        settings.width, settings.height, settings.target_fps, n_stripes
    );

    if !settings.codec.is_video() {
        log_msg.push_str(&format!(
            " | Mode: JPEG | Quality: {}",
            settings.jpeg_quality
        ));
        if let Some(paint_over) = encoders::paint_over_desc(settings, fixed_rate, holds) {
            log_msg.push_str(&format!(" | {paint_over}"));
        }
    } else {
        let encoder_type = match backend {
            Some((name, _)) => name,
            None => encoders::software_library(Codec::H264),
        };
        log_msg.push_str(&format!(
            " | Mode: {} ({})",
            settings.codec.display(),
            encoder_type
        ));

        if settings.video_streaming_mode {
            log_msg.push_str(" Streaming");
        }

        log_msg.push_str(&format!(
            " | {}",
            encoders::rate_desc(settings, fixed_rate, capped)
        ));
        if let Some(paint_over) = encoders::paint_over_desc(settings, fixed_rate, holds) {
            log_msg.push_str(&format!(" | {paint_over}"));
        }

        log_msg.push_str(&format!(
            " | Colorspace: {}",
            encoders::colorspace_desc(fullcolor, full_range)
        ));
    }

    log_msg.push_str(&format!(
        " | Damage Thresh: {}f | Damage Dur: {}f",
        settings.damage_block_threshold, settings.damage_block_duration
    ));
    log_msg
}

#[cfg(test)]
mod stream_settings_line_tests {
    use super::*;

    /// The line never states a rate control the encoder does not run: a CRF session names no
    /// bitrate, a backend with one rate control names that one in either mode, and a JPEG
    /// paint-over that cannot raise the quality is not named.
    #[test]
    fn the_line_states_what_the_session_applies() {
        let crf = CaptureSettings {
            codec: Codec::H264,
            video_crf: 25,
            video_bitrate_kbps: 8000,
            use_paint_over_quality: false,
            ..Default::default()
        };
        let line = |s: &CaptureSettings, fixed: Option<&str>| {
            stream_settings_line(
                "X11",
                s,
                1,
                Some(("NVENC", true)),
                fixed,
                fixed.is_none(),
                false,
                false,
                false,
            )
        };
        let nvenc = line(&crf, None);
        assert!(
            nvenc.contains("| CRF: 25 |") && !nvenc.contains("VBV") && !nvenc.contains("8000"),
            "{nvenc}"
        );
        let v4l2 = line(&crf, Some("VBR"));
        assert!(
            v4l2.contains("| VBR 8000 |") && !v4l2.contains("CRF"),
            "{v4l2}"
        );
        assert!(line(&crf, Some("CBR")).contains("| CBR 8000 |"));
        assert!(
            line(
                &CaptureSettings {
                    video_cbr_mode: true,
                    ..crf
                },
                None
            )
            .contains("| CBR 8000 |")
        );
        let jpeg = CaptureSettings {
            codec: Codec::Jpeg,
            jpeg_quality: 75,
            paint_over_jpeg_quality: 95,
            ..Default::default()
        };
        assert!(line(&jpeg, None).contains("| PaintOver Q: 95 "));
        assert!(
            !line(
                &CaptureSettings {
                    paint_over_jpeg_quality: 60,
                    ..jpeg
                },
                None
            )
            .contains("PaintOver")
        );
    }
}

/// Consecutive encode failures before a hardware path recovers (~0.5s at 60fps): a hiccup
/// outlasts it, anything longer starts to look like a dead session. Shared by every hardware
/// encode path (Wayland zero-copy, Wayland readback, X11), and by the Wayland render tick's
/// refusals of a zero-copy target (`note_target_bind`), so recovery timing matches.
pub(crate) const HW_ERROR_RECOVERY_THRESHOLD: u32 = 30;

/// Consumer-gone gate, set by `shutdown`: the detached compositor and delivery threads must
/// never call a sink again, since the Python bridge runs `shutdown` from `atexit` and a sink
/// attaching to a finalizing interpreter aborts the process (pre-3.13). Cleared by a fresh
/// capture start (only a live consumer can start one).
pub(crate) static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// Convert premultiplied-alpha RGBA pixels to the straight alpha PNG expects. Every cursor
/// source feeding the callback stores premultiplied color (XFixes and Xcursor by format
/// definition, wl_shm/dmabuf by Wayland convention); encoding those values as straight
/// alpha double-darkens antialiased edges. Rounds as `(c * 255 + a/2) / a`, clamped —
/// selkies' python seed path mirrors this exact integer math so both sources hash a cursor
/// to the same content handle.
pub(crate) fn unpremultiply_rgba(image: &mut image::RgbaImage) {
    for p in image.pixels_mut() {
        let a = u32::from(p.0[3]);
        if a == 0 {
            p.0 = [0, 0, 0, 0];
        } else if a < 255 {
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// How long a stop waits for a capture or delivery thread to end before leaving it behind.
const STOP_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Join `handle` if it ends within `STOP_JOIN_TIMEOUT`, else leave the thread behind with one
/// line saying so, under the tag of the `source` it captured: a thread held inside a driver call
/// that never returns must not hold the stop, and with it every later capture of the session, with
/// nothing said.
pub(crate) fn join_within(handle: thread::JoinHandle<()>, source: &str, what: &str) {
    let deadline = std::time::Instant::now() + STOP_JOIN_TIMEOUT;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "[{source}] the {what} thread did not end within {} s; it is left behind",
                STOP_JOIN_TIMEOUT.as_secs()
            );
            return;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = handle.join();
}

#[cfg(test)]
mod join_tests {
    use super::*;

    /// A thread that ends is joined; one that does not is left behind once the bound passes.
    #[test]
    fn join_within_is_bounded() {
        let quick = thread::spawn(|| {});
        let started = std::time::Instant::now();
        join_within(quick, "test", "quick");
        assert!(started.elapsed() < STOP_JOIN_TIMEOUT);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let stuck = thread::spawn(move || {
            let _ = rx.recv();
        });
        let started = std::time::Instant::now();
        join_within(stuck, "test", "stuck");
        assert!(started.elapsed() >= STOP_JOIN_TIMEOUT);
        drop(tx);
    }
}

/// Give the calling thread the nice level `nice`, below the default. `setpriority` takes it
/// only with CAP_SYS_NICE or an RLIMIT_NICE that reaches it, which a session's process rarely
/// has; where it refuses, the request goes to rtkit over the system bus, which grants a
/// level within the daemon's own bounds to any process of the seat. A host without rtkit,
/// or without a system bus at all as a container is, leaves the thread at the default, said
/// once in the log.
#[cfg(target_os = "linux")]
pub(crate) fn boost_thread_priority(nice: libc::c_int) {
    static RTKIT: OnceLock<zbus::Result<zbus::Connection>> = OnceLock::new();
    static REFUSED: std::sync::Once = std::sync::Once::new();
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice) } == 0 {
        return;
    }
    let granted = RTKIT
        .get_or_init(|| zbus::block_on(zbus::Connection::system()))
        .as_ref()
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            zbus::block_on(async {
                zbus::Proxy::new(
                    conn,
                    "org.freedesktop.RealtimeKit1",
                    "/org/freedesktop/RealtimeKit1",
                    "org.freedesktop.RealtimeKit1",
                )
                .await?
                .call_method("MakeThreadHighPriority", &(tid as u64, nice))
                .await
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
        });
    if let Err(why) = granted {
        REFUSED.call_once(|| {
            eprintln!("[pixelflux] Thread priority {nice} refused and rtkit does not grant it; capture threads run at normal priority.");
            crate::log::debug!("[pixelflux] rtkit: {why}");
        });
    }
}

/// Give the calling thread the priority of Windows that `nice` stands for, which any process may:
/// one above the ordinary, and the highest short of the real-time class from -15 on.
#[cfg(windows)]
pub(crate) fn boost_thread_priority(nice: i32) {
    use ::windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
    };
    let priority = if nice <= -15 {
        THREAD_PRIORITY_HIGHEST
    } else {
        THREAD_PRIORITY_ABOVE_NORMAL
    };
    // SAFETY: a setting of the calling thread's own.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), priority) } {
        crate::log::debug!("[pixelflux] The thread keeps its priority: {e}");
    }
}

/// No level is asked for where the scheduler is not told apart by one yet.
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn boost_thread_priority(_nice: i32) {}

#[cfg(all(test, windows))]
mod thread_priority_tests {
    use ::windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};

    /// A capture's thread goes ahead of the one that delivers, and both ahead of the rest.
    #[test]
    fn a_nice_level_is_a_priority_of_windows() {
        let after = |nice: Option<i32>| {
            std::thread::spawn(move || {
                if let Some(nice) = nice {
                    crate::boost_thread_priority(nice);
                }
                // SAFETY: the call reads the calling thread's priority.
                unsafe { GetThreadPriority(GetCurrentThread()) }
            })
            .join()
            .unwrap()
        };
        assert_eq!([None, Some(-10), Some(-15)].map(after), [0, 1, 2]);
    }
}

#[cfg(test)]
mod annexb_frame_type_tests {
    //! The wire type byte read from real encoder output: the vectors are x264
    //! access units (truncated past the classifier's decision point) whose
    //! ground truth came from libavcodec's own slice-header trace, an open-GOP
    //! stream being the one place non-IDR I frames occur.
    use crate::encoders::h264_frame_type as annexb_frame_type;

    const IDR_AU: &[u8] = &[
        0x00, 0x00, 0x01, 0x09, 0x10, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x0d, 0xac, 0xd9,
        0x41, 0x41, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0,
        0xf1, 0x42, 0x99, 0x60, 0x00, 0x00, 0x00, 0x01, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0, 0x00,
        0x00, 0x01, 0x06, 0x05, 0xff, 0xff, 0xa8, 0xdc, 0x45, 0xe9, 0xbd, 0xe6, 0xd9, 0x48, 0xb7,
        0x96, 0x2c, 0xd8, 0x20, 0xd9, 0x23, 0xee, 0xef, 0x78, 0x32, 0x36, 0x34, 0x20, 0x2d, 0x20,
        0x63, 0x6f, 0x72, 0x65, 0x20, 0x31, 0x36, 0x34, 0x20, 0x72, 0x33, 0x30, 0x39, 0x35, 0x20,
        0x62, 0x61, 0x65, 0x65, 0x34, 0x30, 0x30, 0x20, 0x2d, 0x20, 0x48, 0x2e, 0x32, 0x36, 0x34,
        0x2f, 0x4d, 0x50, 0x45, 0x47, 0x2d, 0x34, 0x20, 0x41, 0x56, 0x43, 0x20, 0x63, 0x6f, 0x64,
        0x65, 0x63, 0x20, 0x2d, 0x20, 0x43, 0x6f, 0x70, 0x79, 0x6c, 0x65, 0x66, 0x74, 0x20, 0x32,
        0x30, 0x30, 0x33, 0x2d, 0x32, 0x30, 0x32, 0x32, 0x20, 0x2d, 0x20, 0x68, 0x74, 0x74, 0x70,
        0x3a, 0x2f, 0x2f, 0x77, 0x77, 0x77, 0x2e, 0x76, 0x69, 0x64, 0x65, 0x6f, 0x6c, 0x61, 0x6e,
        0x2e, 0x6f, 0x72, 0x67, 0x2f, 0x78, 0x32, 0x36, 0x34, 0x2e, 0x68, 0x74, 0x6d, 0x6c, 0x20,
        0x2d, 0x20, 0x6f, 0x70, 0x74, 0x69, 0x6f, 0x6e, 0x73, 0x3a, 0x20, 0x63, 0x61, 0x62, 0x61,
        0x63, 0x3d, 0x31, 0x20, 0x72, 0x65, 0x66, 0x3d, 0x33, 0x20, 0x64, 0x65, 0x62, 0x6c, 0x6f,
        0x63, 0x6b, 0x3d, 0x31, 0x3a, 0x30, 0x3a, 0x30, 0x20, 0x61, 0x6e, 0x61, 0x6c, 0x79, 0x73,
        0x65, 0x3d, 0x30, 0x78, 0x33, 0x3a, 0x30, 0x78, 0x31, 0x31, 0x33, 0x20, 0x6d, 0x65, 0x3d,
        0x68, 0x65, 0x78, 0x20, 0x73, 0x75, 0x62, 0x6d, 0x65, 0x3d, 0x37, 0x20, 0x70, 0x73, 0x79,
        0x3d, 0x31, 0x20, 0x70, 0x73, 0x79, 0x5f, 0x72, 0x64, 0x3d, 0x31, 0x2e, 0x30, 0x30, 0x3a,
        0x30, 0x2e, 0x30, 0x30, 0x20, 0x6d, 0x69, 0x78, 0x65, 0x64, 0x5f, 0x72, 0x65, 0x66, 0x3d,
        0x31, 0x20, 0x6d, 0x65, 0x5f, 0x72, 0x61, 0x6e, 0x67, 0x65, 0x3d, 0x31, 0x36, 0x20, 0x63,
        0x68, 0x72, 0x6f, 0x6d, 0x61, 0x5f, 0x6d, 0x65, 0x3d, 0x31, 0x20, 0x74, 0x72, 0x65, 0x6c,
        0x6c, 0x69, 0x73, 0x3d, 0x31, 0x20, 0x38, 0x78, 0x38, 0x64, 0x63, 0x74, 0x3d, 0x31, 0x20,
        0x63, 0x71, 0x6d, 0x3d, 0x30, 0x20, 0x64, 0x65, 0x61, 0x64, 0x7a, 0x6f, 0x6e, 0x65, 0x3d,
        0x32, 0x31, 0x2c, 0x31, 0x31, 0x20, 0x66, 0x61, 0x73, 0x74, 0x5f, 0x70, 0x73, 0x6b, 0x69,
        0x70, 0x3d, 0x31, 0x20, 0x63, 0x68, 0x72, 0x6f, 0x6d, 0x61, 0x5f, 0x71, 0x70, 0x5f, 0x6f,
        0x66, 0x66, 0x73, 0x65, 0x74, 0x3d, 0x2d, 0x32, 0x20, 0x74, 0x68, 0x72, 0x65, 0x61, 0x64,
        0x73, 0x3d, 0x37, 0x20, 0x6c, 0x6f, 0x6f, 0x6b, 0x61, 0x68, 0x65, 0x61, 0x64, 0x5f, 0x74,
        0x68, 0x72, 0x65, 0x61, 0x64, 0x73, 0x3d, 0x31, 0x20, 0x73, 0x6c, 0x69, 0x63, 0x65, 0x64,
        0x5f, 0x74, 0x68, 0x72, 0x65, 0x61, 0x64, 0x73, 0x3d, 0x30, 0x20, 0x6e, 0x72, 0x3d, 0x30,
        0x20, 0x64, 0x65, 0x63, 0x69, 0x6d, 0x61, 0x74, 0x65, 0x3d, 0x31, 0x20, 0x69, 0x6e, 0x74,
        0x65, 0x72, 0x6c, 0x61, 0x63, 0x65, 0x64, 0x3d, 0x30, 0x20, 0x62, 0x6c, 0x75, 0x72, 0x61,
        0x79, 0x5f, 0x63, 0x6f, 0x6d, 0x70, 0x61, 0x74, 0x3d, 0x30, 0x20, 0x63, 0x6f, 0x6e, 0x73,
        0x74, 0x72, 0x61, 0x69, 0x6e, 0x65, 0x64, 0x5f, 0x69, 0x6e, 0x74, 0x72, 0x61, 0x3d, 0x30,
        0x20, 0x62, 0x66, 0x72, 0x61, 0x6d, 0x65, 0x73, 0x3d, 0x32, 0x20, 0x62, 0x5f, 0x70, 0x79,
        0x72, 0x61, 0x6d, 0x69, 0x64, 0x3d, 0x32, 0x20, 0x62, 0x5f, 0x61, 0x64, 0x61, 0x70, 0x74,
        0x3d, 0x31, 0x20, 0x62, 0x5f, 0x62, 0x69, 0x61, 0x73, 0x3d, 0x30, 0x20, 0x64, 0x69, 0x72,
        0x65, 0x63, 0x74, 0x3d, 0x31, 0x20, 0x77, 0x65, 0x69, 0x67, 0x68, 0x74, 0x62, 0x3d, 0x31,
        0x20, 0x6f, 0x70, 0x65, 0x6e, 0x5f, 0x67, 0x6f, 0x70, 0x3d, 0x31, 0x20, 0x77, 0x65, 0x69,
        0x67, 0x68, 0x74, 0x70, 0x3d, 0x32, 0x20, 0x6b, 0x65, 0x79, 0x69, 0x6e, 0x74, 0x3d, 0x31,
        0x32, 0x20, 0x6b, 0x65, 0x79, 0x69, 0x6e, 0x74, 0x5f, 0x6d, 0x69, 0x6e, 0x3d, 0x37, 0x20,
        0x73, 0x63, 0x65, 0x6e, 0x65, 0x63, 0x75, 0x74, 0x3d, 0x34, 0x30, 0x20, 0x69, 0x6e, 0x74,
        0x72, 0x61, 0x5f, 0x72, 0x65, 0x66, 0x72, 0x65, 0x73, 0x68, 0x3d, 0x30, 0x20, 0x72, 0x63,
        0x5f, 0x6c, 0x6f, 0x6f, 0x6b, 0x61, 0x68, 0x65, 0x61, 0x64, 0x3d, 0x31, 0x32, 0x20, 0x72,
        0x63, 0x3d, 0x63, 0x72, 0x66, 0x20, 0x6d, 0x62, 0x74, 0x72, 0x65, 0x65, 0x3d, 0x31, 0x20,
        0x63, 0x72, 0x66, 0x3d, 0x32, 0x33, 0x2e, 0x30, 0x20, 0x71, 0x63, 0x6f, 0x6d, 0x70, 0x3d,
        0x30, 0x2e, 0x36, 0x30, 0x20, 0x71, 0x70, 0x6d, 0x69, 0x6e, 0x3d, 0x30, 0x20, 0x71, 0x70,
        0x6d, 0x61, 0x78, 0x3d, 0x36, 0x39, 0x20, 0x71, 0x70, 0x73, 0x74, 0x65, 0x70, 0x3d, 0x34,
        0x20, 0x69, 0x70, 0x5f, 0x72, 0x61, 0x74, 0x69, 0x6f, 0x3d, 0x31, 0x2e, 0x34, 0x30, 0x20,
        0x61, 0x71, 0x3d, 0x31, 0x3a, 0x31, 0x2e, 0x30, 0x30, 0x00, 0x80, 0x00, 0x00, 0x01, 0x65,
        0x88, 0x84, 0x00, 0x47, 0xda, 0xe3, 0x98, 0x5b, 0xd7, 0x57, 0xda, 0x42, 0x3e, 0x83, 0x89,
        0x96, 0xcb, 0xc5, 0x1b,
    ];
    const INTRA_AU: &[u8] = &[
        0x00, 0x00, 0x01, 0x09, 0x10, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x0d, 0xac, 0xd9,
        0x41, 0x41, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0,
        0xf1, 0x42, 0x99, 0x60, 0x00, 0x00, 0x00, 0x01, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0, 0x00,
        0x00, 0x01, 0x06, 0x06, 0x01, 0xc4, 0x80, 0x00, 0x00, 0x01, 0x41, 0x88, 0xc3, 0x05, 0xff,
        0xd4, 0x57, 0x6d, 0x62, 0x78, 0xad, 0x3e, 0x89, 0xb4, 0xb5, 0x2a, 0xde, 0xcb, 0x0c, 0x64,
    ];
    const P_AU: &[u8] = &[
        0x00, 0x00, 0x01, 0x09, 0x30, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x23, 0x6c, 0x45, 0x7f, 0xb7,
        0xe7, 0xf9, 0x23, 0x5b, 0xd9, 0xab, 0xc7, 0x7f, 0xcc, 0x03, 0xc4, 0xaa, 0x6f,
    ];
    const B_AU: &[u8] = &[
        0x00, 0x00, 0x01, 0x09, 0x50, 0x00, 0x00, 0x01, 0x41, 0x9e, 0x41, 0x78, 0x85, 0x3f, 0xfd,
        0xb1, 0x75, 0x99, 0x50, 0x2e, 0xe9, 0x5c, 0x1a, 0x0f, 0x32, 0x6a, 0xa7, 0x3d,
    ];
    const INTRA_VCL: &[u8] = &[
        0x00, 0x00, 0x01, 0x41, 0x88, 0xc3, 0x05, 0xff, 0xd4, 0x57, 0x6d, 0x62, 0x78, 0xad, 0x3e,
        0x89, 0xb4, 0xb5, 0x2a, 0xde, 0xcb, 0x0c, 0x64, 0x72, 0xe8, 0x3d, 0x54,
    ];
    const P_VCL: &[u8] = &[
        0x00, 0x00, 0x01, 0x41, 0x9a, 0x23, 0x6c, 0x45, 0x7f, 0xb7, 0xe7, 0xf9, 0x23, 0x5b, 0xd9,
        0xab, 0xc7, 0x7f, 0xcc, 0x03, 0xc4, 0xaa, 0x6f, 0x9a, 0xd8, 0xcf, 0x4a,
    ];
    /// An I slice whose huge `first_mb_in_slice` forces an emulation-prevention
    /// byte inside the header itself, so parsing only succeeds through the
    /// stripper.
    const EPB_INTRA_VCL: &[u8] = &[
        0x00, 0x00, 0x01, 0x41, 0x00, 0x00, 0x03, 0x02, 0x00, 0x00, 0x08, 0x88,
    ];

    #[test]
    fn idr_is_key() {
        assert_eq!(annexb_frame_type(IDR_AU), 0x01);
    }

    #[test]
    fn open_gop_intra_is_intra_not_key() {
        assert_eq!(annexb_frame_type(INTRA_AU), 0x02);
    }

    #[test]
    fn predicted_frames_are_delta() {
        assert_eq!(annexb_frame_type(P_AU), 0x00);
        assert_eq!(annexb_frame_type(B_AU), 0x00);
    }

    #[test]
    fn one_predicted_slice_downgrades_a_mixed_unit() {
        let mixed = [INTRA_VCL, P_VCL].concat();
        assert_eq!(annexb_frame_type(&mixed), 0x00);
    }

    #[test]
    fn unparsable_slice_header_is_delta() {
        assert_eq!(annexb_frame_type(&[0x00, 0x00, 0x01, 0x41]), 0x00);
        assert_eq!(annexb_frame_type(&[]), 0x00);
    }

    #[test]
    fn emulation_prevention_is_stripped_before_parsing() {
        assert_eq!(annexb_frame_type(EPB_INTRA_VCL), 0x02);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod shm_usage_tests {
    //! What the session reports as its /dev/shm usage: allocated blocks, so a sparse
    //! file is not counted as memory anyone holds.
    use super::shm_usage_in;

    #[test]
    fn only_allocated_blocks_count() {
        let scratch = tempfile::Builder::new()
            .prefix("pixelflux-shm-")
            .tempdir()
            .unwrap();
        let dir = scratch.path().to_path_buf();
        let path = dir.to_str().unwrap().to_string();

        std::fs::File::create(dir.join("sparse"))
            .unwrap()
            .set_len(8 * 1024 * 1024 * 1024)
            .unwrap();
        let sparse = shm_usage_in(&path);

        std::fs::write(dir.join("dense"), vec![0u8; 4 * 1024 * 1024]).unwrap();
        let dense = shm_usage_in(&path);

        assert!(
            sparse < 1024 * 1024,
            "an 8 GiB sparse file counted {sparse} bytes"
        );
        assert!(
            dense - sparse >= 4 * 1024 * 1024,
            "a 4 MiB written file added only {} bytes",
            dense - sparse
        );
    }
}
