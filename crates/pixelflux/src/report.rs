/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a capture streams and how it got there, for the caller to show its user: the capture
//! path and whether it is zero-copy, the encoder and whether it is hardware, the GPU behind
//! it, and the reason a faster path was declined. The same facts the tagged log lines state,
//! kept as values so nobody has to read a log to learn them.
//!
//! A capture's decisions are spread over three backends and the shared encoder ladder, each
//! made on the thread that owns the capture being built, so the report a decision lands in is
//! the one bound to the deciding thread ([`enter`]) rather than an argument threaded through
//! every site. A decision made with no report bound, as in a test or a probe, records nothing.
//!
//! Counters are relaxed atomics tallied once per delivered frame and read only when the
//! caller asks, so a capture nobody inspects pays for a few additions and nothing else. The
//! extremes of a window (the fastest and slowest frame from capture to the end of its encode,
//! and the largest frame) are kept the same way and swapped back on each read, so a reader
//! that asks once a second learns that second's.
//!
//! The recovery counters are tallied where the decision is made, as the description is: the
//! reference models every tracked session keeps (`encoders::reference`) count each reported
//! loss by how it was answered ([`invalidation`]) and each key frame the session coded by why
//! ([`key_frame`]), on the encode thread the capture binds its report to. A session without a
//! reference model (OpenH264's own, x265, kvazaar, V4L2) counts neither, and a striped session
//! counts once per stripe, each stripe being a session of its own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::CaptureSettings;
use crate::encoders::software::EncodedStripe;

/// The description half of a report. `capture_reason` says why the capture is not zero-copy
/// and `encoder_reason` why the encoder is not hardware; both are empty where there is
/// nothing to explain. `zero_copy_available` says whether the display server offered this
/// session's encoder a zero-copy path at all, so a readback where it did falls short of one
/// and a readback where it did not is how the host is built.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamInfo {
    pub backend: &'static str,
    pub capture: &'static str,
    pub zero_copy: bool,
    pub zero_copy_available: bool,
    pub capture_reason: String,
    pub encoder: String,
    pub hardware: bool,
    pub encoder_reason: String,
    pub codec: &'static str,
    pub fullcolor: bool,
    pub bit_depth: u32,
    pub full_range: bool,
    pub stripes: usize,
    pub gpu: String,
    pub driver: String,
    pub encode_node: i32,
    /// Whether the session runs its constant quality under the peak the caller asked for
    /// (`RateSettings::capped`); false for a constant rate, an uncapped constant quality, and a
    /// session that has no capped mode, which leaves the peak unread.
    pub capped: bool,
    /// The size a Wayland capture runs at, which under a host compositor is the host's and may
    /// come late, or the size a Windows one encodes at; 0 on X11, whose region the caller sets.
    pub width: i32,
    pub height: i32,
    /// The size of the monitor a Windows capture reads, which its stream may be scaled down
    /// from; 0 elsewhere.
    pub source_width: i32,
    pub source_height: i32,
}

/// Cumulative counters of a capture since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamTotals {
    pub frames: u64,
    pub bytes: u64,
    pub encode_ns: u64,
    pub pipeline_ns: u64,
    pub key_frames: KeyFrameCounts,
    pub invalidations: InvalidationCounts,
}

/// Why a tracked session coded a key frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFrameCause {
    /// The caller forced it: a consumer's request, a loss report the session or its device
    /// refused, the configured interval, or a cleanup's key frame.
    Requested,
    /// A reported loss left no frame the client still holds among the session's references:
    /// it was older than every one, or every one predicted through it.
    LossOutOfWindow,
    /// A loss left out the frame where H.264's `frame_num` wraps, which no decoder can be
    /// predicted past.
    FrameNumWrap,
    /// The key frame starts the session's references, whatever else asked for it: the first
    /// after an open or a reopen (a recovery, an x264 depth change, an SVT-AV1 before 2.0
    /// serving a request), after a reset (a resize, a rate change that raised the level,
    /// slices it could not rewrite to the set they went out under), or a new VA-API sequence.
    Reconfigure,
    /// None of these: the encoder or its device chose it.
    DeviceChosen,
}

/// How a tracked session answered a reported loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidationAnswer {
    /// The next frame predicts from a recent frame the client still holds.
    Recent,
    /// The next frame predicts from an anchor, a long-term reference the client still holds.
    Anchor,
    /// Nothing the client holds is left to predict from: the next frame is a key frame.
    KeyFrame,
}

/// The key frames a capture's tracked sessions coded, by [`KeyFrameCause`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyFrameCounts {
    pub requested: u64,
    pub loss_out_of_window: u64,
    pub frame_num_wrap: u64,
    pub reconfigure: u64,
    pub device_chosen: u64,
}

/// The losses a capture's tracked sessions were told of, by [`InvalidationAnswer`]; a report
/// for a frame already left out, from before the last key frame, or never sent is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InvalidationCounts {
    pub recent: u64,
    pub anchor: u64,
    pub key_frame: u64,
}

/// The extremes of the frames delivered since the previous read: the least and the most time
/// from capture to the end of the encode, zero where no frame was timed, and the largest frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamPeaks {
    pub pipeline_min_ns: u64,
    pub pipeline_max_ns: u64,
    pub frame_max_bytes: u64,
}

/// One capture's description and counters.
pub struct StreamReport {
    info: Mutex<StreamInfo>,
    frames: AtomicU64,
    bytes: AtomicU64,
    encode_ns: AtomicU64,
    pipeline_ns: AtomicU64,
    /// `u64::MAX` while the window holds no timed frame.
    pipeline_min_ns: AtomicU64,
    pipeline_max_ns: AtomicU64,
    frame_max_bytes: AtomicU64,
    /// By [`KeyFrameCause`] in declaration order.
    key_frames: [AtomicU64; 5],
    /// By [`InvalidationAnswer`] in declaration order.
    invalidations: [AtomicU64; 3],
}

impl Default for StreamReport {
    fn default() -> Self {
        Self {
            info: Mutex::default(),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            encode_ns: AtomicU64::new(0),
            pipeline_ns: AtomicU64::new(0),
            pipeline_min_ns: AtomicU64::new(u64::MAX),
            pipeline_max_ns: AtomicU64::new(0),
            frame_max_bytes: AtomicU64::new(0),
            key_frames: Default::default(),
            invalidations: Default::default(),
        }
    }
}

impl StreamReport {
    pub fn new(backend: &'static str) -> Arc<Self> {
        let report = Self::default();
        report.info.lock().unwrap().backend = backend;
        Arc::new(report)
    }

    pub fn info(&self) -> StreamInfo {
        self.info.lock().unwrap().clone()
    }

    pub fn totals(&self) -> StreamTotals {
        let key = |cause: KeyFrameCause| self.key_frames[cause as usize].load(Ordering::Relaxed);
        let answered = |answer: InvalidationAnswer| {
            self.invalidations[answer as usize].load(Ordering::Relaxed)
        };
        StreamTotals {
            frames: self.frames.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            encode_ns: self.encode_ns.load(Ordering::Relaxed),
            pipeline_ns: self.pipeline_ns.load(Ordering::Relaxed),
            key_frames: KeyFrameCounts {
                requested: key(KeyFrameCause::Requested),
                loss_out_of_window: key(KeyFrameCause::LossOutOfWindow),
                frame_num_wrap: key(KeyFrameCause::FrameNumWrap),
                reconfigure: key(KeyFrameCause::Reconfigure),
                device_chosen: key(KeyFrameCause::DeviceChosen),
            },
            invalidations: InvalidationCounts {
                recent: answered(InvalidationAnswer::Recent),
                anchor: answered(InvalidationAnswer::Anchor),
                key_frame: answered(InvalidationAnswer::KeyFrame),
            },
        }
    }

    /// The extremes since the previous call, which starts the next window.
    pub fn take_peaks(&self) -> StreamPeaks {
        let min = self.pipeline_min_ns.swap(u64::MAX, Ordering::Relaxed);
        StreamPeaks {
            pipeline_min_ns: if min == u64::MAX { 0 } else { min },
            pipeline_max_ns: self.pipeline_max_ns.swap(0, Ordering::Relaxed),
            frame_max_bytes: self.frame_max_bytes.swap(0, Ordering::Relaxed),
        }
    }

    /// Count one delivered frame: its bytes over every stripe, the time its encode took, and
    /// the time from capture to the end of the encode.
    pub fn tally(&self, stripes: &[EncodedStripe]) {
        let Some(first) = stripes.first() else { return };
        let bytes: usize = stripes.iter().map(|s| s.data.len()).sum();
        let timing = first.timing;
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.frame_max_bytes
            .fetch_max(bytes as u64, Ordering::Relaxed);
        if timing.encode_end_ns > 0 {
            let encode = (timing.encode_end_ns - timing.encode_start_ns).max(0) as u64;
            let pipeline = (timing.encode_end_ns - timing.capture_ns).max(0) as u64;
            self.encode_ns.fetch_add(encode, Ordering::Relaxed);
            self.pipeline_ns.fetch_add(pipeline, Ordering::Relaxed);
            self.pipeline_min_ns.fetch_min(pipeline, Ordering::Relaxed);
            self.pipeline_max_ns.fetch_max(pipeline, Ordering::Relaxed);
        }
    }

    fn update(&self, change: impl FnOnce(&mut StreamInfo)) {
        change(&mut self.info.lock().unwrap());
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<StreamReport>>> = const { RefCell::new(None) };
}

/// Restores the report that was bound before [`enter`].
pub struct Scope(Option<Arc<StreamReport>>);

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

/// Bind `report` to this thread until the scope drops: every decision recorded meanwhile
/// lands in it. The Wayland event loop serves every display, so it binds per capture start
/// and per recovery; a capture's own threads bind once.
pub fn enter(report: &Arc<StreamReport>) -> Scope {
    Scope(CURRENT.with(|current| current.borrow_mut().replace(report.clone())))
}

fn record(change: impl FnOnce(&mut StreamInfo)) {
    CURRENT.with(|current| {
        if let Some(report) = current.borrow().as_ref() {
            report.update(change);
        }
    });
}

fn count(counter: impl FnOnce(&StreamReport) -> &AtomicU64) {
    CURRENT.with(|current| {
        if let Some(report) = current.borrow().as_ref() {
            counter(report).fetch_add(1, Ordering::Relaxed);
        }
    });
}

/// A tracked session coded a key frame for `cause`.
pub fn key_frame(cause: KeyFrameCause) {
    count(|report| &report.key_frames[cause as usize]);
}

/// A tracked session answered a reported loss with `answer`.
pub fn invalidation(answer: InvalidationAnswer) {
    count(|report| &report.invalidations[answer as usize]);
}

/// The size the capture starts at.
pub fn size(width: i32, height: i32) {
    record(|info| (info.width, info.height) = (width, height));
}

/// The size of the monitor captured, before the stream is scaled from it.
pub fn source_dimensions(width: i32, height: i32) {
    record(|info| (info.source_width, info.source_height) = (width, height));
}

/// The capture path taken. A zero-copy path needs no reason, so the ones collected from the
/// paths declined ahead of it are dropped.
pub fn capture(path: &'static str, zero_copy: bool) {
    record(|info| {
        info.capture = path;
        info.zero_copy = zero_copy;
        if zero_copy {
            info.zero_copy_available = true;
            info.capture_reason.clear();
        }
    });
}

/// Whether the display server offers this session's encoder a zero-copy path, recorded where
/// a backend finds the server's side of it there (NvFBC on an X server the NVIDIA driver
/// drives, DRI3 on one drawing on the encode node's GPU, a compositor rendering on that GPU)
/// and where it finds it gone (a host compositor handing out software frames only).
pub fn zero_copy_available(available: bool) {
    record(|info| info.zero_copy_available = available);
}

/// Why a zero-copy path was not taken. A capture that declines several keeps each reason.
pub fn capture_declined(path: &str, reason: &str) {
    record(|info| {
        if !info.capture_reason.is_empty() {
            info.capture_reason.push_str("; ");
        }
        info.capture_reason.push_str(&format!("{path}: {reason}"));
    });
}

/// Why the capture is not zero-copy, replacing whatever was collected.
pub fn capture_reason(reason: &str) {
    record(|info| info.capture_reason = reason.to_string());
}

/// The hardware session the ladder opened, and the device it runs on.
pub fn hardware_encoder(gpu: &str, driver: &str, node: i32) {
    record(|info| {
        info.gpu = gpu.to_string();
        info.driver = driver.to_string();
        info.encode_node = node;
        info.encoder_reason.clear();
    });
}

/// Why the session does not encode in hardware.
pub fn encoder_reason(reason: &str) {
    record(|info| info.encoder_reason = reason.to_string());
}

/// What the stream settled on, from the same inputs as the `Stream settings active` line.
/// `backend` is the full-frame session as `(name, hardware)`, `None` the CPU path. A hardware
/// session has nothing to explain, so the reasons of the backends that refused ahead of it are
/// dropped.
pub fn stream(
    settings: &CaptureSettings,
    stripes: usize,
    backend: Option<(&str, bool)>,
    fullcolor: bool,
    full_range: bool,
) {
    record(|info| {
        let (name, hardware) = match backend {
            Some((name, hardware)) => (name, hardware),
            None if settings.codec.is_video() => {
                (crate::encoders::software_library(settings.codec), false)
            }
            None => ("turbojpeg", false),
        };
        info.encoder = name.to_string();
        info.hardware = hardware;
        if hardware {
            info.encoder_reason.clear();
        } else {
            info.gpu.clear();
            info.driver.clear();
            info.encode_node = -1;
        }
        info.codec = settings.codec.name();
        info.fullcolor = fullcolor;
        info.bit_depth = 8;
        info.full_range = full_range;
        info.stripes = stripes;
    });
}

/// The bits per sample the session's encoder runs at, where that is not the 8 `stream` records.
pub fn bit_depth(depth: u32) {
    record(|info| info.bit_depth = depth);
}

/// Whether the session took the peak its constant quality was asked to run under
/// (`StreamInfo::capped`).
pub fn capped(capped: bool) {
    record(|info| info.capped = capped);
}

/// How the Wayland compositor renders, which every capture of it shares: `gl` on a render
/// node with the renderer's own name for the GPU, or `pixman` in software with the reason.
#[derive(Clone, Debug, Default)]
pub struct Renderer {
    pub kind: &'static str,
    pub node: String,
    pub gpu: String,
    pub reason: String,
}

static RENDERER: OnceLock<Mutex<Renderer>> = OnceLock::new();

pub fn set_renderer(renderer: Renderer) {
    *RENDERER.get_or_init(Default::default).lock().unwrap() = renderer;
}

pub fn renderer() -> Renderer {
    RENDERER
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .clone()
}

static WAYLAND: OnceLock<Mutex<HashMap<u32, Arc<StreamReport>>>> = OnceLock::new();

/// The report of each Wayland display's capture, read by `ScreenCapture::stream_info`
/// without a round trip to the compositor thread.
pub fn wayland_reports() -> &'static Mutex<HashMap<u32, Arc<StreamReport>>> {
    WAYLAND.get_or_init(Default::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decision lands in the report bound to the thread and nowhere without one, and a
    /// zero-copy path drops the reasons collected ahead of it.
    #[test]
    fn decisions_land_in_the_bound_report() {
        capture_declined("NvFBC", "unbound");
        let report = StreamReport::new("x11");
        {
            let _scope = enter(&report);
            capture_declined("NvFBC", "the codec is JPEG");
            capture_declined("DRI3", "no DRI3");
            capture("XShm", false);
        }
        capture_declined("NvFBC", "unbound");
        let info = report.info();
        assert_eq!(info.backend, "x11");
        assert_eq!(info.capture, "XShm");
        assert_eq!(
            info.capture_reason,
            "NvFBC: the codec is JPEG; DRI3: no DRI3"
        );
        assert!(!info.zero_copy_available);
        {
            let _scope = enter(&report);
            capture("DRI3", true);
        }
        assert!(report.info().zero_copy);
        assert!(report.info().zero_copy_available);
        assert!(report.info().capture_reason.is_empty());
    }

    /// A readback where the server offered a zero-copy path says so, and one where it offered
    /// none says that instead, whatever reasons the declined paths left.
    #[test]
    fn a_readback_says_whether_a_zero_copy_path_was_offered() {
        let offered = StreamReport::new("x11");
        {
            let _scope = enter(&offered);
            capture_declined("NvFBC", "the X server offers no NV-GLX");
            zero_copy_available(true);
            capture_declined("DRI3", "the encoder could not read the server's buffer");
            capture("XShm", false);
        }
        assert!(!offered.info().zero_copy);
        assert!(offered.info().zero_copy_available);
        let host = StreamReport::new("wayland");
        {
            let _scope = enter(&host);
            capture("dmabuf", true);
            capture("readback", false);
            zero_copy_available(false);
            capture_reason("the host compositor delivers software frames only");
        }
        assert!(!host.info().zero_copy);
        assert!(!host.info().zero_copy_available);
    }

    /// The refusals of the backends ahead of it end with a stream that runs on hardware, and
    /// stay with one that fell back to software.
    #[test]
    fn a_hardware_stream_keeps_no_refusal() {
        let report = StreamReport::new("x11");
        let _scope = enter(&report);
        let settings = CaptureSettings::default();
        encoder_reason("VAAPI H264 did not open");
        stream(&settings, 1, Some(("x264", false)), false, false);
        assert_eq!(report.info().encoder_reason, "VAAPI H264 did not open");
        stream(&settings, 1, Some(("V4L2M2M", true)), false, false);
        assert!(report.info().encoder_reason.is_empty());
    }

    /// A read takes the window's extremes and starts the next one: the fastest and slowest
    /// frame from capture to encoded, and the largest, over every stripe of it; a window with
    /// no timed frame reads zero for both times.
    #[test]
    fn peaks_cover_one_window_and_restart_on_read() {
        use crate::encoders::codec::Codec;
        use crate::encoders::reference::Reference;
        use crate::encoders::software::FrameTiming;
        let stripe = |bytes: usize, capture: i64, end: i64| EncodedStripe {
            data: Arc::new(vec![0; bytes]),
            codec: Codec::H264,
            stripe_y_start: 0,
            stripe_height: 16,
            frame_id: 0,
            timing: FrameTiming {
                capture_ns: capture,
                encode_start_ns: end - 1_000_000,
                encode_end_ns: end,
            },
            reference: Reference::Untracked,
        };
        let report = StreamReport::new("x11");
        report.tally(&[stripe(1000, 10_000_000, 14_000_000)]);
        report.tally(&[
            stripe(700, 20_000_000, 29_000_000),
            stripe(800, 20_000_000, 29_000_000),
        ]);
        report.tally(&[stripe(300, 30_000_000, 36_000_000)]);
        let peaks = report.take_peaks();
        assert_eq!(
            peaks,
            StreamPeaks {
                pipeline_min_ns: 4_000_000,
                pipeline_max_ns: 9_000_000,
                frame_max_bytes: 1500,
            }
        );
        assert_eq!(report.totals().pipeline_ns, 19_000_000);
        assert_eq!(report.take_peaks(), StreamPeaks::default());
        report.tally(&[stripe(200, 0, 0)]);
        assert_eq!(
            report.take_peaks(),
            StreamPeaks {
                frame_max_bytes: 200,
                ..StreamPeaks::default()
            }
        );
    }

    /// The recovery counts land in the report bound to the thread, each under its own cause
    /// or answer, and nowhere without one.
    #[test]
    fn recovery_counts_land_in_the_bound_report_by_cause_and_answer() {
        key_frame(KeyFrameCause::Requested);
        let report = StreamReport::new("x11");
        {
            let _scope = enter(&report);
            key_frame(KeyFrameCause::Requested);
            key_frame(KeyFrameCause::FrameNumWrap);
            key_frame(KeyFrameCause::FrameNumWrap);
            invalidation(InvalidationAnswer::Anchor);
            invalidation(InvalidationAnswer::KeyFrame);
        }
        invalidation(InvalidationAnswer::Recent);
        let totals = report.totals();
        assert_eq!(
            totals.key_frames,
            KeyFrameCounts {
                requested: 1,
                frame_num_wrap: 2,
                ..KeyFrameCounts::default()
            }
        );
        assert_eq!(
            totals.invalidations,
            InvalidationCounts {
                anchor: 1,
                key_frame: 1,
                ..InvalidationCounts::default()
            }
        );
    }

    /// Scopes nest, so a capture start on a thread already serving another restores it.
    #[test]
    fn scopes_restore_the_outer_report() {
        let outer = StreamReport::new("wayland");
        let inner = StreamReport::new("wayland");
        let _outer_scope = enter(&outer);
        {
            let _inner_scope = enter(&inner);
            encoder_reason("inner");
        }
        encoder_reason("outer");
        assert_eq!(inner.info().encoder_reason, "inner");
        assert_eq!(outer.info().encoder_reason, "outer");
    }
}
