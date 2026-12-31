/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Capture-agnostic push-frame encoding pipeline for applications integrating with Selkies.
//!
//! [`AppPipeline`] accepts frames pushed directly by an application rather than captured from an
//! X11 server or a Wayland compositor:
//! - Zero-copy GPU buffers via [`AppPipeline::push_dmabuf`] ([`DmabufDesc`], encoded on VA-API or
//!   NVENC without reading pixels back to CPU memory).
//! - Host-memory RGBA or BGRA buffers via [`AppPipeline::push_host`] (encoded via hardware upload
//!   on VA-API/NVENC when a GPU is available, or software x264/OpenH264/libvpx/SVT-AV1/x265 on
//!   CPU-only hosts).
//!
//! Dynamic resolution changes (for example a 3D renderer switching internal scale from 1x to 4x)
//! are handled transparently: NVENC reconfigures in place, while VA-API and software encoders
//! reopen cleanly and emit a fresh SPS/PPS + IDR key frame with the new dimensions stamped in the
//! Selkies wire header.

use std::fs::File;
use std::ptr;
use std::sync::Arc;

use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::egl::EGLDisplay;
use smithay::utils::{Physical, Rectangle};

use crate::app_surface::AppSurface;
use crate::encoders::dmabuf::DmabufDesc;
use crate::encoders::reference::ReferenceReport;
use crate::encoders::software::{
    EncodedStripe, FrameTiming, StripeState, acknowledge_reference, encode_cpu_from,
    invalidate_reference,
};
use crate::encoders::{self, Codec, FrameEncoder, FrameSource};
use crate::pipeline::{
    Damage, EncoderQuality, decide_hw_fullframe, plan_refinement, refinement_coded,
};
use crate::report::StreamReport;
use crate::{CaptureSettings, LiveTunables, StreamStats};

/// The EGL display NVENC imports an application's dmabufs through, on the GBM device of the
/// encode node: the same [`crate::wayland::thread::egl_display`] the DRI3 capture opens for it, since an
/// application that pushes dmabufs owns no compositor or window whose display could serve.
fn headless_egl(node_index: i32) -> Result<EGLDisplay, String> {
    let path = crate::render_node_path(node_index.max(0));
    let file = File::options()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("open {path}: {e}"))?;
    let gbm = GbmDevice::new(file).map_err(|e| format!("no GBM device on {path}: {e:?}"))?;
    crate::wayland::thread::egl_display(gbm)
}

/// Active input mode of an [`AppPipeline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    /// Zero-copy GPU DMA-BUF input (VA-API or NVENC).
    Dmabuf,
    /// Packed host pixel input (RGBA or BGRA), encoded on GPU or CPU.
    Host { rgba: bool },
}

/// Draws in a row the GPU surface may fail before host frames go to the CPU for good.
const SURFACE_FAILURES: u32 = 3;

/// Whether `asked` needs the encoder reopened against the settings `before` it: any field but
/// the size, the rates, and the live tunables, which a running session takes in place.
fn restart_changes(before: &CaptureSettings, asked: &CaptureSettings) -> bool {
    let mut normalized = asked.clone();
    normalized.width = before.width;
    normalized.height = before.height;
    normalized.video_bitrate_kbps = before.video_bitrate_kbps;
    normalized.video_link_kbps = before.video_link_kbps;
    normalized.video_vbv_multiplier = before.video_vbv_multiplier;
    normalized.target_fps = before.target_fps;
    LiveTunables::from_settings(before).apply_to(&mut normalized);
    normalized != *before
}

/// A host frame as the caller handed it: `width` by `height` pixels in rows `stride` bytes
/// apart, packed RGBA when `rgba` and BGRA otherwise.
struct HostFrame<'a> {
    pixels: &'a [u8],
    stride: usize,
    width: u32,
    height: u32,
    rgba: bool,
}

/// A frame at the hardware session's size, as [`AppPipeline::encode_hw`] encodes it.
#[derive(Clone, Copy)]
enum HwFrame<'a> {
    /// A dmabuf the session imports in place.
    Dmabuf(&'a DmabufDesc),
    /// Packed rows the session uploads, `stride` bytes apart, in the byte order `rgba` names.
    Host {
        pixels: &'a [u8],
        stride: usize,
        rgba: bool,
    },
}

/// Whether frames are drawn on the GPU ([`AppSurface`]) before they are encoded.
enum Surface {
    /// Not brought up yet: the first frame that needs it tries it.
    Untried,
    /// Up on the encode node.
    Ready(AppSurface),
    /// The render node, or the encoder, took no surface; host frames go to the encoder's own
    /// upload or the software path.
    Unavailable,
}

/// Normalize frame dimensions for hardware and 4:2:0 software encoders (minimum 2x2, even).
fn align_even(dim: u32) -> i32 {
    let clamped = dim.max(2);
    let even = if clamped.is_multiple_of(2) {
        clamped
    } else {
        clamped.saturating_add(1)
    };
    even.min(i32::MAX as u32) as i32
}

/// Capture-agnostic push-frame encoding pipeline for applications embedding `pixelflux`.
///
/// Supports both zero-copy GPU frames ([`Self::push_dmabuf`]) and CPU/host frames
/// ([`Self::push_host`]), automatic hardware-to-software fallback, dynamic resolution changes, and
/// Selkies' wire framing (`0x04` video frames / `0x03` JPEG stripes) ready to hand directly into
/// `selkies::ws::host::CaptureHandle`.
pub struct AppPipeline {
    settings: CaptureSettings,
    mode: InputMode,
    prefer_dmabuf: bool,
    /// The EGL display an NVENC session imports dmabufs through, opened on first need.
    headless_egl: Option<EGLDisplay>,
    surface: Surface,
    /// Draws the surface failed in a row; a few in a row give the surface up.
    surface_failures: u32,
    /// Whether the encode node opened no zero-copy session for these settings, so a dmabuf is
    /// refused at once rather than reopening the encoder for every frame.
    dmabuf_refused: bool,
    /// The settings last asked of the pipeline ([`Self::new`], [`Self::reconfigure`]), before
    /// the ladder's fallbacks and the live updates changed the running ones.
    requested: CaptureSettings,
    /// The last host frame the surface drew, which a frame that changed nothing encodes again
    /// rather than drawing it over.
    drawn: Option<DmabufDesc>,
    hw: Option<FrameEncoder>,
    hw_state: StripeState,
    stripes: Vec<StripeState>,
    /// Reusable BGRA scratch buffer when the software CPU path receives RGBA or padded-stride rows.
    bgra_scratch: Vec<u8>,
    /// The content hash of a host frame's bands, which tells a frame pushed with
    /// [`Damage::Unknown`] that changed nothing from one that did.
    damage_bands: Vec<StripeState>,
    frame_counter: u16,
    pending_force_idr: bool,
    hw_error_streak: u32,
    hw_rebuilt: bool,
    /// Where this pipeline's decisions are recorded ([`Self::stream_info`]).
    report: Arc<StreamReport>,
    /// The capture path last recorded, so a frame on the same path records nothing.
    recorded_path: &'static str,
}

impl AppPipeline {
    /// Create a new push-frame pipeline from `settings`.
    ///
    /// When `prefer_dmabuf` is `true` and hardware encoding is enabled (`!settings.use_cpu` and
    /// `settings.encode_node_index >= 0`), the pipeline probes a zero-copy GPU DMA-BUF encoder
    /// (VA-API on Intel/AMD or NVENC with a headless GBM/EGL display on NVIDIA) and falls back
    /// to host-memory encoding if no DMA-BUF encoder is available.
    pub fn new(mut settings: CaptureSettings, prefer_dmabuf: bool) -> Self {
        settings.width = align_even(settings.width.max(2) as u32);
        settings.height = align_even(settings.height.max(2) as u32);
        let mut pipeline = Self {
            settings: settings.clone(),
            mode: InputMode::Host { rgba: true },
            prefer_dmabuf,
            headless_egl: None,
            surface: Surface::Untried,
            surface_failures: 0,
            dmabuf_refused: false,
            requested: settings,
            drawn: None,
            hw: None,
            hw_state: StripeState::default(),
            stripes: Vec::new(),
            bgra_scratch: Vec::new(),
            damage_bands: Vec::new(),
            frame_counter: 0,
            pending_force_idr: true,
            hw_error_streak: 0,
            hw_rebuilt: false,
            report: StreamReport::new("app"),
            recorded_path: "",
        };
        pipeline.open_encoder(prefer_dmabuf, true);
        pipeline
    }

    /// Open (or reopen) the underlying encoder for either DMA-BUF or host input.
    fn open_encoder(&mut self, want_dmabuf: bool, host_rgba: bool) {
        let _bound = crate::report::enter(&self.report);
        self.recorded_path = "";
        self.hw = None;
        self.stripes.clear();
        self.hw_state = StripeState::default();
        self.pending_force_idr = true;
        self.hw_error_streak = 0;

        if want_dmabuf && !self.settings.use_cpu && self.settings.codec.is_video() {
            let node = self.settings.encode_node_index.max(0);
            let driver = crate::render_node::get_gpu_driver(node);
            let egl_ptr = if crate::render_node::driver_selects_nvenc(&driver) {
                if self.headless_egl.is_none() {
                    match headless_egl(node) {
                        Ok(egl) => self.headless_egl = Some(egl),
                        Err(e) => {
                            eprintln!("[App] No EGL display for NVENC's dmabuf import: {e}");
                        }
                    }
                }
                self.headless_egl
                    .as_ref()
                    .map_or(ptr::null(), |egl| egl.get_display_handle().handle)
            } else {
                ptr::null()
            };

            if !crate::render_node::driver_selects_nvenc(&driver) || !egl_ptr.is_null() {
                let source = FrameSource::Dmabuf {
                    egl_display: egl_ptr,
                };
                if let Some(enc) =
                    encoders::select_frame_encoder(&mut self.settings, source, None, "App")
                {
                    self.hw = Some(enc);
                    self.mode = InputMode::Dmabuf;
                    self.record_stream();
                    return;
                }
            }
        }

        let source = FrameSource::Host { rgba: host_rgba };
        self.hw = encoders::select_frame_encoder(&mut self.settings, source, None, "App");
        self.mode = InputMode::Host { rgba: host_rgba };
        self.record_stream();
    }

    /// Record the path frames take to the encoder where it changed: an application's
    /// `dmabuf` in place, host frames drawn by the GPU `surface`, or `host` frames uploaded or
    /// encoded in software.
    fn record_path(&mut self, path: &'static str) {
        if self.recorded_path != path {
            self.recorded_path = path;
            let _bound = crate::report::enter(&self.report);
            crate::report::capture(path, path == "dmabuf");
            crate::report::zero_copy_available(self.prefer_dmabuf && self.is_hardware());
        }
    }

    /// What the pipeline runs on, as its decisions recorded it ([`Self::describe`]).
    pub fn stream_info(&self) -> crate::report::StreamInfo {
        Self::describe(&self.report)
    }

    /// The report the pipeline records its decisions and counts its frames into, which a
    /// caller may read without the pipeline, as a capture's is read while it runs.
    pub fn report(&self) -> Arc<StreamReport> {
        Arc::clone(&self.report)
    }

    /// What a pipeline's `report` says it runs on, with the encode node's GPU named where the
    /// session is a hardware one.
    pub fn describe(report: &StreamReport) -> crate::report::StreamInfo {
        let mut info = report.info();
        if info.hardware && info.gpu.is_empty() {
            info.gpu = crate::wayland::thread::node_gpu_name(info.encode_node);
        }
        info
    }

    fn record_stream(&self) {
        crate::report::size(self.settings.width, self.settings.height);
        crate::report::stream(
            &self.settings,
            encoders::software::stripe_count(self.settings.height, self.settings.codec),
            self.hw
                .as_ref()
                .map(|enc| (enc.backend_name(), enc.is_hardware())),
            encoders::session_fullcolor(self.hw.as_ref(), &self.settings),
            encoders::session_full_range(self.hw.as_ref(), &self.settings),
        );
        crate::report::bit_depth(encoders::session_bit_depth(
            self.hw.as_ref(),
            &self.settings,
        ));
        crate::report::capped(encoders::session_capped(self.hw.as_ref(), &self.settings));
    }

    /// Whether the active session can accept zero-copy GPU buffers via [`Self::push_dmabuf`]
    /// (either already in DMA-BUF mode or able to switch back from a temporary host frame).
    pub fn supports_dmabuf(&self) -> bool {
        if self.mode == InputMode::Dmabuf && self.hw.is_some() {
            return true;
        }
        self.prefer_dmabuf
            && !self.settings.use_cpu
            && self.hw.as_ref().is_some_and(FrameEncoder::is_hardware)
    }

    /// Whether the active encoder runs on a GPU.
    pub fn is_hardware(&self) -> bool {
        self.hw.as_ref().is_some_and(FrameEncoder::is_hardware)
    }

    /// The active codec after any fallback selection.
    pub fn codec(&self) -> Codec {
        self.settings.codec
    }

    /// Current encoded frame dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.settings.width as u32, self.settings.height as u32)
    }

    /// Current capture/encode settings snapshot.
    pub fn settings(&self) -> &CaptureSettings {
        &self.settings
    }

    /// Human-readable encoder name matching Selkies' stream logs.
    pub fn encoder_name(&self) -> String {
        match &self.hw {
            Some(enc) if enc.is_hardware() => enc.backend_name().to_string(),
            Some(enc) => format!("CPU ({})", enc.backend_name()),
            None if !self.settings.codec.is_video() => "CPU (turbojpeg)".to_string(),
            None => format!("CPU ({})", encoders::software_library(Codec::H264)),
        }
    }

    /// Cumulative counters and since-last-read extremes of this pipeline, matching
    /// [`crate::ScreenCapture::stream_stats`].
    pub fn stream_stats(&self) -> StreamStats {
        StreamStats {
            totals: self.report.totals(),
            peaks: self.report.take_peaks(),
        }
    }

    /// Request an IDR key frame on the next pushed frame.
    pub fn request_idr(&mut self) {
        self.pending_force_idr = true;
    }

    /// Apply a client reference report (`Lost`, `Withheld`, `Held`, `Sent`).
    pub fn take_report(&mut self, report: ReferenceReport) {
        self.hw_state.take_report(report);
        for st in &mut self.stripes {
            st.take_report(report);
        }
        let taken = match (self.hw.as_mut(), report) {
            (Some(enc), report) => enc.take_report(report),
            (None, ReferenceReport::Lost(frame_id) | ReferenceReport::Withheld(frame_id)) => {
                invalidate_reference(&mut self.stripes, frame_id)
            }
            (None, ReferenceReport::Held(frame_id)) => {
                acknowledge_reference(&mut self.stripes, frame_id, true);
                true
            }
            (None, ReferenceReport::Sent(frame_id)) => {
                acknowledge_reference(&mut self.stripes, frame_id, false);
                true
            }
        };
        if !taken {
            self.pending_force_idr = true;
        }
    }

    /// Update target bitrate (kbps), VBV multiplier, and frame rate live.
    pub fn update_rate(&mut self, bitrate_kbps: i32, vbv_multiplier: f64, fps: f64) {
        self.settings.video_bitrate_kbps = bitrate_kbps;
        if self.settings.video_cbr_mode {
            self.hw_state.rate_rose(bitrate_kbps);
            for st in &mut self.stripes {
                st.rate_rose(bitrate_kbps);
            }
        }
        self.settings.video_vbv_multiplier = vbv_multiplier;
        if fps > 0.0 {
            self.settings.target_fps = fps;
        }
        if let Some(enc) = self.hw.as_mut()
            && let Err(e) = enc.reconfigure_rate(&self.settings)
        {
            eprintln!("[App] rate reconfigure failed: {e}");
            self.recover_hw();
        }
    }

    /// Update the estimated link rate (kbps) used by rate control.
    pub fn set_link_rate(&mut self, kbps: i32) {
        self.settings.video_link_kbps = kbps;
    }

    /// Apply live per-frame quality/streaming tunables.
    pub fn update_tunables(&mut self, tunables: &LiveTunables) {
        tunables.apply_to(&mut self.settings);
        if let Some(enc) = self.hw.as_mut() {
            enc.deepen_references(&self.settings);
        }
    }

    /// Reconfigure the pipeline with new settings (for example codec, CPU/GPU switch, or quality).
    ///
    /// Settings that differ from the ones last asked only in what changes live (the rate, the
    /// frame rate, the tunables, the size, which the pushed frames decide), as a control plane
    /// restarting the capture for a new viewer hands back, keep the encoder: those take effect
    /// in place, and the encoder is asked for a key frame instead of reopening.
    pub fn reconfigure(&mut self, mut settings: CaptureSettings, prefer_dmabuf: bool) {
        settings.width = align_even(settings.width.max(2) as u32);
        settings.height = align_even(settings.height.max(2) as u32);
        if prefer_dmabuf == self.prefer_dmabuf
            && self.hw.is_some()
            && !restart_changes(&self.requested, &settings)
        {
            self.update_rate(
                settings.video_bitrate_kbps,
                settings.video_vbv_multiplier,
                settings.target_fps,
            );
            self.update_tunables(&LiveTunables::from_settings(&settings));
            self.requested = settings;
            self.pending_force_idr = true;
            return;
        }
        if settings.encode_node_index != self.settings.encode_node_index {
            self.surface = Surface::Untried;
            self.surface_failures = 0;
            self.drawn = None;
        }
        self.requested = settings.clone();
        self.settings = settings;
        self.prefer_dmabuf = prefer_dmabuf;
        self.hw_rebuilt = false;
        self.dmabuf_refused = false;
        self.open_encoder(prefer_dmabuf, true);
    }

    /// Resize the pipeline to `(width, height)`.
    ///
    /// NVENC reconfigures its active session in place; VA-API and software encoders reopen cleanly
    /// at the new size and emit an IDR key frame on the next pushed frame.
    pub fn reshape(&mut self, width: u32, height: u32) {
        let w = align_even(width);
        let h = align_even(height);
        if self.settings.width == w && self.settings.height == h {
            return;
        }
        self.settings.width = w;
        self.settings.height = h;
        if let Some(FrameEncoder::Nvenc(enc)) = &mut self.hw
            && enc.reconfigure_resolution(&self.settings).is_ok()
        {
            self.hw_state = StripeState::default();
            self.pending_force_idr = true;
            return;
        }
        let want_dmabuf = self.mode == InputMode::Dmabuf;
        let host_rgba = match self.mode {
            InputMode::Host { rgba } => rgba,
            InputMode::Dmabuf => true,
        };
        self.open_encoder(want_dmabuf, host_rgba);
    }

    /// Encode one zero-copy Linux DRM PRIME DMA-BUF frame at its own size.
    ///
    /// # Errors
    ///
    /// As [`Self::push_dmabuf_scaled`].
    pub fn push_dmabuf(
        &mut self,
        dmabuf: &DmabufDesc,
        damage: Damage,
    ) -> Result<Vec<EncodedStripe>, String> {
        self.push_dmabuf_scaled(dmabuf, dmabuf.width, dmabuf.height, damage)
    }

    /// Encode one zero-copy Linux DRM PRIME DMA-BUF frame at `target_width` by `target_height`,
    /// reshaping the session where the size changed.
    ///
    /// A frame of another size is scaled on the GPU: VA-API scales the import in the convert it
    /// runs anyway, and for an encoder that encodes the buffer it is given (NVENC) the
    /// GPU surface (`app_surface`) draws it into a target of that size first. No pixel is read back.
    ///
    /// # Errors
    ///
    /// Where the pipeline has no zero-copy encoder (a software session), a scale finds no GPU
    /// surface, or the encode fails; the caller may read the pixels back and
    /// [`Self::push_host_scaled`] them.
    pub fn push_dmabuf_scaled(
        &mut self,
        dmabuf: &DmabufDesc,
        target_width: u32,
        target_height: u32,
        damage: Damage,
    ) -> Result<Vec<EncodedStripe>, String> {
        self.record_path("dmabuf");
        self.encode_dmabuf(dmabuf, target_width, target_height, damage)
    }

    /// [`Self::push_dmabuf_scaled`] for a dmabuf of the application's or the surface's,
    /// recording no capture path.
    fn encode_dmabuf(
        &mut self,
        dmabuf: &DmabufDesc,
        target_width: u32,
        target_height: u32,
        damage: Damage,
    ) -> Result<Vec<EncodedStripe>, String> {
        let capture_ns = crate::clock::now_ns();
        let (tw, th) = (
            align_even(target_width) as u32,
            align_even(target_height) as u32,
        );
        self.enter_dmabuf_mode(tw, th)?;
        let unscaled = (dmabuf.width, dmabuf.height) == (tw, th)
            || self
                .hw
                .as_ref()
                .is_some_and(FrameEncoder::supports_dmabuf_scaling);
        let scaled;
        let source = if unscaled {
            dmabuf
        } else {
            // A draw that fails may have given up the target the last host frame is in.
            self.drawn = None;
            scaled = self.surface()?.draw_dmabuf(dmabuf, tw, th)?;
            &scaled
        };
        self.reshape(tw, th);
        if self.mode != InputMode::Dmabuf || self.hw.is_none() {
            return Err("the zero-copy encoder did not reopen at the new size".into());
        }
        self.encode_hw(HwFrame::Dmabuf(source), capture_ns, damage)
    }

    /// Open a zero-copy session at `width` by `height` where the pipeline runs another (a host
    /// session from a frame the GPU surface could not take, or none yet). An encode node that
    /// opened none is not asked again until the settings change ([`Self::reconfigure`]).
    fn enter_dmabuf_mode(&mut self, width: u32, height: u32) -> Result<(), String> {
        let ready = |p: &Self| p.mode == InputMode::Dmabuf && p.hw.is_some();
        if ready(self) {
            return Ok(());
        }
        if !self.dmabuf_refused
            && self.prefer_dmabuf
            && !self.settings.use_cpu
            && self.settings.codec.is_video()
        {
            self.settings.width = align_even(width);
            self.settings.height = align_even(height);
            self.open_encoder(true, true);
            self.dmabuf_refused = !ready(self);
        }
        if ready(self) {
            Ok(())
        } else {
            Err("the pipeline has no zero-copy encoder".into())
        }
    }

    /// The pipeline's [`AppSurface`], brought up the first time one is asked for.
    ///
    /// # Errors
    ///
    /// Where the encode node has no surface, which is not tried again.
    fn surface(&mut self) -> Result<&mut AppSurface, String> {
        if matches!(self.surface, Surface::Untried) {
            self.surface = match AppSurface::open(self.settings.encode_node_index) {
                Ok(surface) => {
                    println!(
                        "[App] Frames are drawn on the GPU at the stream's size (render node {}).",
                        self.settings.encode_node_index.max(0)
                    );
                    Surface::Ready(surface)
                }
                Err(e) => {
                    eprintln!("[App] No GPU surface on the encode node: {e}");
                    Surface::Unavailable
                }
            };
        }
        match &mut self.surface {
            Surface::Ready(surface) => Ok(surface),
            _ => Err("no GPU surface on the encode node".into()),
        }
    }

    /// Encode one host-memory pixel frame (packed RGBA when `rgba` is `true`, BGRA when `false`)
    /// at its own size.
    pub fn push_host(
        &mut self,
        pixels: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        rgba: bool,
        damage: Damage,
    ) -> Vec<EncodedStripe> {
        self.push_host_scaled(pixels, stride, width, height, width, height, rgba, damage)
    }

    /// Encode one host-memory pixel frame (`width` by `height`, rows `stride` bytes apart,
    /// packed RGBA when `rgba` and BGRA otherwise) at `target_width` by `target_height`.
    ///
    /// A hardware session has the GPU surface (`app_surface`) draw the frame at that size on the GPU and
    /// encodes the result as a zero-copy frame (`push_host_on_gpu`). Where there is none, the
    /// frame is scaled on the CPU as the surface samples it (`scale_sharp`), or repacked where
    /// its rows are padded, its size odd, or its byte order not the encoder's, and uploaded to
    /// the hardware encoder or handed to the software one. A frame whose geometry does not fit
    /// the bytes that came with it is dropped before a row is read. A frame pushed with
    /// [`Damage::Unknown`] is compared with the one before by a content hash of its bands, as an
    /// X11 screen is, so a still picture costs no frames whatever the application can tell.
    #[expect(
        clippy::too_many_arguments,
        reason = "the frame's geometry and byte order are the caller's, given as they lie"
    )]
    pub fn push_host_scaled(
        &mut self,
        pixels: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
        rgba: bool,
        damage: Damage,
    ) -> Vec<EncodedStripe> {
        let row = width as usize * 4;
        let rows = height as usize;
        let needed = stride
            .checked_mul(rows.saturating_sub(1))
            .and_then(|n| n.checked_add(row));
        if rows == 0 || stride < row || needed.is_none_or(|n| pixels.len() < n) {
            eprintln!(
                "[App] A {width}x{height} frame does not fit {} bytes at stride {stride}; dropped.",
                pixels.len()
            );
            return Vec::new();
        }
        let damage = if damage == Damage::Unknown {
            crate::pipeline::hash_damage(
                &mut self.damage_bands,
                pixels,
                stride,
                rows,
                self.settings.damage_block_threshold,
                self.settings.damage_block_duration as i32,
            )
        } else {
            damage
        };
        let target_w = align_even(target_width);
        let target_h = align_even(target_height);
        let frame = HostFrame {
            pixels,
            stride,
            width,
            height,
            rgba,
        };
        if let Some(out) = self.push_host_on_gpu(&frame, target_w as u32, target_h as u32, damage) {
            return out;
        }
        self.record_path("host");
        let capture_ns = crate::clock::now_ns();
        if self.mode != (InputMode::Host { rgba }) {
            self.settings.width = target_w;
            self.settings.height = target_h;
            self.open_encoder(false, rgba);
        } else {
            self.reshape(target_w as u32, target_h as u32);
        }

        let (enc_w, enc_h) = (self.settings.width as usize, self.settings.height as usize);
        let (src_w, src_h) = (width as usize, height as usize);
        let scaled = enc_w.abs_diff(src_w) > 1 || enc_h.abs_diff(src_h) > 1;
        let hardware = self.hw.is_some();
        let swap_rb = !hardware && rgba;
        let mut scratch = std::mem::take(&mut self.bgra_scratch);
        let input: &[u8] = if scaled {
            scale_sharp(
                &mut scratch,
                pixels,
                stride,
                src_w,
                src_h,
                enc_w,
                enc_h,
                swap_rb,
            );
            &scratch
        } else if swap_rb || (enc_w, enc_h) != (src_w, src_h) || stride != enc_w * 4 {
            pack_padded(
                &mut scratch,
                pixels,
                stride,
                src_w,
                src_h,
                enc_w,
                enc_h,
                swap_rb,
            );
            &scratch
        } else {
            pixels
        };
        let out = if hardware {
            let frame = HwFrame::Host {
                pixels: input,
                stride: enc_w * 4,
                rgba,
            };
            self.encode_hw(frame, capture_ns, damage)
                .unwrap_or_default()
        } else {
            self.encode_software(input, capture_ns, damage)
        };
        self.bgra_scratch = scratch;
        out
    }

    /// Encode one packed BGRA frame at the session's size on the software encoder.
    fn encode_software(
        &mut self,
        bgra: &[u8],
        capture_ns: i64,
        damage: Damage,
    ) -> Vec<EncodedStripe> {
        let _bound = crate::report::enter(&self.report);
        let (enc_w, enc_h) = (self.settings.width, self.settings.height);
        let requested = self.pending_force_idr;
        let whole = [Rectangle::new((0, 0).into(), (enc_w, enc_h).into())];
        let damage_rects: &[Rectangle<i32, Physical>] = if damage.is_dirty() || requested {
            &whole
        } else {
            &[]
        };
        let encode_start_ns = crate::clock::now_ns();
        let mut out = encode_cpu_from(
            &mut self.stripes,
            bgra,
            None,
            enc_w,
            enc_h,
            damage_rects,
            true,
            &self.settings,
            self.frame_counter,
            false,
            false,
            requested,
        );
        if !out.is_empty() {
            FrameTiming::stamp(&mut out, capture_ns, encode_start_ns);
            self.report.tally(&out);
            self.pending_force_idr = false;
            self.frame_counter = self.frame_counter.wrapping_add(1);
        }
        out
    }

    /// Encode one frame on the hardware session at its size, through the same per-frame
    /// decisions (send or hold, the quantizer, a key frame, the refinement of a still picture)
    /// the X11 and Wayland pipelines take, and count what it sent.
    ///
    /// # Errors
    ///
    /// Where there is no hardware session, or the encode fails; a run of failures rebuilds the
    /// session, then gives the pipeline to the software encoder ([`Self::recover_hw`]).
    fn encode_hw(
        &mut self,
        frame: HwFrame<'_>,
        capture_ns: i64,
        damage: Damage,
    ) -> Result<Vec<EncodedStripe>, String> {
        let _bound = crate::report::enter(&self.report);
        let height = self.settings.height;
        let requested = self.pending_force_idr;
        let enc = self.hw.as_mut().ok_or("no hardware session")?;
        if enc.take_lost_cleanup() {
            self.hw_state.lost_frame();
        }
        let quality = EncoderQuality::of(enc);
        let mut d = decide_hw_fullframe(
            &mut self.hw_state,
            &self.settings,
            self.frame_counter,
            damage,
            false,
            requested,
            quality,
        );
        let bound = enc.rate_bound(self.settings.video_cbr_mode);
        plan_refinement(
            &mut self.hw_state,
            &self.settings,
            &mut d,
            damage,
            None,
            enc.refines(),
            enc.last_quality(),
            bound,
        );
        let fc = u64::from(self.frame_counter);
        if !d.send && !enc.holds_frame() {
            enc.idle();
            return Ok(Vec::new());
        }
        d.prepare(enc);
        let encode_start_ns = crate::clock::now_ns();
        let res = match (d.send, frame) {
            (false, _) => enc.push_held(fc),
            (true, HwFrame::Dmabuf(dmabuf)) => {
                enc.encode_dmabuf_desc(dmabuf, fc, d.target_qp, d.force_idr)
            }
            (
                true,
                HwFrame::Host {
                    pixels,
                    stride,
                    rgba,
                },
            ) => enc.encode_host(pixels, stride, rgba, fc, d.target_qp, d.force_idr),
        };
        let bytes = res.as_ref().map_or(0, Vec::len);
        refinement_coded(
            &mut self.hw_state,
            &self.settings,
            &d,
            EncoderQuality::of(enc),
            (self.frame_counter, enc.last_reference()),
            bytes,
            bound,
            enc.coded_capped(),
        );
        match res {
            Ok(data) => {
                self.hw_error_streak = 0;
                self.hw_rebuilt = false;
                if data.is_empty() {
                    return Ok(Vec::new());
                }
                self.pending_force_idr = false;
                let codec = self.settings.codec;
                let mut out: Vec<EncodedStripe> = enc
                    .delivered_units(data, self.frame_counter)
                    .into_iter()
                    .map(|(data, id, reference)| EncodedStripe {
                        data: Arc::new(data),
                        codec,
                        stripe_y_start: 0,
                        stripe_height: height,
                        frame_id: i32::from(id),
                        timing: FrameTiming::default(),
                        reference,
                    })
                    .collect();
                FrameTiming::stamp(&mut out, capture_ns, encode_start_ns);
                self.report.tally(&out);
                self.frame_counter = self.frame_counter.wrapping_add(1);
                Ok(out)
            }
            Err(e) => {
                if self
                    .hw_error_streak
                    .is_multiple_of(crate::HW_ERROR_RECOVERY_THRESHOLD)
                {
                    eprintln!("[App] Hardware encode failed: {e}");
                }
                self.hw_error_streak = self.hw_error_streak.saturating_add(1);
                if self.hw_error_streak >= crate::HW_ERROR_RECOVERY_THRESHOLD {
                    self.recover_hw();
                }
                Err(e)
            }
        }
    }

    /// Draw a host frame into a dmabuf at the stream's size on the GPU ([`AppSurface`]) and
    /// encode that as a zero-copy frame, as the compositor does a client's buffer.
    ///
    /// Returns `None` where the frame is the host path's to encode: a software session, a
    /// pipeline not asked to prefer dmabufs, a frame the surface failed to draw, or a node or
    /// encoder that took no surface. A surface that fails [`SURFACE_FAILURES`] draws in a row
    /// (a render fence that timed out once, a target the allocator refused during a resize, is
    /// one) is given up, and then not tried again for this pipeline. A failed encode of a drawn frame drops that frame
    /// and leaves the surface in place, as the zero-copy path does.
    fn push_host_on_gpu(
        &mut self,
        frame: &HostFrame<'_>,
        target_width: u32,
        target_height: u32,
        damage: Damage,
    ) -> Option<Vec<EncodedStripe>> {
        if !self.prefer_dmabuf || self.settings.use_cpu || !self.settings.codec.is_video() {
            return None;
        }
        let unchanged = self
            .drawn
            .filter(|d| !damage.is_dirty() && (d.width, d.height) == (target_width, target_height));
        let dmabuf = match unchanged {
            Some(dmabuf) => dmabuf,
            None => {
                let drawn = self.surface().ok()?.draw(
                    frame.pixels,
                    frame.stride,
                    frame.width,
                    frame.height,
                    frame.rgba,
                    target_width,
                    target_height,
                );
                match drawn {
                    Ok(dmabuf) => dmabuf,
                    Err(e) => {
                        self.drawn = None;
                        self.surface_failures += 1;
                        if self.surface_failures >= SURFACE_FAILURES {
                            eprintln!(
                                "[App] The GPU surface failed {SURFACE_FAILURES} times in a row, frames are scaled on the CPU: {e}"
                            );
                            self.surface = Surface::Unavailable;
                        }
                        return None;
                    }
                }
            }
        };
        self.drawn = Some(dmabuf);
        self.surface_failures = 0;
        let out = self.encode_dmabuf(&dmabuf, target_width, target_height, damage);
        self.record_path("surface");
        match out {
            Ok(out) => Some(out),
            Err(_) if self.mode == InputMode::Dmabuf && self.hw.is_some() => Some(Vec::new()),
            Err(e) => {
                eprintln!("[App] The encoder takes no dmabuf, frames are scaled on the CPU: {e}");
                self.surface = Surface::Unavailable;
                self.drawn = None;
                None
            }
        }
    }

    fn recover_hw(&mut self) {
        self.hw_error_streak = 0;
        let host_rgba = match self.mode {
            InputMode::Host { rgba } => rgba,
            InputMode::Dmabuf => true,
        };
        if self.hw_rebuilt {
            eprintln!(
                "[App] HW encoder unrecoverable; demoting to software encoding ({}).",
                encoders::software_library(self.settings.codec)
            );
            self.settings.use_cpu = true;
            self.open_encoder(false, host_rgba);
            crate::report::encoder_reason(
                "the hardware encoder failed repeatedly and was given up",
            );
        } else {
            eprintln!("[App] rebuilding HW encoder after repeated encode errors.");
            self.hw_rebuilt = true;
            let want_dmabuf = self.mode == InputMode::Dmabuf;
            self.open_encoder(want_dmabuf, host_rgba);
        }
    }
}

/// Copy `src_w x src_h` pixels (row stride `src_stride`) into tightly packed `dst_w x dst_h`
/// rows, optionally swapping R and B channels (`swap_rb` for RGBA -> BGRA) and repeating the
/// last pixel/row into any 1-pixel even-alignment padding.
#[allow(clippy::too_many_arguments)]
fn pack_padded(
    dst: &mut Vec<u8>,
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    swap_rb: bool,
) {
    let dst_stride = dst_w * 4;
    dst.resize(dst_stride * dst_h, 0);
    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);
    for y in 0..copy_h {
        let srow = &src[y * src_stride..y * src_stride + copy_w * 4];
        let drow = &mut dst[y * dst_stride..y * dst_stride + dst_stride];
        if swap_rb {
            for (d, s) in drow[..copy_w * 4]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(srow.as_chunks::<4>().0)
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        } else {
            drow[..copy_w * 4].copy_from_slice(srow);
        }
        if dst_w > copy_w && copy_w > 0 {
            let last = [
                drow[(copy_w - 1) * 4],
                drow[(copy_w - 1) * 4 + 1],
                drow[(copy_w - 1) * 4 + 2],
                drow[(copy_w - 1) * 4 + 3],
            ];
            for px in drow[copy_w * 4..].as_chunks_mut::<4>().0 {
                px.copy_from_slice(&last);
            }
        }
    }
    if dst_h > copy_h && copy_h > 0 {
        let last_start = (copy_h - 1) * dst_stride;
        for y in copy_h..dst_h {
            let dst_start = y * dst_stride;
            dst.copy_within(last_start..last_start + dst_stride, dst_start);
        }
    }
}

/// Where an output pixel on one axis samples the source: the two source pixels it lies between
/// and the 8-bit weight of the second.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Tap {
    first: usize,
    second: usize,
    weight: u32,
}

/// The taps of `dst` output pixels over `src` source pixels, sampled the way [`AppSurface`]
/// draws: the source repeated to the largest whole multiple that fits, then that sampled
/// linearly to `dst`. A whole multiple is a repeat alone (every weight 0), and two neighbors
/// of the multiple that repeat one source pixel blend nothing.
fn sharp_taps(src: usize, dst: usize) -> Vec<Tap> {
    let factor = (dst / src).max(1);
    let middle = src * factor;
    let last = middle - 1;
    (0..dst)
        .map(|d| {
            let at =
                (((d as f64) + 0.5) * (middle as f64) / (dst as f64) - 0.5).clamp(0.0, last as f64);
            let m0 = at.floor() as usize;
            let m1 = (m0 + 1).min(last);
            let (first, second) = (m0 / factor, m1 / factor);
            let weight = if first == second {
                0
            } else {
                ((at - m0 as f64) * 256.0).round() as u32
            };
            Tap {
                first,
                second: if weight == 0 { first } else { second },
                weight,
            }
        })
        .collect()
}

/// Scale `src_w x src_h` 4-byte pixels (row stride `src_stride`) into tightly packed
/// `dst_w x dst_h` pixels as [`AppSurface`] draws them on the GPU, swapping R and B where
/// `swap_rb` asks: a whole multiple keeps every pixel's hard edges, and only the scale left over
/// is blended.
///
/// The work is a row per distinct source sampling, not a pass over every output pixel: an output
/// row that samples the rows the one before did is a copy of it, so a whole multiple costs about
/// the writing of the output.
#[expect(
    clippy::too_many_arguments,
    reason = "the frame's geometry and byte order travel as the push API takes them"
)]
fn scale_sharp(
    dst: &mut Vec<u8>,
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    swap_rb: bool,
) {
    let dst_stride = dst_w * 4;
    dst.resize(dst_stride * dst_h, 0);
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let columns = sharp_taps(src_w, dst_w);
    let rows = sharp_taps(src_h, dst_h);
    let order: [usize; 4] = if swap_rb { [2, 1, 0, 3] } else { [0, 1, 2, 3] };
    let across = |out: &mut [u8], y: usize| {
        let line = &src[y * src_stride..y * src_stride + src_w * 4];
        for (px, tap) in out.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            let a = &line[tap.first * 4..tap.first * 4 + 4];
            if tap.weight == 0 {
                for (c, &from) in order.iter().enumerate() {
                    px[c] = a[from];
                }
            } else {
                let b = &line[tap.second * 4..tap.second * 4 + 4];
                let (wa, wb) = (256 - tap.weight, tap.weight);
                for (c, &from) in order.iter().enumerate() {
                    px[c] = ((u32::from(a[from]) * wa + u32::from(b[from]) * wb + 128) >> 8) as u8;
                }
            }
        }
    };
    let mut upper = vec![0u8; dst_stride];
    let mut lower = vec![0u8; dst_stride];
    let mut cached: (Option<usize>, Option<usize>) = (None, None);
    let mut previous: Option<Tap> = None;
    for (dy, tap) in rows.iter().enumerate() {
        let (done, rest) = dst.split_at_mut(dy * dst_stride);
        let out = &mut rest[..dst_stride];
        if previous == Some(*tap) {
            out.copy_from_slice(&done[(dy - 1) * dst_stride..]);
            continue;
        }
        previous = Some(*tap);
        if cached.0 != Some(tap.first) {
            if cached.1 == Some(tap.first) {
                std::mem::swap(&mut upper, &mut lower);
                cached = (cached.1, cached.0);
            } else {
                across(&mut upper, tap.first);
                cached.0 = Some(tap.first);
            }
        }
        if tap.weight == 0 {
            out.copy_from_slice(&upper);
            continue;
        }
        if cached.1 != Some(tap.second) {
            across(&mut lower, tap.second);
            cached.1 = Some(tap.second);
        }
        let (wa, wb) = (256 - tap.weight, tap.weight);
        for ((o, &a), &b) in out.iter_mut().zip(&upper).zip(&lower) {
            *o = ((u32::from(a) * wa + u32::from(b) * wb + 128) >> 8) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;
    use crate::encoders::dmabuf::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR};

    fn test_rgba(w: usize, h: usize, seed: u8) -> Vec<u8> {
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                out[i] = ((x as u8).wrapping_add(seed)).wrapping_mul(3);
                out[i + 1] = ((y as u8).wrapping_add(seed)).wrapping_mul(5);
                out[i + 2] = ((x ^ y) as u8).wrapping_add(seed);
                out[i + 3] = 255;
            }
        }
        out
    }

    #[test]
    fn cpu_host_pipeline_encodes_rgba_and_resizes_dynamically() {
        let settings = CaptureSettings {
            width: 320,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        assert!(!pipe.is_hardware());
        assert!(!pipe.supports_dmabuf());

        let f0 = test_rgba(320, 240, 1);
        let stripes0 = pipe.push_host(&f0, 320 * 4, 320, 240, true, Damage::Area(1.0));
        assert_eq!(stripes0.len(), 1);
        assert_eq!(stripes0[0].data[0], 0x04);
        assert_eq!(
            u16::from_be_bytes([stripes0[0].data[6], stripes0[0].data[7]]),
            320
        );
        assert_eq!(
            u16::from_be_bytes([stripes0[0].data[8], stripes0[0].data[9]]),
            240
        );
        assert!(stripes0[0].timing.capture_ns > 0);
        assert!(stripes0[0].timing.encode_end_ns >= stripes0[0].timing.encode_start_ns);
        let stats = pipe.stream_stats();
        assert_eq!(stats.totals.frames, 1);
        assert!(stats.totals.bytes > 0);

        // Aspect-ratio host scaling (e.g. NES 256x240 -> 320x240 square-pixel 4:3).
        let nes = test_rgba(256, 240, 9);
        let scaled =
            pipe.push_host_scaled(&nes, 256 * 4, 256, 240, 320, 240, true, Damage::Area(1.0));
        assert_eq!(scaled.len(), 1);
        assert_eq!(
            u16::from_be_bytes([scaled[0].data[6], scaled[0].data[7]]),
            320
        );
        assert_eq!(
            u16::from_be_bytes([scaled[0].data[8], scaled[0].data[9]]),
            240
        );

        // Dynamic scale jump (e.g. 1x -> 2x).
        let f1 = test_rgba(640, 480, 2);
        let stripes1 = pipe.push_host(&f1, 640 * 4, 640, 480, true, Damage::Area(1.0));
        assert_eq!(stripes1.len(), 1);
        assert_eq!(stripes1[0].data[0], 0x04);
        assert_eq!(
            u16::from_be_bytes([stripes1[0].data[6], stripes1[0].data[7]]),
            640
        );
        assert_eq!(
            u16::from_be_bytes([stripes1[0].data[8], stripes1[0].data[9]]),
            480
        );
    }

    #[test]
    fn odd_dimensions_pad_cleanly_for_h264() {
        let settings = CaptureSettings {
            width: 256,
            height: 224,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        let odd = test_rgba(255, 223, 7);
        let stripes = pipe.push_host(&odd, 255 * 4, 255, 223, true, Damage::Area(1.0));
        assert_eq!(stripes.len(), 1);
        assert_eq!(pipe.dimensions(), (256, 224));
    }

    /// Zero-copy dmabufs encode at their own size, the session following them through a
    /// resize, and a non-square frame is scaled to the size asked for on the GPU.
    #[test]
    #[ignore = "needs a render node with a zero-copy hardware H.264 encoder"]
    fn gpu_dmabuf_zero_copy_encodes_and_resizes() {
        let file = File::options()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
            .expect("renderD128");
        let gbm = gbm::Device::new(file).expect("a GBM device on renderD128");

        let settings = CaptureSettings {
            width: 640,
            height: 480,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        assert!(pipe.supports_dmabuf(), "a zero-copy encoder on renderD128");
        assert!(pipe.is_hardware());

        let bo1 = gbm
            .create_buffer_object::<()>(
                640,
                480,
                gbm::Format::Abgr8888,
                gbm::BufferObjectFlags::RENDERING | gbm::BufferObjectFlags::LINEAR,
            )
            .expect("create 640x480 linear GBM BO");
        let fd1 = bo1.fd().expect("export 640x480 dmabuf");
        let desc1 = DmabufDesc::single_plane(
            640,
            480,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_MOD_LINEAR,
            fd1.as_raw_fd(),
            bo1.offset(0),
            bo1.stride_for_plane(0),
        );
        let stripes1 = pipe
            .push_dmabuf(&desc1, Damage::Area(1.0))
            .expect("zero-copy 640x480 dmabuf encode");
        assert_eq!(stripes1.len(), 1);
        assert_eq!(stripes1[0].data[0], 0x04);
        assert_eq!(
            u16::from_be_bytes([stripes1[0].data[6], stripes1[0].data[7]]),
            640
        );
        assert_eq!(
            u16::from_be_bytes([stripes1[0].data[8], stripes1[0].data[9]]),
            480
        );

        // Resize dynamically to 1280x960 (2x scale) and encode another zero-copy DMA-BUF.
        let bo2 = gbm
            .create_buffer_object::<()>(
                1280,
                960,
                gbm::Format::Abgr8888,
                gbm::BufferObjectFlags::RENDERING | gbm::BufferObjectFlags::LINEAR,
            )
            .expect("create 1280x960 linear GBM BO");
        let fd2 = bo2.fd().expect("export 1280x960 dmabuf");
        let desc2 = DmabufDesc::single_plane(
            1280,
            960,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_MOD_LINEAR,
            fd2.as_raw_fd(),
            bo2.offset(0),
            bo2.stride_for_plane(0),
        );
        let stripes2 = pipe
            .push_dmabuf(&desc2, Damage::Area(1.0))
            .expect("zero-copy 1280x960 dmabuf encode after resize");
        assert_eq!(stripes2.len(), 1);
        assert_eq!(stripes2[0].data[0], 0x04);
        assert_eq!(
            u16::from_be_bytes([stripes2[0].data[6], stripes2[0].data[7]]),
            1280
        );
        assert_eq!(
            u16::from_be_bytes([stripes2[0].data[8], stripes2[0].data[9]]),
            960
        );
        assert!(stripes2[0].timing.capture_ns > 0);
        assert!(stripes2[0].timing.encode_end_ns >= stripes2[0].timing.encode_start_ns);

        // Zero-copy VA-API VPP aspect scaling (e.g. N64 576x213 -> 576x428 4:3; 576*4 = 2304 is
        // 64-byte pitch aligned as required by Intel iHD VA-API linear imports).
        let bo3 = gbm
            .create_buffer_object::<()>(
                576,
                213,
                gbm::Format::Abgr8888,
                gbm::BufferObjectFlags::RENDERING | gbm::BufferObjectFlags::LINEAR,
            )
            .expect("create 576x213 linear GBM BO");
        let fd3 = bo3.fd().expect("export 576x213 dmabuf");
        let desc3 = DmabufDesc::single_plane(
            576,
            213,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_MOD_LINEAR,
            fd3.as_raw_fd(),
            bo3.offset(0),
            bo3.stride_for_plane(0),
        );
        let stripes3 = pipe
            .push_dmabuf_scaled(&desc3, 576, 428, Damage::Area(1.0))
            .expect("zero-copy VPP scaled 576x213 -> 576x428 dmabuf encode");
        assert_eq!(stripes3.len(), 1);
        assert_eq!(
            u16::from_be_bytes([stripes3[0].data[6], stripes3[0].data[7]]),
            576
        );
        assert_eq!(
            u16::from_be_bytes([stripes3[0].data[8], stripes3[0].data[9]]),
            428
        );
        assert!(pipe.stream_stats().totals.frames >= 3);
    }

    /// Packs a `width` by `height` frame whose top-left quadrant is `corner` and the rest
    /// `rest`, each given as R, G, B in the byte order `rgba` names.
    fn quadrant_frame(
        width: usize,
        height: usize,
        corner: [u8; 3],
        rest: [u8; 3],
        rgba: bool,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                let [r, g, b] = if x < width / 2 && y < height / 2 {
                    corner
                } else {
                    rest
                };
                if rgba {
                    out.extend_from_slice(&[r, g, b, 255]);
                } else {
                    out.extend_from_slice(&[b, g, r, 255]);
                }
            }
        }
        out
    }

    /// Decodes the one H.264 frame `stripes` carry and returns its luma plane and width.
    fn decoded_luma(stripes: &[EncodedStripe]) -> (Vec<u8>, usize, usize) {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        assert_eq!(stripes.len(), 1);
        let mut decoder = VideoDecoder::new(Codec::H264).expect("H.264 decoder");
        let payload = &stripes[0].data[crate::encoders::VIDEO_HEADER_LEN..];
        assert!(
            decoder.decode(payload).expect("decode"),
            "the key frame decodes alone"
        );
        let frame = decoder.frame().expect("a decoded picture");
        let mut luma = Vec::with_capacity(frame.width * frame.height);
        for row in 0..frame.height {
            luma.extend_from_slice(
                &frame.y[row * frame.y_stride..row * frame.y_stride + frame.width],
            );
        }
        (luma, frame.width, frame.height)
    }

    /// A host frame a hardware session takes is drawn on the GPU at the size asked for, upright,
    /// in the byte order it was handed in, with hard edges at a whole multiple.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder"]
    fn gpu_dmabuf_host_frames_are_drawn_upright_at_the_size_asked_for() {
        let settings = CaptureSettings {
            width: 256,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        assert!(pipe.is_hardware(), "a hardware encoder on renderD128");
        for (rgba, corner, expected) in [(true, [255, 0, 0], 63u8), (false, [0, 0, 255], 32u8)] {
            let frame = quadrant_frame(256, 240, corner, [255, 255, 255], rgba);
            pipe.request_idr();
            let stripes =
                pipe.push_host_scaled(&frame, 256 * 4, 256, 240, 768, 720, rgba, Damage::Area(1.0));
            assert!(
                matches!(pipe.surface, Surface::Ready(_)),
                "the GPU surface drew it"
            );
            let (luma, width, height) = decoded_luma(&stripes);
            assert_eq!((width, height), (768, 720));
            let at = |x: usize, y: usize| luma[y * width + x];
            assert!(
                at(100, 100).abs_diff(expected) <= 6,
                "corner {} for {expected}",
                at(100, 100)
            );
            assert!(at(600, 600) >= 228, "rest {}", at(600, 600));
            assert!(
                at(100, 600) >= 228,
                "bottom-left {} is not the corner: upright",
                at(100, 600)
            );
            assert!(
                at(372, 100).abs_diff(expected) <= 6,
                "the edge column at 3x stays the corner's"
            );
            assert!(at(396, 100) >= 228, "past the edge at 3x is the rest's");
        }
    }

    /// A target that is no whole multiple (a non-square pixel corrected to square pixels) is
    /// drawn upright at that size, the leftover scale smoothed over the whole multiple under it.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder"]
    fn gpu_dmabuf_host_frames_take_an_aspect_correction_beyond_a_whole_multiple() {
        let settings = CaptureSettings {
            width: 256,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        assert!(pipe.is_hardware(), "a hardware encoder on renderD128");
        let frame = quadrant_frame(256, 240, [255, 0, 0], [255, 255, 255], true);
        for (w, h) in [(320, 240), (960, 720)] {
            pipe.request_idr();
            let stripes =
                pipe.push_host_scaled(&frame, 256 * 4, 256, 240, w, h, true, Damage::Area(1.0));
            assert!(
                matches!(pipe.surface, Surface::Ready(_)),
                "the GPU surface drew it"
            );
            let (luma, width, height) = decoded_luma(&stripes);
            assert_eq!((width, height), (w as usize, h as usize));
            let at = |x: usize, y: usize| luma[y * width + x];
            let (qx, qy) = (width / 4, height / 4);
            assert!(at(qx, qy).abs_diff(63) <= 6, "corner {}", at(qx, qy));
            assert!(
                at(3 * qx, qy) >= 228,
                "right of the corner {}",
                at(3 * qx, qy)
            );
            assert!(at(qx, 3 * qy) >= 228, "below the corner {}", at(qx, 3 * qy));
        }
    }

    /// Prints the process CPU time a 256x240 host frame costs at each stream size, drawn on the
    /// GPU and, for comparison, scaled on the CPU and uploaded at the stream's size.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder; prints a measurement"]
    fn gpu_bench_host_frame_scaling() {
        fn cpu_seconds() -> f64 {
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: getrusage writes the struct it is handed and nothing else.
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
            let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            tv(usage.ru_utime) + tv(usage.ru_stime)
        }
        let frames = 600;
        let frame = test_rgba(256, 240, 7);
        for gpu in [true, false] {
            for (w, h) in [(320u32, 240u32), (960, 720), (1280, 960), (1920, 1440)] {
                let settings = CaptureSettings {
                    width: 256,
                    height: 240,
                    target_fps: 60.0,
                    codec: Codec::H264,
                    use_cpu: false,
                    encode_node_index: 0,
                    video_streaming_mode: true,
                    ..Default::default()
                };
                let mut pipe = AppPipeline::new(settings, true);
                if !gpu {
                    pipe.surface = Surface::Unavailable;
                }
                pipe.push_host_scaled(&frame, 256 * 4, 256, 240, w, h, true, Damage::Area(1.0));
                let start_cpu = cpu_seconds();
                let start = std::time::Instant::now();
                for i in 0..frames {
                    let f = test_rgba(256, 240, i as u8);
                    pipe.push_host_scaled(&f, 256 * 4, 256, 240, w, h, true, Damage::Area(1.0));
                }
                let cpu_ms = (cpu_seconds() - start_cpu) * 1000.0 / f64::from(frames);
                let wall_ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
                println!(
                    "{} 256x240 -> {w}x{h}: {cpu_ms:.3} ms CPU, {wall_ms:.3} ms wall a frame",
                    if gpu { "GPU surface " } else { "CPU scale   " }
                );
            }
        }
    }

    /// A whole multiple repeats every source pixel into a block of its own, with nothing blended.
    #[test]
    fn a_whole_multiple_repeats_each_pixel_into_a_block() {
        let src = test_rgba(5, 3, 9);
        let mut out = Vec::new();
        scale_sharp(&mut out, &src, 5 * 4, 5, 3, 20, 9, false);
        for y in 0..9 {
            for x in 0..20 {
                let o = (y * 20 + x) * 4;
                let i = ((y / 3) * 5 + x / 4) * 4;
                assert_eq!(&out[o..o + 4], &src[i..i + 4], "({x}, {y})");
            }
        }
    }

    /// What a whole multiple leaves over is blended only where two source pixels meet: an NES
    /// frame at 960 columns, 1.25 output columns to a column of its 3x multiple, blends at most
    /// two columns at each of its 255 inner edges and leaves the rest of every pixel solid.
    #[test]
    fn the_scale_left_over_blends_only_at_pixel_edges() {
        let taps = sharp_taps(256, 960);
        let blended = taps.iter().filter(|t| t.weight != 0).count();
        assert!(blended <= 2 * 255, "{blended} blended columns");
        assert!(
            blended < 960 / 2,
            "most columns are solid: {blended} blended"
        );
        for pair in taps.windows(2) {
            assert!(pair[1].first >= pair[0].first, "columns run in order");
        }
        for tap in taps.iter().filter(|t| t.weight != 0) {
            assert_eq!(tap.second, tap.first + 1, "a blend joins neighbors");
        }
        assert!(
            sharp_taps(240, 720).iter().all(|t| t.weight == 0),
            "3x is a repeat alone"
        );
    }

    /// The software path draws a host frame at a whole multiple with hard edges and swaps
    /// RGBA into the BGRA it encodes, as the GPU surface does.
    #[test]
    fn cpu_host_frames_keep_hard_edges_at_a_whole_multiple() {
        let settings = CaptureSettings {
            width: 256,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        let frame = quadrant_frame(256, 240, [255, 0, 0], [255, 255, 255], true);
        let stripes =
            pipe.push_host_scaled(&frame, 256 * 4, 256, 240, 768, 720, true, Damage::Area(1.0));
        let (luma, width, height) = decoded_luma(&stripes);
        assert_eq!((width, height), (768, 720));
        let at = |x: usize, y: usize| luma[y * width + x];
        assert!(at(100, 100).abs_diff(63) <= 6, "corner {}", at(100, 100));
        assert!(at(100, 600) >= 228, "bottom-left {}", at(100, 600));
        assert!(
            at(380, 100).abs_diff(63) <= 6,
            "the edge column at 3x stays the corner's"
        );
        assert!(at(388, 100) >= 228, "past the edge at 3x is the rest's");
    }

    /// Prints the process CPU time a 256x240 host frame costs the software H.264 session at
    /// each stream size, and the scale alone.
    #[test]
    #[ignore = "prints a measurement"]
    fn bench_software_host_frame_scaling() {
        fn cpu_seconds() -> f64 {
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: getrusage writes the struct it is handed and nothing else.
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
            let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            tv(usage.ru_utime) + tv(usage.ru_stime)
        }
        let frames = 300;
        let sources: Vec<Vec<u8>> = (0..8).map(|i| test_rgba(256, 240, i)).collect();
        for (w, h) in [(320u32, 240u32), (960, 720), (1280, 960), (1920, 1440)] {
            let mut scratch = Vec::new();
            let start = std::time::Instant::now();
            for i in 0..frames {
                scale_sharp(
                    &mut scratch,
                    &sources[i % 8],
                    256 * 4,
                    256,
                    240,
                    w as usize,
                    h as usize,
                    true,
                );
                std::hint::black_box(&scratch);
            }
            let scale_ms = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            let settings = CaptureSettings {
                width: 256,
                height: 240,
                target_fps: 60.0,
                codec: Codec::H264,
                use_cpu: true,
                video_streaming_mode: true,
                ..Default::default()
            };
            let mut pipe = AppPipeline::new(settings, false);
            pipe.push_host_scaled(
                &sources[0],
                256 * 4,
                256,
                240,
                w,
                h,
                true,
                Damage::Area(1.0),
            );
            let start_cpu = cpu_seconds();
            for i in 0..frames {
                pipe.push_host_scaled(
                    &sources[i % 8],
                    256 * 4,
                    256,
                    240,
                    w,
                    h,
                    true,
                    Damage::Area(1.0),
                );
            }
            let cpu_ms = (cpu_seconds() - start_cpu) * 1000.0 / frames as f64;
            println!(
                "x264 256x240 -> {w}x{h}: scale {scale_ms:.3} ms, whole frame {cpu_ms:.3} ms CPU"
            );
        }
    }

    /// A dmabuf of another size than the stream (a 3D core at a raised internal scale) is read
    /// whole and scaled to the stream's size, not cut to the stream's size from its corner.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder"]
    fn gpu_dmabuf_frames_of_another_size_are_scaled_whole() {
        let mut surface = AppSurface::open(0).expect("a GPU surface on renderD128");
        let frame = quadrant_frame(1152, 426, [255, 0, 0], [255, 255, 255], true);
        let dmabuf = surface
            .draw(&frame, 1152 * 4, 1152, 426, true, 1152, 426)
            .expect("the frame drawn into a dmabuf");
        let settings = CaptureSettings {
            width: 768,
            height: 720,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        assert!(pipe.supports_dmabuf(), "a zero-copy encoder on renderD128");
        pipe.request_idr();
        let stripes = pipe
            .push_dmabuf_scaled(&dmabuf, 768, 720, Damage::Area(1.0))
            .expect("encoded");
        let (luma, width, height) = decoded_luma(&stripes);
        assert_eq!((width, height), (768, 720));
        let at = |x: usize, y: usize| luma[y * width + x];
        assert!(at(100, 100).abs_diff(63) <= 8, "corner {}", at(100, 100));
        assert!(
            at(500, 100) >= 225,
            "the right half of the frame reaches the right half: {}",
            at(500, 100)
        );
        assert!(
            at(100, 600) >= 225,
            "the bottom half reaches the bottom half: {}",
            at(100, 600)
        );
        assert!(
            at(700, 650) >= 225,
            "the far corner is the frame's: {}",
            at(700, 650)
        );
    }

    /// The surface draws an application's dmabuf whole at another size, as it does for an
    /// encoder that encodes the buffer it is given (NVENC), and the drawing encodes upright.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder"]
    fn gpu_dmabuf_the_surface_draws_a_dmabuf_whole_at_another_size() {
        let mut surface = AppSurface::open(0).expect("a GPU surface on renderD128");
        let frame = quadrant_frame(1152, 426, [255, 0, 0], [255, 255, 255], true);
        let source = surface
            .draw(&frame, 1152 * 4, 1152, 426, true, 1152, 426)
            .expect("the frame drawn into a dmabuf");
        let mut other = AppSurface::open(0).expect("a second GPU surface");
        let drawn = other
            .draw_dmabuf(&source, 768, 720)
            .expect("the dmabuf drawn at 768x720");
        assert_eq!((drawn.width, drawn.height), (768, 720));
        let settings = CaptureSettings {
            width: 768,
            height: 720,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        pipe.request_idr();
        let stripes = pipe
            .push_dmabuf(&drawn, Damage::Area(1.0))
            .expect("encoded");
        let (luma, width, _) = decoded_luma(&stripes);
        let at = |x: usize, y: usize| luma[y * width + x];
        assert!(at(100, 100).abs_diff(63) <= 8, "corner {}", at(100, 100));
        assert!(at(500, 100) >= 225, "right half {}", at(500, 100));
        assert!(at(100, 600) >= 225, "bottom half {}", at(100, 600));
    }

    /// A host frame that changed nothing sends nothing once the picture is out, on the GPU
    /// surface as on the software path.
    #[test]
    #[ignore = "needs a render node with a hardware H.264 encoder"]
    fn gpu_dmabuf_a_still_host_frame_sends_nothing() {
        for video_cbr_mode in [false, true] {
            still_host_frames_settle(video_cbr_mode);
        }
    }

    /// One host frame at 60 fps for as long as the encoder's cleanup flows at most
    /// (`pipeline::cleanup_frames`) and two seconds more, the last of which sends nothing.
    fn still_host_frames_settle(video_cbr_mode: bool) {
        let settings = CaptureSettings {
            width: 256,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: 0,
            video_cbr_mode,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        let frame = test_rgba(256, 240, 3);
        let first = pipe.push_host_scaled(
            &frame,
            256 * 4,
            256,
            240,
            1024,
            960,
            true,
            Damage::Area(1.0),
        );
        assert_eq!(first.len(), 1, "the first frame goes");
        let encoder = EncoderQuality::of(pipe.hw.as_ref().expect("a hardware session"));
        let frames = crate::pipeline::cleanup_frames(&pipe.settings, encoder) + 120;
        let sent: Vec<usize> = (0..frames)
            .map(|_| {
                std::thread::sleep(std::time::Duration::from_micros(16_667));
                pipe.push_host_scaled(&frame, 256 * 4, 256, 240, 1024, 960, true, Damage::None)
                    .iter()
                    .map(|s| s.data.len())
                    .sum()
            })
            .collect();
        let per_second: Vec<usize> = sent.chunks(60).map(|c| c.iter().sum()).collect();
        eprintln!(
            "cbr {video_cbr_mode}: bytes sent each second of a still picture: {per_second:?}"
        );
        assert_eq!(
            per_second.last(),
            Some(&0),
            "a still picture settles to nothing sent"
        );
    }

    /// A dmabuf the surface could not read has already taken the surface's last target, so the
    /// still host frame after it is drawn again rather than encoded from the target given up,
    /// whose descriptor is closed by then or another file's.
    #[test]
    #[ignore = "needs a render node with NVENC, which has the surface scale a dmabuf"]
    fn gpu_dmabuf_a_refused_dmabuf_leaves_no_drawn_frame_behind() {
        let settings = CaptureSettings {
            width: 320,
            height: 240,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: false,
            encode_node_index: std::env::var("PIXELFLUX_TEST_RENDER_NODE")
                .ok()
                .and_then(|node| node.parse().ok())
                .unwrap_or(0),
            video_streaming_mode: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        let frame = test_rgba(320, 240, 3);
        let sent = pipe.push_host(&frame, 320 * 4, 320, 240, true, Damage::Area(1.0));
        assert_eq!(sent.len(), 1, "the frame goes");
        assert!(pipe.drawn.is_some(), "drawn on the GPU");
        let file = tempfile::tempfile().expect("a file that is no dmabuf");
        let bogus = DmabufDesc::single_plane(
            64,
            64,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_MOD_LINEAR,
            file.as_raw_fd(),
            0,
            256,
        );
        assert!(
            pipe.push_dmabuf_scaled(&bogus, 640, 480, Damage::Area(1.0))
                .is_err()
        );
        if let Some(drawn) = pipe.drawn {
            // SAFETY: a query of a descriptor's flags, whether it is open or not.
            let flags = unsafe { libc::fcntl(drawn.planes[0].fd, libc::F_GETFD) };
            assert!(flags >= 0, "the frame kept for a still picture is closed");
        }
    }

    /// Settings that name another encode node have the GPU surface brought up there: one that
    /// came up, or did not, on the node before says nothing of it.
    #[test]
    fn another_encode_node_gets_a_surface_of_its_own() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            codec: Codec::H264,
            use_cpu: true,
            encode_node_index: 98,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings.clone(), true);
        assert!(pipe.surface().is_err(), "no such node");
        assert!(matches!(pipe.surface, Surface::Unavailable));
        let mut other = settings;
        other.encode_node_index = 99;
        pipe.reconfigure(other, true);
        assert!(matches!(pipe.surface, Surface::Untried));
    }

    /// A frame whose rows do not fit the bytes handed with it is dropped, not read past.
    #[test]
    fn a_frame_shorter_than_its_geometry_is_dropped() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        let short = vec![0u8; 64 * 63 * 4];
        assert!(
            pipe.push_host_scaled(&short, 64 * 4, 64, 64, 128, 128, true, Damage::Area(1.0))
                .is_empty()
        );
        assert!(
            pipe.push_host(&short, 60 * 4, 64, 63, true, Damage::Area(1.0))
                .is_empty()
        );
    }

    /// A restart that brings back the running settings, or changes only what a session takes
    /// live, keeps the encoder; one that changes the codec reopens it.
    #[test]
    fn a_restart_reopens_the_encoder_only_for_what_it_cannot_take_live() {
        let asked = CaptureSettings {
            width: 640,
            height: 480,
            codec: Codec::H264,
            video_bitrate_kbps: 8000,
            ..Default::default()
        };
        let mut live = asked.clone();
        live.width = 1440;
        live.height = 1080;
        live.video_bitrate_kbps = 2000;
        live.video_link_kbps = 3000;
        live.video_crf = 30;
        live.target_fps = 30.0;
        assert!(!restart_changes(&asked, &live));
        let mut other = asked.clone();
        other.codec = Codec::Av1;
        assert!(restart_changes(&asked, &other));
        let mut cpu = asked.clone();
        cpu.use_cpu = true;
        assert!(restart_changes(&asked, &cpu));
    }

    /// A frame pushed as `Damage::Unknown` that changed nothing sends nothing once the picture
    /// is out: the pipeline compares it with the frame before.
    #[test]
    fn an_unknown_damage_frame_that_changed_nothing_is_not_sent() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        let frame = test_rgba(64, 64, 5);
        assert!(
            !pipe
                .push_host(&frame, 64 * 4, 64, 64, true, Damage::Unknown)
                .is_empty()
        );
        assert!(
            pipe.push_host(&frame, 64 * 4, 64, 64, true, Damage::Unknown)
                .is_empty()
        );
        let other = test_rgba(64, 64, 6);
        assert!(
            !pipe
                .push_host(&other, 64 * 4, 64, 64, true, Damage::Unknown)
                .is_empty()
        );
    }

    /// A software pipeline refuses a dmabuf at once, frame after frame, without reopening its
    /// encoder for each.
    #[test]
    fn a_pipeline_with_no_zero_copy_encoder_refuses_dmabufs_at_once() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, true);
        let desc = DmabufDesc::single_plane(
            64,
            64,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_MOD_LINEAR,
            -1,
            0,
            256,
        );
        for _ in 0..3 {
            assert!(pipe.push_dmabuf(&desc, Damage::Area(1.0)).is_err());
        }
        assert_eq!(pipe.frame_counter, 0);
    }

    /// CBR encoding with desktop cleanup disabled and spatial AQ enabled encodes motion frames
    /// cleanly on the software encoder and stays quiet on repeated identical frames.
    #[test]
    fn cbr_without_cleanup_and_spatial_aq_encodes_and_skips_still_frames() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            codec: Codec::H264,
            use_cpu: true,
            video_cbr_mode: true,
            video_cbr_cleanup: false,
            use_paint_over_quality: false,
            video_spatial_aq: true,
            video_bitrate_kbps: 2000,
            ..Default::default()
        };
        let mut pipe = AppPipeline::new(settings, false);
        let frame = test_rgba(64, 64, 9);
        assert!(
            !pipe
                .push_host(&frame, 64 * 4, 64, 64, true, Damage::Area(1.0))
                .is_empty()
        );
        // Repeated unchanged frames must not trigger desktop CBR cleanup bursts.
        for _ in 0..20 {
            assert!(
                pipe.push_host(&frame, 64 * 4, 64, 64, true, Damage::None)
                    .is_empty()
            );
        }
        let next = test_rgba(64, 64, 17);
        assert!(
            !pipe
                .push_host(&next, 64 * 4, 64, 64, true, Damage::Area(1.0))
                .is_empty()
        );
    }
}
