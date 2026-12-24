/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! [`ScreenCapture`], the handle a consumer starts, steers, and stops a capture with on either
//! backend, and what acts on every capture of the process: the shutdown and the recorder's
//! commands.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::encoders::Codec;
use crate::encoders::software::EncodedStripe;
use crate::error::Error;
use crate::render_node::{auto_render_node, first_render_node_index, render_node_index};
use crate::sink::Delivery;
use crate::wayland::compositor::{
    CURSOR_REGISTRATIONS, OutputDesc, PENDING_CURSOR_CALLBACK, ThreadCommand, WAYLAND_BACKEND,
    WindowDesc, ensure_compositor, running_compositor, wayland_active_codec, wayland_alive,
    wayland_capture_state, wayland_owners, wayland_update_link_rate, wayland_update_rate,
    wayland_update_tunables,
};
use crate::wayland::thread::node_gpu_name;
use crate::{
    CaptureSettings, LiveTunables, MAX_FPS, PenSample, SHUTDOWN, encoders, join_within, report,
};

/// Hands each `ScreenCapture` a unique, monotonic id — the token `WAYLAND_OWNERS` compares to
/// decide which instance is allowed to stop a display's capture. Starts at 1 so 0 can
/// mean "no owner".
static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(1);
/// Registry of every live X11 capture's `Controls`, so the atexit sweep can flag them all to
/// stop before the interpreter finalizes even after the owning `ScreenCapture` Python handles have
/// been dropped — without a central registry those captures would have no reachable stop switch.
static LIVE_X11: OnceLock<Mutex<Vec<Arc<crate::x11::Controls>>>> = OnceLock::new();

pub(crate) fn live_x11() -> &'static Mutex<Vec<Arc<crate::x11::Controls>>> {
    LIVE_X11.get_or_init(|| Mutex::new(Vec::new()))
}

/// Mutable per-capture state behind `ScreenCapture`'s mutex: the active backend, the live
/// X11 controls and thread handle, and the capture / encode thread ids used to detect a re-entrant
/// stop.
struct ScState {
    /// 0 = idle, 1 = X11, 2 = Wayland, 3 = VNC (remote framebuffer).
    backend: u8,
    /// This capture holds one reference on the shared X11 cursor monitor. Set in
    /// the same locked section as `backend = 1` and TAKEN in the same locked
    /// section a stop reads the backend, so acquire/release pair exactly per
    /// capture — inferring the reference from `backend` alone would let a stop
    /// that interleaves with a start release a reference not yet taken (leaking
    /// the monitor once the acquire lands). The GIL happens to serialize that
    /// window today; the pairing must not depend on it.
    cursor_ref: bool,
    controls: Option<Arc<crate::x11::Controls>>,
    /// The controls of an X11 capture whose threads already run while `start_capture` has not
    /// published it: its first frames can reach a consumer before the start returns, and what
    /// that consumer asks for in reply (a lost frame, a key frame, a rate) has to reach the
    /// capture. A stop or a newer start in that window ends that capture, which is then never
    /// published.
    starting: Option<Arc<crate::x11::Controls>>,
    /// The controls of the VNC capture this instance runs (backend == 3), set when its thread
    /// is spawned, before the start has proven the connection live, so a stop arriving while it
    /// still dials reaches the flag the capture loop reads.
    vnc_controls: Option<Arc<crate::vnc::Controls>>,
    handle: Option<thread::JoinHandle<()>>,
    cap_thread_id: Option<thread::ThreadId>,
    /// The internal encode thread's id, so a re-entrant stop arriving on it is
    /// detected and doesn't try to join a chain that includes itself.
    encode_thread_id: Option<thread::ThreadId>,
    /// Handshake receiver kept when the bounded start-time wait for the encode thread id
    /// lapsed (slow X11 setup precedes the encode-thread spawn): the id is late-resolved
    /// from here on demand, so the re-entrant-stop guard still recognizes the encode
    /// thread — with `encode_thread_id` stuck at `None`, a stop from inside the delivery
    /// callback would join the capture thread, which joins the encode thread (the
    /// caller), a deadlock cycle. The id send strictly precedes any callback running on
    /// that thread, so a `try_recv` at stop time cannot miss it.
    encode_tid_rx: Option<std::sync::mpsc::Receiver<thread::ThreadId>>,
    /// Delivery thread: owns the GIL-bound Python callback so encode(N+1) never
    /// serializes behind deliver(N). Joined on stop; a re-entrant stop from
    /// inside the callback (which runs on this thread) must detach instead of
    /// self-joining.
    deliver_handle: Option<thread::JoinHandle<()>>,
    deliver_thread_id: Option<thread::ThreadId>,
    /// The Wayland display id this instance's capture is bound to (backend == 2).
    wl_display: u32,
    /// The X11 capture thread's exit error (backend == 1): the thread records why it died
    /// mid-run here, so `capture_state` can report it instead of the error scrolling past in
    /// a single stderr line. `None` while healthy.
    err: Option<Arc<Mutex<Option<String>>>>,
}

impl ScState {
    /// The X11 controls a request reaches: the published capture's, else those of one still
    /// starting.
    fn x11_controls(&self) -> Option<Arc<crate::x11::Controls>> {
        match self.backend {
            1 => self.controls.clone(),
            0 => self.starting.clone(),
            _ => None,
        }
    }
}

/// Unified capture handle, the one a consumer holds. Drives the X11 capture directly or delegates to the
/// shared Wayland backend, chosen at `start_capture` time. Exposes start_capture / stop_capture /
/// request_idr_frame / update_* / is_capturing, plus the Wayland input-injection methods.
/// What a capture streams and how it got there (`ScreenCapture::stream_info`): the report
/// with the encoder's GPU named, and the compositor's renderer where the capture runs on
/// Wayland.
#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub info: report::StreamInfo,
    pub renderer: Option<report::Renderer>,
}

/// A capture's counters (`ScreenCapture::stream_stats`): the totals since it started and the
/// extremes since the previous read.
#[derive(Clone, Copy, Debug)]
pub struct StreamStats {
    pub totals: report::StreamTotals,
    pub peaks: report::StreamPeaks,
}

pub struct ScreenCapture {
    id: u64,
    inner: Mutex<ScState>,
}

impl Default for ScreenCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCapture {
    /// Register this capture's consumer of cursor images in the process-wide slots: the X11
    /// cursor monitor's, and the compositor's where one runs, else the stash
    /// `PENDING_CURSOR_CALLBACK` that `ensure_compositor` applies at creation (the
    /// backend slot lock is held across the check so a concurrent creation cannot miss it).
    /// Both slots outlive the capture that set them, so they carry the latest live
    /// registration (`CURSOR_REGISTRATIONS`): `None` withdraws this capture's own, releasing
    /// what it holds and restoring the one registered before it.
    pub fn set_cursor_sink(
        &self,
        sink: Option<Arc<dyn crate::sink::CursorSink>>,
    ) -> Result<(), Error> {
        let sink = {
            let mut regs = CURSOR_REGISTRATIONS.lock().unwrap();
            regs.retain(|(id, _)| *id != self.id);
            if let Some(cb) = sink {
                regs.push((self.id, cb));
            }
            regs.last().map(|(_, cb)| cb.clone())
        };
        crate::vnc::set_cursor_sink(sink.clone());
        crate::x11::cursor::set_callback(sink.clone());
        let slot = WAYLAND_BACKEND.get_or_init(|| Mutex::new(None));
        let g = slot.lock().unwrap();
        match g.as_ref() {
            Some(be) => be.set_cursor_sink(sink),
            None => {
                *PENDING_CURSOR_CALLBACK.lock().unwrap() = sink;
                Ok(())
            }
        }
    }

    /// Hand what a client said of a frame to the capture: the X11 controls, drained ahead of the
    /// next encode, or the shared Wayland backend.
    fn hand_report(&self, report: encoders::reference::ReferenceReport) {
        use encoders::reference::ReferenceReport;
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = controls {
                    c.reference_reports.lock().unwrap().push(report);
                }
            }
            2 => {
                if let Some(slot) = WAYLAND_BACKEND.get()
                    && let Some(be) = slot.lock().unwrap().as_ref()
                {
                    let _ = match report {
                        ReferenceReport::Lost(frame_id) => {
                            be.invalidate_reference(frame_id, did, false)
                        }
                        ReferenceReport::Withheld(frame_id) => {
                            be.invalidate_reference(frame_id, did, true)
                        }
                        ReferenceReport::Held(frame_id) => {
                            be.acknowledge_reference(frame_id, did, true)
                        }
                        ReferenceReport::Sent(frame_id) => {
                            be.acknowledge_reference(frame_id, did, false)
                        }
                    };
                }
            }
            _ => {}
        }
    }

    /// Stop this capture: signal the capture thread, drop the live controls, and join.
    ///
    /// The path forks on the backend. A **Wayland** capture only tells the shared compositor to
    /// stop when this instance still owns it — ownership is claimed-and-cleared atomically so a
    /// stale stop cannot tear down a capture another instance just started. An **X11** capture joins
    /// its capture thread (which also joins the encode thread) and then its deliver thread,
    /// releasing the GIL first because the deliver thread runs the Python callback and holding the
    /// GIL across the joins would deadlock. A re-entrant stop arriving on the capture, encode, or
    /// deliver thread cannot join itself, so it detaches and lets the threads exit on the stop flag.
    /// An X11 capture still starting is only signaled: its start joins it and publishes nothing.
    fn stop_internal(&self) -> Result<(), Error> {
        let (handle, deliver_handle, same_thread, backend, controls, wl_display, cursor_ref) = {
            let mut st = self.inner.lock().unwrap();
            if let Some(c) = &st.controls {
                c.stop.store(true, Ordering::Relaxed);
            }
            if let Some(c) = st.starting.take() {
                c.stop.store(true, Ordering::Relaxed);
            }
            if let Some(c) = st.vnc_controls.take() {
                c.stop.store(true, Ordering::Relaxed);
                crate::vnc::clear_live_input(&c);
            }
            let cur = Some(thread::current().id());
            if st.encode_thread_id.is_none()
                && let Some(rx) = st.encode_tid_rx.as_ref()
                && let Ok(id) = rx.try_recv()
            {
                st.encode_thread_id = Some(id);
            }
            let same = st.cap_thread_id == cur
                || st.encode_thread_id == cur
                || st.deliver_thread_id == cur;
            let controls = st.controls.take();
            let handle = st.handle.take();
            let deliver_handle = st.deliver_handle.take();
            let backend = st.backend;
            let cursor_ref = std::mem::take(&mut st.cursor_ref);
            let wl_display = st.wl_display;
            st.backend = 0;
            st.cap_thread_id = None;
            st.encode_thread_id = None;
            st.encode_tid_rx = None;
            st.deliver_thread_id = None;
            st.wl_display = 0;
            st.err = None;
            (
                handle,
                deliver_handle,
                same,
                backend,
                controls,
                wl_display,
                cursor_ref,
            )
        };
        if let Some(c) = &controls {
            live_x11().lock().unwrap().retain(|x| !Arc::ptr_eq(x, c));
        }
        if cursor_ref {
            crate::x11::cursor::release();
        }
        if backend == 2 {
            let did = wl_display;
            let owned = {
                let mut owners = wayland_owners().lock().unwrap();
                if owners.get(&did) == Some(&self.id) {
                    owners.remove(&did);
                    true
                } else {
                    false
                }
            };
            if owned
                && let Some(slot) = WAYLAND_BACKEND.get()
                && let Some(be) = slot.lock().unwrap().as_ref()
            {
                let _ = be.stop_capture(did);
            }
        } else {
            if same_thread {
                // Detach: the threads exit on the stop flag once the callback returns.
                drop(handle);
                drop(deliver_handle);
            } else {
                {
                    if let Some(h) = handle {
                        join_within(h, "capture");
                    }
                    // The capture thread's end drops the delivery sender, so the deliver
                    // thread drains its one queued frame and exits behind it.
                    if let Some(h) = deliver_handle {
                        join_within(h, "delivery");
                    }
                };
            }
        }
        Ok(())
    }
}

impl ScreenCapture {
    /// The report of the capture this handle runs, whichever backend it is on.
    fn report(&self) -> Option<Arc<report::StreamReport>> {
        let st = self.inner.lock().unwrap();
        match st.backend {
            1 => st.controls.as_ref().map(|c| c.report.clone()),
            2 => report::wayland_reports()
                .lock()
                .unwrap()
                .get(&st.wl_display)
                .cloned(),
            3 => st.vnc_controls.as_ref().map(|c| c.report.clone()),
            _ => None,
        }
    }

    /// The controls of the VNC capture this handle runs or is starting.
    fn vnc_controls(&self) -> Option<Arc<crate::vnc::Controls>> {
        self.inner.lock().unwrap().vnc_controls.clone()
    }
}

impl ScreenCapture {
    pub fn new() -> Self {
        Self {
            id: NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(ScState {
                backend: 0,
                cursor_ref: false,
                controls: None,
                starting: None,
                vnc_controls: None,
                handle: None,
                cap_thread_id: None,
                encode_thread_id: None,
                encode_tid_rx: None,
                deliver_handle: None,
                deliver_thread_id: None,
                wl_display: 0,
                err: None,
            }),
        }
    }

    /// The codec this capture streams, by name, once its pipeline has been built: the
    /// requested one, or the one the selection ladder demoted it to when no encoder could
    /// serve the request. None before the first frame or after a stop.
    pub fn active_codec(&self) -> Result<Option<String>, Error> {
        let (backend, controls, wl_display) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.controls.clone(), st.wl_display)
        };
        let id = match backend {
            1 => controls.map_or(u32::MAX, |c| c.codec.load(Ordering::Relaxed)),
            2 => {
                wayland_active_codec()
                    .lock()
                    .unwrap()
                    .get(&wl_display)
                    .copied()
            }
            .unwrap_or(u32::MAX),
            _ => u32::MAX,
        };
        Ok(Codec::from_id(id).map(|c| c.name().to_string()))
    }

    /// What this capture streams and how it got there, or None before a start and after a
    /// stop: `backend` (`x11`, `wayland`), `capture` (the path: `NvFBC`, `DRI3`, `XShm`,
    /// `dmabuf`, `readback`), `zero_copy` and the `capture_reason` a faster path was declined
    /// for, `zero_copy_available` (whether the display server offered the encoder a zero-copy
    /// path at all), `encoder` (`NVENC`, `VAAPI`, or the software library), `hardware` and the
    /// `encoder_reason` it is not, `codec`, `fullcolor`, `striped`, and for a hardware session
    /// its `gpu`, kernel `driver`, and `encode_node`. A Wayland capture adds the `width` and
    /// `height` it runs at and how its compositor renders: `renderer` (`gl`, `pixman`),
    /// `render_node`, `render_gpu`, `renderer_reason`.
    /// The first read of a VA-API session brings a GL context up once to name its GPU, so a
    /// caller with an event loop reads this off it.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        let report = self.report()?;
        let (info, renderer) = {
            let mut info = report.info();
            let renderer = (info.backend == "wayland").then(report::renderer);
            if info.hardware && info.gpu.is_empty() {
                info.gpu = match &renderer {
                    Some(r) if render_node_index(&r.node) == Some(info.encode_node) => {
                        r.gpu.clone()
                    }
                    _ => node_gpu_name(info.encode_node),
                };
            }
            (info, renderer)
        };
        Some(StreamInfo { info, renderer })
    }

    /// Cumulative counters of this capture since it started, or None without one: `frames`
    /// and `bytes` delivered, and the nanoseconds those frames spent encoding (`encode_ns`)
    /// and from capture to the end of the encode (`pipeline_ns`). A caller differences two
    /// reads; a restart begins again from zero. Beside them, the extremes since the previous
    /// read, which each read starts again: `pipeline_min_ns` and `pipeline_max_ns`, zero where
    /// no frame was timed, and `frame_max_bytes`, the largest frame. The recovery counters are
    /// cumulative too: the key frames a tracked session coded by cause (`key_frames`) and the
    /// losses it was told of by answer (`invalidations`), as `report` counts them.
    pub fn stream_stats(&self) -> Option<StreamStats> {
        let report = self.report()?;
        let totals = report.totals();
        let peaks = report.take_peaks();
        Some(StreamStats { totals, peaks })
    }

    pub fn stop_capture(&self) -> Result<(), Error> {
        self.stop_internal()
    }

    pub fn request_idr_frame(&self) -> Result<(), Error> {
        if let Some(c) = self.vnc_controls() {
            c.force_idr.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = controls {
                    c.force_idr.store(true, Ordering::Relaxed);
                }
            }
            2 => {
                if let Some(slot) = WAYLAND_BACKEND.get()
                    && let Some(be) = slot.lock().unwrap().as_ref()
                {
                    let _ = be.request_idr_frame(did);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Send every tile of a still screen again without a key frame (`StillUpdate::Restart`), for a
    /// client that asked for them after the key frame it joined on. Nothing where the capture
    /// sends none (`CaptureSettings::still_lossless`).
    pub fn request_still(&self) -> Result<(), Error> {
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = controls {
                    c.still_wanted.store(true, Ordering::Relaxed);
                }
            }
            2 => {
                if let Some(slot) = WAYLAND_BACKEND.get()
                    && let Some(be) = slot.lock().unwrap().as_ref()
                {
                    let _ = be.request_still(did);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A client lost frame `frame_id`, or its sender withheld it to hold the stream to a rate
    /// (`withheld`): the frames after it stop predicting from it, so the next one decodes there
    /// without a keyframe. An encoder that cannot leave a frame out of its predictions codes a
    /// keyframe instead. Non-blocking, like `request_idr_frame`.
    pub fn invalidate_reference(&self, frame_id: u16, withheld: bool) -> Result<(), Error> {
        use encoders::reference::ReferenceReport;
        let report = if withheld {
            ReferenceReport::Withheld(frame_id)
        } else {
            ReferenceReport::Lost(frame_id)
        };
        self.hand_report(report);
        Ok(())
    }

    /// Every client holds frame `frame_id`, or where not `held` was sent it (and may yet lose
    /// it): a session keeping long-term references pins the newest anchor they all hold and
    /// predicts its anchors from a frame they were all sent, so each client recovers on its own
    /// from a loss of any depth, without a keyframe. Non-blocking, like `invalidate_reference`.
    pub fn acknowledge_reference(&self, frame_id: u16, held: bool) -> Result<(), Error> {
        use encoders::reference::ReferenceReport;
        let report = if held {
            ReferenceReport::Held(frame_id)
        } else {
            ReferenceReport::Sent(frame_id)
        };
        self.hand_report(report);
        Ok(())
    }

    /// Apply a live target-bitrate (kbps) change to the running capture.
    ///
    /// On the X11 path the dirty flag is Release-published after the payload store, so the encode
    /// thread's Acquire read can never observe the flag set against a stale bitrate.
    pub fn update_video_bitrate(&self, kbps: i32) -> Result<(), Error> {
        if let Some(c) = self.vnc_controls() {
            c.bitrate_kbps.store(kbps, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.bitrate_kbps.store(kbps, Ordering::Relaxed);
                    c.rate_dirty.store(true, Ordering::Release);
                }
            }
            2 => wayland_update_rate(did, Some(kbps), None, None),
            _ => {}
        }
        Ok(())
    }

    /// Apply the rate (kbps) the path the stream crosses carries, as the transport measures it, which
    /// a still screen's constant-rate cleanup may run at; 0 where the transport has no measure,
    /// which keeps the cleanup to the stream's rate.
    pub fn update_link_rate(&self, kbps: i32) -> Result<(), Error> {
        if let Some(c) = self.vnc_controls() {
            c.link_kbps.store(kbps, Ordering::Relaxed);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.link_kbps.store(kbps, Ordering::Relaxed);
                }
            }
            2 => wayland_update_link_rate(did, kbps),
            _ => {}
        }
        Ok(())
    }

    pub fn update_framerate(&self, fps: f64) -> Result<(), Error> {
        if let Some(c) = self.vnc_controls() {
            c.fps_bits.store(fps.max(1.0).to_bits(), Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.fps_bits.store(fps.max(1.0).to_bits(), Ordering::Relaxed);
                    c.rate_dirty.store(true, Ordering::Release);
                    crate::x11::follow_frame_rate();
                }
            }
            2 => wayland_update_rate(did, None, None, Some(fps)),
            _ => {}
        }
        Ok(())
    }

    /// Set the display's own refresh (`CaptureSettings::display_fps`) live, 0 for the stream's
    /// rate: the X server's fake vblank on X11, the frame callbacks' period on Wayland. A
    /// consumer lowering only the stream (`update_framerate`) leaves it where it was.
    pub fn update_display_rate(&self, fps: f64) -> Result<(), Error> {
        let fps = if fps.is_finite() && fps > 0.0 {
            fps.min(MAX_FPS)
        } else {
            0.0
        };
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.display_bits.store(fps.to_bits(), Ordering::Relaxed);
                    crate::x11::follow_frame_rate();
                }
            }
            2 => {
                if let Some(slot) = WAYLAND_BACKEND.get()
                    && let Some(be) = slot.lock().unwrap().as_ref()
                {
                    let _ = be.update_display_rate(fps, did);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Live CBR VBV change, as a multiple of one frame's bit budget (<= 0 = policy default).
    pub fn update_vbv_multiplier(&self, multiplier: f64) -> Result<(), Error> {
        if let Some(c) = self.vnc_controls() {
            c.vbv_multiplier_milli
                .store((multiplier * 1000.0).round() as i32, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.vbv_mult_milli
                        .store((multiplier * 1000.0).round() as i32, Ordering::Relaxed);
                    c.rate_dirty.store(true, Ordering::Release);
                }
            }
            2 => wayland_update_rate(did, None, Some(multiplier), None),
            _ => {}
        }
        Ok(())
    }

    /// Move/resize the live X11 capture region (root-relative). The capture loop drains
    /// in-flight frames, re-targets its surfaces, and the encoder follows in place where
    /// it can (NVENC reconfigure / stripe re-derive) -- no capture restart. `width`/
    /// `height` <= 0 mean "to the root edge". On Wayland the output IS the capture
    /// region: restart the capture with new dimensions instead (in-place there too).
    pub fn update_capture_region(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), Error> {
        let controls = {
            let st = self.inner.lock().unwrap();
            if st.backend == 2 {
                return Err(Error::Capture("update_capture_region is X11-only; on Wayland restart the capture with new dimensions".into()));
            }
            st.x11_controls()
        };
        if let Some(c) = &controls {
            *c.region.lock().unwrap() = (x.max(0), y.max(0), width, height);
            c.region_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn is_capturing(&self) -> bool {
        let st = self.inner.lock().unwrap();
        match st.backend {
            1 => st
                .controls
                .as_ref()
                .map(|c| !c.stop.load(Ordering::Relaxed))
                .unwrap_or(false),
            2 => {
                wayland_owners().lock().unwrap().get(&st.wl_display) == Some(&self.id)
                    && wayland_alive().lock().unwrap().contains(&st.wl_display)
            }
            3 => st
                .vnc_controls
                .as_ref()
                .is_some_and(|c| !c.stop.load(Ordering::Relaxed)),
            _ => false,
        }
    }

    pub fn inject_key(&self, scancode: u32, state: u32) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_key(scancode, state))
    }

    /// Inject an ordered run of `(keycode, state)` events in one message.
    pub fn inject_keys(&self, events: Vec<(u32, u32)>) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_keys(events))
    }

    pub fn set_keymap_string(&self, text: String) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.set_keymap_string(text))
    }

    /// Bind explicit `(keycode, keysym)` pairs onto the current base keymap in one swap;
    /// false when no backend runs or no base keymap is installed. See the backend method
    /// for the split of responsibility.
    pub fn set_keymap_overlay(&self, binds: Vec<(u32, u32)>) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.set_keymap_overlay(binds))
    }

    /// Compositor apps run under (a nested labwc/kwin session pixelflux captures),
    /// the target for Computer-Use text injection and, under KWin, for relative
    /// pointer motion through its fake-input device; selkies resolves it and hands
    /// it over. Empty clears it. Stored process-wide since the CU server is per-process.
    pub fn set_app_wayland_display(&self, display: String) {
        crate::computer_use::set_app_wayland_display(if display.is_empty() {
            None
        } else {
            Some(display)
        });
    }

    /// Type `text` through `display`'s zwp_virtual_keyboard_manager_v1 as a one-shot
    /// client: selkies' text-injection path, targeting whichever compositor the apps
    /// live under (the nested session's, or pixelflux's own in a direct session).
    /// Blocking; releases the GIL for the duration. Raises
    /// [`VirtualKeyboardUnavailable`] when the compositor lacks the protocol.
    pub fn type_text_wayland(&self, display: &str, text: &str) -> Result<(), Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::vkclient::type_text_to(&path, text)
        }
        .map_err(|e: String| {
            if e.contains("zwp_virtual_keyboard_manager_v1") {
                Error::Unavailable(e)
            } else {
                Error::Capture(e)
            }
        })
    }

    /// Tap `keysyms` in order through `display`'s virtual keyboard, verbatim: the
    /// caller owns which keysym spells which character (selkies' policy layer);
    /// this owns delivery. Same one-shot client and errors as `type_text_wayland`.
    pub fn type_keysyms_wayland(&self, display: &str, keysyms: &[u32]) -> Result<(), Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::vkclient::type_keysyms_to(&path, keysyms)
        }
        .map_err(|e: String| {
            if e.contains("zwp_virtual_keyboard_manager_v1") {
                Error::Unavailable(e)
            } else {
                Error::Capture(e)
            }
        })
    }

    /// Tap `keysyms` in order through the app compositor's `org_kde_kwin_fake_input`
    /// (`keyboard_keysym`), the device KWin's relative motion rides: KWin presses each on
    /// its own keymap's key, with the modifiers its level needs, or on a temporary keymap.
    /// A `Caps_Lock` among them is tapped as the Caps Lock key, which toggles KWin's lock for
    /// the keysyms behind it. Where a device takes them, the seat's keys injected before go
    /// out to KWin first ([`Self::sync_seat`]), so they stay ahead of these; where none does,
    /// nothing waits on the seat. Blocking. [`Error::Unavailable`]
    /// when no device at that version serves the app compositor set by
    /// [`Self::set_app_wayland_display`].
    pub fn type_keysyms_fake_input(&self, keysyms: &[u32]) -> Result<(), Error> {
        // Unanswered, the compositor thread is gone and the keys behind go nowhere either.
        let synced = || {
            let _ = self.sync_seat();
        };
        match crate::wayland::ficlient::type_keysyms(keysyms, synced) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Error::Unavailable(
                "app compositor offers no org_kde_kwin_fake_input keyboard_keysym".into(),
            )),
            Err(e) => Err(Error::Capture(e)),
        }
    }

    /// Scale the app compositor's `index`-th screen, so its applications draw
    /// larger while the capture keeps its full resolution. False when that
    /// compositor manages no outputs for clients (KWin), whose scale follows
    /// the capture output's instead.
    pub fn set_app_output_scale(
        &self,
        display: &str,
        scale: f64,
        index: usize,
    ) -> Result<bool, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::outclient::set_output_scale(&path, index, scale)
        }
        .map(|outcome| matches!(outcome, crate::wayland::outclient::ScaleOutcome::Applied))
        .map_err(Error::Capture)
    }

    /// Give the app compositor's `index`-th screen this mode and scale in one
    /// configuration, so the session lays its desktop out once. Setting them
    /// separately exposes a geometry that never exists — the pre-connect mode at
    /// the new scale — and a client that does not lay out again keeps it.
    /// False = that compositor manages no outputs for clients: a nested KWin
    /// accepts a scale over its own output management and then ignores it, its
    /// screens taking their scale from the host window's preferred fractional
    /// scale, which is the capture output's.
    pub fn set_app_screen_geometry(
        &self,
        display: &str,
        width: i32,
        height: i32,
        scale: f64,
        index: usize,
    ) -> Result<bool, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::outclient::set_screen_geometry(&path, index, (width, height), scale)
        }
        .map(|outcome| matches!(outcome, crate::wayland::outclient::ScaleOutcome::Applied))
        .map_err(Error::Capture)
    }

    /// Lay the app compositor's screens out at `rects` — `(x, y, width, height)`
    /// per screen in screen order — so the session arranges its desktop the way
    /// the capture outputs were placed rather than by its own default rule.
    /// A fallback ladder: `zwlr_output_management_v1` first, then KWin's
    /// `kde_output_management_v2` (positions only there — a nested KWin
    /// screen's size follows its host window). Returns how many were
    /// positioned; 0 = that compositor manages no outputs for clients.
    pub fn set_app_screen_layout(
        &self,
        display: &str,
        rects: Vec<(i32, i32, i32, i32)>,
    ) -> Result<usize, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            let placed = crate::wayland::outclient::set_screen_layout(&path, rects.clone())?;
            if placed == 0 {
                crate::wayland::kdeclient::set_screen_layout(&path, &rects)
            } else {
                Ok(placed)
            }
        }
        .map_err(Error::Capture)
    }

    /// The app compositor's enabled screens as `(name, x, y, width, height)` in
    /// screen order, which is what it did with a layout and a mode rather than
    /// what it was asked for — the readback `set_app_screen_geometry` has no
    /// other way to be checked against. The same ladder as
    /// `set_app_screen_layout` (zwlr, then KWin's output devices). Empty =
    /// that compositor manages no outputs for clients.
    pub fn list_app_screens(&self, display: &str) -> Result<Vec<crate::wayland::AppScreen>, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            let screens = crate::wayland::outclient::list_screens(&path)?;
            if screens.is_empty() {
                crate::wayland::kdeclient::list_screens(&path)
            } else {
                Ok(screens)
            }
        }
        .map_err(Error::Capture)
    }

    /// Whether the app compositor serves KWin's `zkde_screencast_unstable_v1`
    /// virtual outputs -- the rung selkies offers a second display on when the
    /// session serves no control socket. A registry read that touches no
    /// screen: whether the compositor registers the screen it grows is proven
    /// when a display asks for one (`add_app_screen` refuses one that does not).
    pub fn app_screen_control_offered(&self, display: &str) -> Result<bool, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::kdeclient::screen_control_offered(&path)
        }
        .map_err(Error::Capture)
    }

    /// Grow a screen named `name` on the app compositor, held open until
    /// `remove_app_screen`. The name is what `list_app_screens` reports and
    /// removal addresses; `width`/`height`/`scale` only seed the screen, whose
    /// size follows the capture output that adopts its host window.
    pub fn add_app_screen(
        &self,
        display: &str,
        name: &str,
        width: i32,
        height: i32,
        scale: f64,
    ) -> Result<(), Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::kdeclient::add_screen(&path, name, (width, height), scale)
        }
        .map_err(Error::Capture)
    }

    /// Remove a screen `add_app_screen` grew; the compositor's own
    /// output-destroy path returns its windows to the primary. False when no
    /// such screen is held.
    pub fn remove_app_screen(&self, name: &str) -> Result<bool, Error> {
        Ok(crate::wayland::kdeclient::remove_screen(name))
    }

    /// Hold the app compositor's screens past the first `keep` at a small size,
    /// so a session that opened more screens than there are capture outputs does
    /// not lay its desktop out across one nobody sees. Returns how many were
    /// resized (0 = that compositor manages no outputs for clients).
    pub fn hold_spare_app_screens(
        &self,
        display: &str,
        keep: usize,
        width: i32,
        height: i32,
    ) -> Result<usize, Error> {
        {
            let path = crate::wayland::wlclient::socket_path(display)
                .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())?;
            crate::wayland::outclient::hold_spare_screens(&path, keep, (width, height))
        }
        .map_err(Error::Capture)
    }

    /// Whether the app compositor advertises a data-control manager, which the other
    /// `clipboard_*_app` calls need where [`Self::clipboard_session_app`] says no; an error only
    /// when it could not be asked.
    pub fn clipboard_data_control_app(&self, display: &str) -> Result<bool, Error> {
        crate::wayland::dcclient::offers_data_control(&app_socket_path(display)?)
            .map_err(Error::Capture)
    }

    /// Whether the app compositor `display` is the captured host and that host's Mutter session
    /// carries its clipboard (`mutterclip`), which then serves the other `clipboard_*_app` calls
    /// for it in place of data-control. That clipboard is the CLIPBOARD selection alone: Mutter's
    /// session sets no other. An error while no host compositor is connected, which a caller may
    /// ask again about.
    pub fn clipboard_session_app(&self, display: &str) -> Result<bool, Error> {
        let path = app_socket_path(display)?;
        let compositor = running_compositor()
            .ok_or_else(|| Error::Compositor("wayland backend not running".into()))?;
        compositor
            .host_clipboard
            .hub_for(&path)
            .map(|hub| hub.is_some())
            .map_err(Error::Capture)
    }

    /// Mimes the app compositor's current selection offers (empty = nothing copied).
    pub fn clipboard_types_app(&self, display: &str) -> Result<Vec<String>, Error> {
        if let Some(hub) = session_hub(display) {
            return hub.types().map_err(Error::Capture);
        }
        (crate::wayland::dcclient::list_types(&app_socket_path(display)?)).map_err(Error::Capture)
    }

    /// The app compositor selection's payload for `mime`, or None when nothing is
    /// copied or the selection does not offer that mime.
    /// Another selection may take its place between two calls: a caller that judges the payload by
    /// the mimes, a password by its hint among them, asks for them again afterwards.
    pub fn clipboard_read_app(&self, display: &str, mime: &str) -> Result<Option<Vec<u8>>, Error> {
        if let Some(hub) = session_hub(display) {
            return hub.read(mime).map_err(Error::Capture);
        }
        let data = (crate::wayland::dcclient::read(&app_socket_path(display)?, mime))
            .map_err(Error::Capture)?;
        Ok(data)
    }

    /// Take the app compositor's selection, serving `entries` (mime, bytes) to
    /// every paster from a background thread until another client copies.
    pub fn clipboard_write_app(
        &self,
        display: &str,
        entries: Vec<(String, Vec<u8>)>,
    ) -> Result<(), Error> {
        if let Some(hub) = session_hub(display) {
            return hub.write(entries).map_err(Error::Capture);
        }
        (crate::wayland::dcclient::write(&app_socket_path(display)?, entries))
            .map_err(Error::Capture)
    }

    /// The mimes the selection `clipboard_write_app` last took has served to pasters,
    /// in order, once it has served more than `after` of them or `timeout_s` has
    /// passed (at most a minute). A selection Mutter's session took
    /// ([`Self::clipboard_session_app`]) reports none.
    pub fn clipboard_served_app(&self, after: usize, timeout_s: f64) -> Vec<String> {
        let timeout = Duration::from_secs_f64(if timeout_s.is_finite() {
            timeout_s.clamp(0.0, 60.0)
        } else {
            0.0
        });
        crate::wayland::dcclient::served(after, timeout)
    }

    /// Drop the app compositor's selection.
    pub fn clipboard_clear_app(&self, display: &str) -> Result<(), Error> {
        if let Some(hub) = session_hub(display) {
            return hub.clear().map_err(Error::Capture);
        }
        (crate::wayland::dcclient::clear(&app_socket_path(display)?)).map_err(Error::Capture)
    }

    /// Stop the selection watch for `display` (no-op without one).
    pub fn clipboard_unwatch_app(&self, display: &str) {
        if let Some(hub) = session_hub(display) {
            return hub.unwatch();
        }
        if let Ok(path) = app_socket_path(display) {
            crate::wayland::dcclient::unwatch(&path);
        }
    }

    /// The move's number (`pointer_location`), or None without a running compositor.
    pub fn inject_mouse_move(&self, x: f64, y: f64) -> Result<Option<u64>, Error> {
        running_compositor().map_or(Ok(None), |be| be.inject_mouse_move(x, y).map(Some))
    }

    /// The move's number (`pointer_location`), or None without a running compositor.
    pub fn inject_relative_mouse_move(&self, dx: f64, dy: f64) -> Result<Option<u64>, Error> {
        running_compositor().map_or(Ok(None), |be| {
            be.inject_relative_mouse_move(dx, dy).map(Some)
        })
    }

    pub fn inject_mouse_button(&self, btn: u32, state: u32) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_mouse_button(btn, state))
    }

    pub fn inject_pen(&self, sample: PenSample) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_pen(sample))
    }

    pub fn inject_mouse_scroll(&self, x: f64, y: f64) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_mouse_scroll(x, y))
    }

    /// `WaylandBackend.inject_finger_scroll`; nothing without a running compositor.
    pub fn inject_finger_scroll(&self, dx: f64, dy: f64) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_finger_scroll(dx, dy))
    }

    /// `WaylandBackend.inject_finger_scroll_end`; nothing without a running compositor.
    pub fn inject_finger_scroll_end(&self) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.inject_finger_scroll_end())
    }

    /// Where the Wayland compositor's pointer is, as `(x, y, scale, motion)`
    /// (`WaylandBackend.pointer_location`), or None without a running compositor or before its
    /// first pass. Under host capture the host's cursor answers, None before its first cursor
    /// meta or where the host paints its cursor. An X11 session reads its pointer from the X server.
    pub fn pointer_location(&self) -> Option<(f64, f64, f64, u64)> {
        running_compositor().and_then(|be| be.pointer_location())
    }

    /// Register the consumer of the Wayland compositor's text caret (`wayland::text_input`),
    /// `None` to withdraw it; a new one is told the caret at once. An X11 session reports none.
    pub fn set_text_caret_sink(&self, sink: Option<Arc<dyn crate::sink::TextCaretSink>>) {
        crate::wayland::text_input::set_sink(sink);
    }

    /// Toggle compositing the cursor into captured frames (the alternative to the
    /// out-of-band cursor callback): the X11 grab re-reads the flag per frame, Wayland
    /// forwards to the compositor.
    pub fn set_cursor_rendering(&self, enabled: bool) -> Result<(), Error> {
        let controls = self.inner.lock().unwrap().x11_controls();
        if let Some(c) = &controls {
            c.capture_cursor.store(enabled, Ordering::Relaxed);
            return Ok(());
        }
        running_compositor().map_or(Ok(()), |be| be.set_cursor_rendering(enabled))
    }

    pub fn get_xkb_keymap_string(&self) -> Result<String, Error> {
        running_compositor().map_or(Ok(String::new()), |be| be.get_xkb_keymap_string())
    }

    /// Compositor-side clipboard offer: serve one payload per `(mime, data)` entry.
    pub fn set_clipboard(&self, entries: Vec<(String, Vec<u8>)>) -> Result<(), Error> {
        match running_compositor() {
            Some(be) => be.set_clipboard(entries),
            None => Err(Error::Capture("wayland backend not running".into())),
        }
    }

    /// Set the seat's BASE xkb layout from RMLVO names; false when no backend runs or the
    /// layout fails to compile.
    pub fn set_xkb_layout(
        &self,
        layout: String,
        variant: String,
        options: String,
        model: String,
        rules: String,
    ) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| {
            be.set_xkb_layout(layout, variant, options, model, rules)
        })
    }

    /// Seat keyboard readback: `(pressed_keycodes, modifier_mask)`; empty when no backend runs.
    pub fn get_keyboard_state(&self) -> Result<(Vec<u32>, u32), Error> {
        running_compositor().map_or(Ok((Vec::new(), 0)), |be| be.get_keyboard_state())
    }

    /// Wait until the events of the input injected before this went out to the compositor's
    /// clients, so what reaches one by another path (KWin's fake input) lands behind them.
    pub fn sync_seat(&self) -> Result<(), Error> {
        running_compositor().map_or(Ok(()), |be| be.sync_seat())
    }

    /// The capture geometry actually live on the given display `(width, height, scale)`;
    /// `None` when no Wayland backend runs or the compositor did not answer in time (a
    /// timeout is distinct from a real answer so the caller treats it as unknown rather than
    /// "nothing to reconcile"). X11 has no compositor to read back and returns `None`.
    pub fn get_realized_geometry(&self, display_id: u32) -> Result<Option<(i32, i32, f64)>, Error> {
        running_compositor().map_or(Ok(None), |be| be.get_realized_geometry(display_id))
    }

    /// Lifecycle of this capture as `(state, last_error)`: `state` is `"running"`, `"failed"`,
    /// or `"idle"`; `last_error` gives the reason a start failed, or a caveat a live capture
    /// came up with (encoder fell back to CPU, host connect refused, a refused resize). The
    /// Wayland outcome is recorded by the compositor thread; the X11 outcome is the capture
    /// thread's own exit error. `display_id` selects a Wayland output; X11 ignores it.
    pub fn capture_state(&self, display_id: u32) -> (String, Option<String>) {
        let (backend, running, err) = {
            let st = self.inner.lock().unwrap();
            let running = st
                .controls
                .as_ref()
                .map(|c| &c.stop)
                .or(st.vnc_controls.as_ref().map(|c| &c.stop))
                .is_some_and(|stop| !stop.load(Ordering::Relaxed));
            let err = st
                .err
                .as_ref()
                .and_then(|e| e.lock().ok().and_then(|g| g.clone()));
            (st.backend, running, err)
        };
        match backend {
            1 | 3 => {
                let state = if running {
                    "running"
                } else if err.is_some() {
                    "failed"
                } else {
                    "idle"
                };
                (state.to_string(), err)
            }
            2 => wayland_capture_state(display_id),
            _ => ("idle".to_string(), None),
        }
    }

    /// Create an additional Wayland output (see `WaylandBackend.create_output`); false when
    /// no backend runs.
    pub fn create_output(
        &self,
        id: u32,
        width: i32,
        height: i32,
        x: i32,
        y: i32,
        scale: f64,
    ) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| {
            be.create_output(id, width, height, x, y, scale)
        })
    }

    /// Add a display over a rectangle of an existing Wayland output (see
    /// `WaylandBackend.create_view`); false when no backend runs.
    pub fn create_view(
        &self,
        id: u32,
        owner: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| {
            be.create_view(id, owner, x, y, width, height)
        })
    }

    /// Resize a Wayland screen's output in place (see `WaylandBackend.resize_output`);
    /// false when no backend runs.
    pub fn resize_output(
        &self,
        id: u32,
        width: i32,
        height: i32,
        scale: f64,
    ) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| be.resize_output(id, width, height, scale))
    }

    /// Destroy a secondary Wayland output; false when no backend runs.
    pub fn destroy_output(&self, id: u32) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| be.destroy_output(id))
    }

    /// Move a Wayland output (the primary included) to layout offset `(x, y)`; false when
    /// no backend runs or the id is unknown.
    pub fn reposition_output(&self, id: u32, x: i32, y: i32) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| be.reposition_output(id, x, y))
    }

    /// Recreate the Wayland cursor theme at `size` pixels (named-cursor callbacks and the
    /// burned-in overlay); false when no backend runs or the size is non-positive.
    pub fn set_cursor_size(&self, size: i32) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| be.set_cursor_size(size))
    }

    /// Every live Wayland output as `(id, x, y, width, height, scale, capturing)`; empty
    /// when no backend runs.
    pub fn list_outputs(&self) -> Result<Vec<OutputDesc>, Error> {
        running_compositor().map_or(Ok(Vec::new()), |be| be.list_outputs())
    }

    /// Display capacity (see `WaylandBackend.output_capacity`); -1 when no backend runs.
    pub fn output_capacity(&self) -> Result<i64, Error> {
        running_compositor().map_or(Ok(-1), |be| be.output_capacity())
    }

    /// Move a window onto an output (fullscreened there); false when no backend runs.
    pub fn move_window_to_output(&self, window_id: u32, output_id: u32) -> Result<bool, Error> {
        running_compositor().map_or(Ok(false), |be| {
            be.move_window_to_output(window_id, output_id)
        })
    }

    /// Every mapped window as `(window_id, title, app_id, output_id, waiting)`; empty when
    /// no backend runs.
    pub fn list_windows(&self) -> Result<Vec<WindowDesc>, Error> {
        running_compositor().map_or(Ok(Vec::new()), |be| be.list_windows())
    }

    /// Begin a capture delivering every frame to `sink`, on the backend `settings` select
    /// (`CaptureSettings::wants_wayland`): the shared compositor's display `display_id`, or
    /// an X11 capture of this instance's own. A start on a Wayland display this instance
    /// already captures reconfigures it in place; any other start stops what ran before.
    pub fn start_capture(
        &self,
        sink: Arc<dyn crate::sink::FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        let rs = settings;
        crate::log::set_debug(rs.debug_logging);
        let display_id = rs.display_id;
        let wants_wayland = rs.vnc_url.is_empty() && rs.wants_wayland();
        let live_wayland_restart = wants_wayland
            && {
                let st = self.inner.lock().unwrap();
                st.backend == 2 && st.wl_display == display_id
            }
            && wayland_owners().lock().unwrap().get(&display_id) == Some(&self.id)
            && wayland_alive().lock().unwrap().contains(&display_id);
        if !live_wayland_restart {
            self.stop_internal()?;
        }

        if !rs.vnc_url.is_empty() {
            SHUTDOWN.store(false, Ordering::Relaxed);
            return self.start_vnc_capture(sink, rs);
        }

        if wants_wayland {
            let be = ensure_compositor(
                rs.width,
                rs.height,
                rs.render_node_path.clone(),
                rs.auto_gpu.clone(),
                rs.encode_node_path.clone(),
                rs.cursor_size,
            )?;
            be.start_capture(sink, rs)?;
            wayland_owners().lock().unwrap().insert(display_id, self.id);
            {
                let mut st = self.inner.lock().unwrap();
                st.backend = 2;
                st.wl_display = display_id;
            }
            return Ok(());
        }

        // A fresh start proves the interpreter is alive: clear the teardown flag the atexit
        // sweep may have set (the Wayland start path already does the same), or the delivery
        // thread below would drop every frame.
        SHUTDOWN.store(false, Ordering::Relaxed);
        let mut rs = rs;
        if rs.encode_node_index < -1 {
            if let Some(picked) = auto_render_node(&rs.auto_gpu)
                && let Some(idx) = render_node_index(&picked)
            {
                println!("[X11] AUTO_GPU selected {picked}.");
                rs.encode_node_index = idx;
            } else if let Some(idx) = first_render_node_index() {
                rs.encode_node_index = idx;
            }
        }

        println!(
            "[X11] Configuring Output: {}x{} @ {:.2} FPS (Encode Node: {})",
            rs.width, rs.height, rs.target_fps, rs.encode_node_index
        );

        let controls = Arc::new(crate::x11::Controls::new(&rs));
        crate::x11::cursor::set_size_cap(rs.cursor_size_cap);
        live_x11().lock().unwrap().push(controls.clone());
        if let Some(other) = self
            .inner
            .lock()
            .unwrap()
            .starting
            .replace(controls.clone())
        {
            other.stop.store(true, Ordering::Relaxed);
        }
        let c2 = controls.clone();
        let c3 = controls.clone();
        let cb = sink;
        let err_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let err_slot2 = err_slot.clone();

        // The consumer runs on its own thread (as the Wayland backend and pcmflux
        // do) so encode(N+1) never serializes behind deliver(N). Bounded at one
        // in-flight frame: a slower consumer backpressures the encoder by exactly
        // one frame instead of growing a queue, and no frame is ever dropped.
        let (deliver_tx, deliver_rx) = std::sync::mpsc::sync_channel::<Delivery>(1);
        let opening = crate::still::opening(rs.width, rs.height);
        let deliver_handle = thread::spawn(move || {
            crate::boost_thread_priority(-10);
            cb.still(opening);
            while let Ok(delivery) = deliver_rx.recv() {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    continue;
                }
                match delivery {
                    Delivery::Frame(frame) => cb.frames(frame),
                    Delivery::Still(updates) => cb.still(updates),
                }
            }
        });
        let deliver_thread_id = deliver_handle.thread().id();

        if rs.still_lossless {
            let still_tx = deliver_tx.clone();
            *controls.still_sink.lock().unwrap() = Some(Box::new(move |updates| {
                let _ = still_tx.send(Delivery::Still(updates));
            }));
        }
        let report = controls.report.clone();
        let on_frame = move |frame: Vec<EncodedStripe>| {
            report.tally(&frame);
            // Blocks only when the single slot is still occupied (consumer more
            // than one frame behind); a dropped receiver (stop) discards.
            let _ = deliver_tx.send(Delivery::Frame(frame));
        };

        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (etid_tx, etid_rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            crate::boost_thread_priority(-15);
            let _ = tid_tx.send(thread::current().id());
            let res = crate::x11::run_capture(rs, c2, etid_tx, on_frame);
            c3.stop.store(true, Ordering::Release);
            if let Err(msg) = res {
                eprintln!("[X11] capture error: {msg}");
                if let Ok(mut g) = err_slot2.lock() {
                    *g = Some(msg);
                }
            }
            // run_capture has joined its encode thread by now (NVENC/CUDA session dropped),
            // so the atexit sweep may finalize the interpreter without racing that drop.
            c3.finished.store(true, Ordering::Release);
        });
        let (tid, etid_res, etid_rx) = {
            let tid = tid_rx.recv().ok();
            let etid_res = etid_rx.recv_timeout(std::time::Duration::from_secs(2));
            (tid, etid_res, etid_rx)
        };
        let mut late_etid_rx = None;
        let etid = match etid_res {
            Ok(id) => Some(id),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                live_x11()
                    .lock()
                    .unwrap()
                    .retain(|x| !Arc::ptr_eq(x, &controls));
                let mut st = self.inner.lock().unwrap();
                if !st
                    .starting
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &controls))
                {
                    return Ok(());
                }
                st.starting = None;
                drop(st);
                let msg = err_slot
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "X11 capture thread exited during start".to_string());
                return Err(Error::Capture(msg));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Slow pre-spawn X11 setup: the id will still arrive on this
                // channel. Keep the receiver so stop_internal can late-resolve
                // it — a None id would blind the re-entrant-stop guard.
                late_etid_rx = Some(etid_rx);
                None
            }
        };
        let mut st = self.inner.lock().unwrap();
        if !st
            .starting
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &controls))
        {
            drop(st);
            live_x11()
                .lock()
                .unwrap()
                .retain(|x| !Arc::ptr_eq(x, &controls));
            {
                join_within(handle, "capture");
                join_within(deliver_handle, "delivery");
            };
            return Ok(());
        }
        st.starting = None;
        // Take the monitor reference BEFORE publishing the capture: a stop that
        // observes this capture must always find the reference it is to release.
        crate::x11::cursor::acquire();
        st.backend = 1;
        st.cursor_ref = true;
        st.controls = Some(controls);
        st.handle = Some(handle);
        st.cap_thread_id = tid;
        st.encode_thread_id = etid;
        st.encode_tid_rx = late_etid_rx;
        st.deliver_handle = Some(deliver_handle);
        st.deliver_thread_id = Some(deliver_thread_id);
        st.err = Some(err_slot);
        drop(st);
        Ok(())
    }

    /// How long a VNC start waits for the handshake. A console bridged over a cluster API,
    /// such as KubeVirt's `virtctl vnc --proxy-only`, was measured taking about 20 s to send
    /// ServerInit on a fresh connection, so the local desktop's shorter start budget does not
    /// fit a remote framebuffer.
    const VNC_START_TIMEOUT: Duration = Duration::from_secs(60);

    /// Start the VNC capture: dial `settings.vnc_url`, decode its framebuffer into BGRA,
    /// and encode it through the software H.264 session: a delivery thread bounded at one
    /// in-flight frame, and a capture thread whose `started` handshake this waits for.
    fn start_vnc_capture(
        &self,
        sink: Arc<dyn crate::sink::FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        let mut rs = settings;
        // The VNC encoder runs the software H.264 rung regardless of what was asked;
        // say so where the ask would have gone elsewhere.
        if rs.codec != Codec::H264 {
            eprintln!(
                "[VNC] {} is not served by the VNC source; streaming H264 instead",
                rs.codec.display()
            );
            rs.codec = Codec::H264;
        }
        if rs.video_bitrate_kbps <= 0 {
            rs.video_bitrate_kbps = 8_000;
        }
        println!(
            "[VNC] Configuring remote framebuffer capture: {}x{} @ {:.2} FPS",
            rs.width, rs.height, rs.target_fps
        );

        let controls = crate::vnc::Controls::new();
        let cb = sink;
        let err_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let err_slot2 = err_slot.clone();

        // The delivery thread: one in-flight frame, backpressure by exactly one frame, nothing
        // dropped.
        let (deliver_tx, deliver_rx) = std::sync::mpsc::sync_channel::<Vec<EncodedStripe>>(1);
        let deliver_handle = thread::spawn(move || {
            crate::boost_thread_priority(-10);
            while let Ok(frame) = deliver_rx.recv() {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    continue;
                }
                cb.frames(frame);
            }
        });
        let deliver_thread_id = deliver_handle.thread().id();

        let on_frame = move |frame: Vec<EncodedStripe>| {
            let _ = deliver_tx.send(frame);
        };

        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let started_err = started_tx.clone();
        {
            let mut st = self.inner.lock().unwrap();
            if let Some(other) = st.vnc_controls.replace(controls.clone()) {
                other.stop.store(true, Ordering::Relaxed);
            }
        }
        let c2 = controls.clone();
        let c3 = controls.clone();
        let handle = thread::spawn(move || {
            crate::boost_thread_priority(-15);
            let _ = tid_tx.send(thread::current().id());
            let res = crate::vnc::run_capture(rs, c2, started_tx, on_frame);
            c3.stop.store(true, Ordering::Release);
            if let Err(e) = res {
                let _ = started_err.send(Err(e.clone()));
                eprintln!("[VNC] capture error: {e}");
                if let Ok(mut g) = err_slot2.lock() {
                    *g = Some(e);
                }
            }
        });
        let tid = tid_rx.recv().ok();
        let failure = match started_rx.recv_timeout(Self::VNC_START_TIMEOUT) {
            Ok(Ok(())) => None,
            Ok(Err(msg)) => Some(msg),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some(
                err_slot
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "the VNC capture thread exited during start".to_string()),
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                controls.stop.store(true, Ordering::Relaxed);
                Some("the VNC capture did not come up within 60 s".to_string())
            }
        };
        if let Some(msg) = failure {
            let superseded = {
                let st = self.inner.lock().unwrap();
                !st.vnc_controls
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &controls))
            };
            join_within(handle, "capture");
            join_within(deliver_handle, "delivery");
            if superseded {
                return Ok(());
            }
            return Err(Error::Capture(msg));
        }
        let mut st = self.inner.lock().unwrap();
        if !st
            .vnc_controls
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &controls))
        {
            drop(st);
            join_within(handle, "capture");
            join_within(deliver_handle, "delivery");
            return Ok(());
        }
        // The connection is live: the session's keys and pointer route into the RFB
        // event stream while this capture owns the instance.
        crate::vnc::set_live_input(&controls);
        st.backend = 3;
        st.handle = Some(handle);
        st.cap_thread_id = tid;
        st.deliver_handle = Some(deliver_handle);
        st.deliver_thread_id = Some(deliver_thread_id);
        st.err = Some(err_slot);
        drop(st);
        Ok(())
    }

    /// Retune the live per-frame knobs (`LiveTunables::from_settings`) of a running capture
    /// without restarting it.
    pub fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), Error> {
        let rs = settings;
        let t = LiveTunables::from_settings(rs);
        if let Some(c) = self.vnc_controls() {
            *c.tunables.lock().unwrap() = Some(t);
            c.tunables_dirty.store(true, Ordering::Release);
            return Ok(());
        }
        let (backend, controls, did) = {
            let st = self.inner.lock().unwrap();
            (st.backend, st.x11_controls(), st.wl_display)
        };
        match backend {
            0 | 1 => {
                if let Some(c) = &controls {
                    c.capture_cursor.store(t.capture_cursor, Ordering::Relaxed);
                    *c.tunables.lock().unwrap() = Some(t);
                    c.tunables_dirty.store(true, Ordering::Release);
                    crate::x11::cursor::set_size_cap(rs.cursor_size_cap);
                }
            }
            2 => wayland_update_tunables(did, t),
            _ => {}
        }
        Ok(())
    }

    /// Register the consumer of what client applications copy to the compositor's clipboard.
    pub fn set_clipboard_sink(
        &self,
        sink: Arc<dyn crate::sink::ClipboardSink>,
    ) -> Result<(), Error> {
        match running_compositor() {
            Some(be) => be.set_clipboard_sink(sink),
            None => Err(Error::Compositor("wayland backend not running".into())),
        }
    }

    /// Report every selection change of the application compositor `display` to `watch`,
    /// from a thread of its own; a second watch on the same display replaces the first.
    pub fn clipboard_watch_app(
        &self,
        display: &str,
        watch: Arc<dyn crate::sink::SelectionWatch>,
    ) -> Result<(), Error> {
        if let Some(hub) = session_hub(display) {
            hub.watch(watch);
            return Ok(());
        }
        crate::wayland::dcclient::watch(&app_socket_path(display)?, watch).map_err(Error::Capture)
    }
}

/// Best-effort teardown: flag the capture thread to exit without joining.
///
/// Joining would need the GIL (the thread calls back into Python), which `Drop` cannot safely take,
/// so this only sets the stop flag; the actual join is left to an explicit `stop_capture` or the
/// atexit sweep.
impl Drop for ScreenCapture {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.lock() {
            if let Some(c) = &st.vnc_controls {
                c.stop.store(true, Ordering::Relaxed);
                crate::vnc::clear_live_input(c);
            }
            if let Some(c) = &st.controls {
                c.stop.store(true, Ordering::Relaxed);
            }
            // A Wayland capture is owned by this instance: release it, or a GC'd handle
            // would leave the compositor encoding and delivering forever.
            if st.backend == 2 && !crate::SHUTDOWN.load(Ordering::Relaxed) {
                let did = st.wl_display;
                let owned = {
                    let mut owners = wayland_owners().lock().unwrap();
                    if owners.get(&did) == Some(&self.id) {
                        owners.remove(&did);
                        true
                    } else {
                        false
                    }
                };
                if owned
                    && let Some(slot) = WAYLAND_BACKEND.get()
                    && let Some(be) = slot.lock().unwrap().as_ref()
                {
                    let _ = be.stop_capture(did);
                }
            }
            // Pair the cursor-monitor acquire from start_capture: a dropped
            // handle that never got stop_capture would pin the refcount and its
            // monitor thread forever.
            if std::mem::take(&mut st.cursor_ref) && !crate::SHUTDOWN.load(Ordering::Relaxed) {
                crate::x11::cursor::release();
            }
        }
    }
}

/// The `pixelflux` Python module: registers the exported classes and functions, and hooks
/// `_stop_all_captures` into `atexit` so every live capture is stopped before interpreter shutdown.
/// Socket path for a Wayland display name, with the ABI methods' error shape.
fn app_socket_path(display: &str) -> Result<String, String> {
    crate::wayland::wlclient::socket_path(display)
        .ok_or_else(|| "XDG_RUNTIME_DIR is unset".to_string())
}

/// The hub that carries the clipboard of the app compositor `display`, where that is the
/// captured host and its Mutter session carries one ([`ScreenCapture::clipboard_session_app`]).
fn session_hub(display: &str) -> Option<Arc<crate::wayland::mutterclip::Hub>> {
    let path = app_socket_path(display).ok()?;
    running_compositor()?
        .host_clipboard
        .hub_for(&path)
        .ok()
        .flatten()
}

/// Stop every live capture ahead of the process's exit, and raise the consumer-gone gate first
/// so no detached thread calls a sink again.
///
/// An active recording is finalized first, so its last buffered MP4 sample is flushed and its
/// own capture stops through the normal path. The cursor sinks (the X11 monitor's and a
/// never-applied compositor stash) are dropped, every X11 capture's stop flag is set and each
/// thread waited for (bounded): it joins its own encode thread on the way out, dropping the
/// NVENC/CUDA session, and a process exiting while that drop is in flight segfaults. A live
/// Wayland capture is stopped over the command channel and the calloop waited for the same
/// way through a barrier. A brief grace sleep lets the stops be observed. The Python bridge
/// runs this from `atexit`; a Rust host calls it before `main` returns.
pub fn shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
    crate::recorder::finalize_on_exit();
    *PENDING_CURSOR_CALLBACK.lock().unwrap() = None;
    crate::x11::cursor::shutdown();
    crate::wayland::dcclient::unwatch_all();
    if let Some(compositor) = running_compositor() {
        compositor.host_clipboard.unwatch();
    }
    let x11: Vec<Arc<crate::x11::Controls>> = live_x11().lock().unwrap().iter().cloned().collect();
    for c in &x11 {
        c.stop.store(true, Ordering::Relaxed);
    }
    if !x11.is_empty() {
        let deadline = Instant::now() + Duration::from_secs(2);
        for c in &x11 {
            while !c.finished.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    // The handle is cloned out of the slot so its mutex is released before the barrier wait:
    // a capture dropped meanwhile takes the same mutex.
    let be = WAYLAND_BACKEND
        .get()
        .and_then(|slot| slot.lock().unwrap().as_ref().cloned());
    if let Some(be) = be {
        let mut displays: Vec<u32> = wayland_alive().lock().unwrap().iter().copied().collect();
        if !displays.contains(&0) {
            displays.push(0);
        }
        for did in displays {
            let _ = be.stop_capture(did);
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
        if be.send(ThreadCommand::Barrier { reply: ack_tx }).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }
    wayland_owners().lock().unwrap().clear();
    wayland_alive().lock().unwrap().clear();
    std::thread::sleep(Duration::from_millis(50));
}

/// Start the built-in MP4 recorder on `path`: with `settings`, a recorder-owned H.264 capture
/// of the display and backend they name (any other codec is refused); without, the capture the
/// `PIXELFLUX_RECORD_*` environment describes. `audio_socket` names pcmflux's recording socket,
/// empty for none.
pub fn start_recording(
    path: String,
    settings: Option<CaptureSettings>,
    audio_socket: &str,
) -> Result<crate::recorder::RecordingStatus, Error> {
    let mut opts = crate::recorder::RecordOptions::from_env(path);
    if !audio_socket.is_empty() {
        opts.audio_socket = audio_socket.to_string();
    }
    if let Some(rs) = settings {
        if rs.codec != Codec::H264 {
            return Err(Error::Settings(
                "recording requires H.264 capture settings (codec='h264')".into(),
            ));
        }
        opts.display_id = rs.display_id;
        if let Some(explicit) = rs.use_wayland {
            opts.backend = Some(if explicit {
                crate::recorder::PreferredBackend::Wayland
            } else {
                crate::recorder::PreferredBackend::X11
            });
        }
        // Explicit settings are authoritative over the env knobs they subsume.
        opts.fps = 0.0;
        opts.bitrate_kbps = 0;
        opts.capture = Some(rs);
    }
    crate::recorder::start(opts).map_err(Error::Capture)
}

/// Start the built-in MP4 recorder on `path` with the capture the `PIXELFLUX_RECORD_*`
/// environment describes, on display `display_id` alone when given; without one, every screen
/// on Wayland, each into files of its own, the environment's display carrying the audio.
///
/// `dir` is the directory `path` names, as the caller opened it: every file of the recording
/// is created there by its last component, `O_NOFOLLOW`, so a link swapped into `path` after
/// the caller checked it cannot move a file elsewhere, and the status reports each by its name
/// under `path`'s directory. A directory the caller could not open is the failure creating the
/// named file reports, in turn with the recorder's other refusals.
///
/// No file already in `dir` is written over: every file of the recording is created new
/// (`O_EXCL`), the first at `path` or, where that is taken, at the first free name of `-2`,
/// `-3` before the extension, which the status reports as the recording's path and its next
/// files are named after, a name taken meanwhile skipped too.
pub fn start_recording_screens(
    dir: std::io::Result<std::os::fd::OwnedFd>,
    path: String,
    display_id: Option<u32>,
    audio_socket: &str,
) -> Result<crate::recorder::RecordingStatus, Error> {
    let mut opts = crate::recorder::RecordOptions::from_env(path);
    opts.dir = match dir {
        Ok(fd) => crate::recorder::RecordDir::Held(Arc::new(fd)),
        Err(e) => crate::recorder::RecordDir::Unopened(Arc::new(e)),
    };
    opts.existing = crate::recorder::Existing::Keep;
    if !audio_socket.is_empty() {
        opts.audio_socket = audio_socket.to_string();
    }
    match display_id {
        Some(id) => opts.display_id = id,
        None => opts.all_screens = true,
    }
    crate::recorder::start(opts).map_err(Error::Capture)
}

/// Finalize the recording in progress and report what it wrote.
pub fn stop_recording() -> Result<crate::recorder::RecordingStatus, Error> {
    crate::recorder::stop().map_err(Error::Capture)
}

/// The recording in progress or last finished, `None` where none was started.
pub fn recording_status() -> Option<crate::recorder::RecordingStatus> {
    crate::recorder::status()
}

/// Start the standalone Computer-Use HTTP server on `bind`, every request carrying `token`
/// where one is given (`computer_use::server`).
#[cfg(feature = "computer-use-server")]
pub fn start_computer_use(bind: &str, token: Option<&str>) -> Result<(), Error> {
    crate::computer_use::server::start_cu_server(bind, token).map_err(Error::Capture)
}

/// A PNG of display `display` as the capture backend sees it now.
pub fn screenshot_png(display: u32) -> Result<Vec<u8>, Error> {
    crate::computer_use::resolve_backend()
        .and_then(|b| b.screenshot_png(display))
        .map_err(Error::Capture)
}
