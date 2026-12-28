/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! [`ScreenCapture`] on Windows, the handle a consumer starts, steers, and stops a capture of one
//! monitor with, or of a VNC server the settings name, and the shutdown that acts on every capture
//! of the process.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::cursor;
use super::monitors::{self, OutputDesc};
use super::run::{self, Controls, Sinks};
use crate::encoders::Codec;
use crate::encoders::reference::ReferenceReport;
use crate::encoders::software::EncodedStripe;
use crate::sink::Delivery;
use crate::vnc::Remote;
use crate::{
    CaptureSettings, Error, LiveTunables, SHUTDOWN, StreamInfo, StreamStats, capture_remote,
    join_within,
};

/// How long a start waits for its source and its encoder to come up.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the process's end waits for the captures to let their encoders go.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// The controls of every live capture, which its thread holds one of until it ends, so a shutdown
/// reaches those whose handle is gone.
static LIVE: Mutex<Vec<Arc<Controls>>> = Mutex::new(Vec::new());

/// The capture a handle runs.
#[derive(Default)]
struct State {
    /// Set as the capture's thread starts, before the start has proven it live, so a stop
    /// arriving meanwhile reaches it.
    controls: Option<Arc<Controls>>,
    /// The capture came up: its threads are this handle's to join.
    running: bool,
    handle: Option<thread::JoinHandle<()>>,
    deliver_handle: Option<thread::JoinHandle<()>>,
    /// Why the capture's thread ended, once it has.
    err: Option<Arc<Mutex<Option<String>>>>,
}

/// The capture handle a consumer holds: one monitor at a time, on threads of its own.
pub struct ScreenCapture {
    /// The number its cursor sink is registered under.
    id: u64,
    inner: Mutex<State>,
    /// The capture of a VNC server, which holds one while the settings name one.
    remote: capture_remote::ScreenCapture,
}

impl Default for ScreenCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCapture {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::default(),
            remote: capture_remote::ScreenCapture::new(),
        }
    }

    /// Have `with` tell the running capture something; nothing without one.
    fn tell(&self, with: impl FnOnce(&Controls)) -> Result<(), Error> {
        let controls = self.inner.lock().unwrap().controls.clone();
        if let Some(controls) = controls {
            with(&controls);
        }
        Ok(())
    }

    /// The controls of a capture that came up.
    fn running(&self) -> Option<Arc<Controls>> {
        let state = self.inner.lock().unwrap();
        state.controls.clone().filter(|_| state.running)
    }

    /// Stop this capture: flag its thread, which lets the source and the encoder go as it ends,
    /// then join it and the delivery thread behind it. A stop arriving on either thread cannot
    /// join itself, so it leaves them to end on the flag, and a capture still starting is only
    /// flagged: its start joins it and publishes nothing.
    pub fn stop_capture(&self) -> Result<(), Error> {
        self.remote.stop_capture()?;
        let state = std::mem::take(&mut *self.inner.lock().unwrap());
        let Some(controls) = state.controls else {
            return Ok(());
        };
        controls.stop.store(true, Ordering::Relaxed);
        let here = thread::current().id();
        let threads = [
            (state.handle, "capture"),
            (state.deliver_handle, "delivery"),
        ];
        if threads
            .iter()
            .any(|(h, _)| h.as_ref().is_some_and(|h| h.thread().id() == here))
        {
            return Ok(());
        }
        for (handle, what) in threads {
            if let Some(handle) = handle {
                join_within(handle, "Windows", what);
            }
        }
        Ok(())
    }

    /// The codec this capture streams, by name: the one asked for, or the one its encoder was
    /// demoted to. None before a start and after a stop.
    pub fn active_codec(&self) -> Result<Option<String>, Error> {
        if self.remote.holds() {
            return self.remote.active_codec();
        }
        Ok(self
            .running()
            .and_then(|c| Codec::from_id(c.codec.load(Ordering::Relaxed)))
            .map(|codec| codec.name().to_string()))
    }

    /// What this capture streams and how it got there, or None before a start and after a stop.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        if self.remote.holds() {
            return self.remote.stream_info();
        }
        Some(StreamInfo {
            info: self.running()?.report.info(),
            renderer: None,
        })
    }

    /// Cumulative counters of this capture since it started and the extremes since the previous
    /// read, or None without one.
    pub fn stream_stats(&self) -> Option<StreamStats> {
        if self.remote.holds() {
            return self.remote.stream_stats();
        }
        let report = self.running()?.report.clone();
        Some(StreamStats {
            totals: report.totals(),
            peaks: report.take_peaks(),
        })
    }

    pub fn request_idr_frame(&self) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.request_idr_frame();
        }
        self.tell(|c| c.force_idr.store(true, Ordering::Release))
    }

    /// Send every tile of a still screen again without a key frame (`StillUpdate::Restart`), for a
    /// client that asked for them after the key frame it joined on. Nothing where the capture
    /// sends none (`CaptureSettings::still_lossless`).
    pub fn request_still(&self) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.request_still();
        }
        self.tell(|c| c.still_wanted.store(true, Ordering::Relaxed))
    }

    /// A client lost frame `frame_id`, or its sender `withheld` it to hold the stream to a rate:
    /// the frames after it stop predicting from it, or a key frame follows where the encoder
    /// cannot leave it out.
    pub fn invalidate_reference(&self, frame_id: u16, withheld: bool) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.invalidate_reference(frame_id, withheld);
        }
        self.tell(|c| {
            c.reference_reports.lock().unwrap().push(if withheld {
                ReferenceReport::Withheld(frame_id)
            } else {
                ReferenceReport::Lost(frame_id)
            });
        })
    }

    /// Every client holds frame `frame_id`, or where not `held` was sent it, which an encoder
    /// that keeps long-term references predicts its recovery from.
    pub fn acknowledge_reference(&self, frame_id: u16, held: bool) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.acknowledge_reference(frame_id, held);
        }
        self.tell(|c| {
            c.reference_reports.lock().unwrap().push(if held {
                ReferenceReport::Held(frame_id)
            } else {
                ReferenceReport::Sent(frame_id)
            });
        })
    }

    /// Apply a live target-bitrate (kbps) change to the running capture.
    pub fn update_video_bitrate(&self, kbps: i32) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.update_video_bitrate(kbps);
        }
        self.tell(|c| {
            c.bitrate_kbps.store(kbps, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        })
    }

    /// Apply the rate (kbps) the path the stream crosses carries, 0 where nothing measures it.
    pub fn update_link_rate(&self, kbps: i32) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.update_link_rate(kbps);
        }
        self.tell(|c| c.link_kbps.store(kbps, Ordering::Relaxed))
    }

    pub fn update_framerate(&self, fps: f64) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.update_framerate(fps);
        }
        self.tell(|c| {
            c.fps_bits.store(fps.max(1.0).to_bits(), Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        })
    }

    /// The display's own refresh (`CaptureSettings::display_fps`), which on Windows is the
    /// monitor's mode and not a capture's to set.
    pub fn update_display_rate(&self, _fps: f64) -> Result<(), Error> {
        Ok(())
    }

    /// Live CBR VBV change, as a multiple of one frame's bit budget (<= 0 = policy default).
    pub fn update_vbv_multiplier(&self, multiplier: f64) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.update_vbv_multiplier(multiplier);
        }
        self.tell(|c| {
            c.vbv_mult_milli
                .store((multiplier * 1000.0).round() as i32, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        })
    }

    /// Retune the live per-frame knobs (`LiveTunables::from_settings`) of a running capture.
    pub fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.update_tunables(settings);
        }
        self.tell(|c| {
            cursor::set_size_cap(settings.cursor_size_cap);
            *c.tunables.lock().unwrap() = Some(LiveTunables::from_settings(settings));
        })
    }

    /// Have the pointer drawn into the captured pictures, in place of handing it to the cursor
    /// sink's consumer to draw.
    pub fn set_cursor_rendering(&self, enabled: bool) -> Result<(), Error> {
        if self.remote.holds() {
            return self.remote.set_cursor_rendering(enabled);
        }
        self.tell(|c| *c.cursor_rendering.lock().unwrap() = Some(enabled))
    }

    /// Register this capture's consumer of cursor images, or withdraw it with `None`. The pointer
    /// is the desktop's, so the latest registration of the process is served, and as it leaves
    /// the one before it again.
    pub fn set_cursor_sink(
        &self,
        sink: Option<Arc<dyn crate::sink::CursorSink>>,
    ) -> Result<(), Error> {
        self.remote.set_cursor_sink(sink.clone())?;
        cursor::set_sink(self.id, sink);
        Ok(())
    }

    /// Show the monitor at `width` x `height` from here on. The capture is of the whole monitor,
    /// wherever it is, and follows its mode by itself, but never streams more than this size.
    ///
    /// # Errors
    /// `width` or `height` is not above zero, or the capture is of another machine's screen, whose
    /// size is asked for through [`Self::remote`].
    pub fn update_capture_region(
        &self,
        _x: i32,
        _y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), Error> {
        if width <= 0 || height <= 0 {
            return Err(Error::Capture(
                "a Windows capture is of a monitor and takes no region without a size".into(),
            ));
        }
        if self.remote.holds() {
            return Err(Error::Capture(
                "a VNC capture has the server's whole framebuffer; ask for a size through remote()"
                    .into(),
            ));
        }
        self.tell(|c| *c.size.lock().unwrap() = Some((width, height)))
    }

    /// Whether the capture delivers what its monitor shows: false once it stopped, failed, or has
    /// been without its monitor or its device for seconds.
    pub fn is_capturing(&self) -> bool {
        if self.remote.holds() {
            return self.remote.is_capturing();
        }
        self.running()
            .is_some_and(|c| !c.stop.load(Ordering::Relaxed) && !c.gone.load(Ordering::Acquire))
    }

    /// Why the capture's thread ended by itself, once it has.
    pub(crate) fn ended(&self) -> Option<String> {
        let state = self.inner.lock().unwrap();
        state.err.as_ref()?.lock().unwrap().clone()
    }

    /// Lifecycle of this capture as `(state, last_error)`: `running`, with why where its source is
    /// being opened again, `failed` with the reason, or `idle`.
    pub fn capture_state(&self, display_id: u32) -> (String, Option<String>) {
        if self.remote.holds() {
            return self.remote.capture_state(display_id);
        }
        let (ended, lost) = {
            let state = self.inner.lock().unwrap();
            (
                state.err.as_ref().and_then(|e| e.lock().unwrap().clone()),
                state
                    .controls
                    .as_ref()
                    .and_then(|c| c.lost.lock().unwrap().clone()),
            )
        };
        let state = if self.is_capturing() {
            "running"
        } else if ended.is_some() || lost.is_some() {
            "failed"
        } else {
            "idle"
        };
        (state.to_string(), ended.or(lost))
    }

    /// Every monitor, whether or not this handle captures it.
    pub fn list_outputs(&self) -> Result<Vec<OutputDesc>, Error> {
        Ok(monitors::outputs())
    }

    /// The remote machine the capture shows, for its keys, pointer, and size, where it is one.
    pub fn remote(&self) -> Option<Remote> {
        self.remote.remote()
    }

    /// Give the server of a remote capture the text among `entries`.
    pub fn set_clipboard(&self, entries: Vec<(String, Vec<u8>)>) -> Result<(), Error> {
        self.remote.set_clipboard(entries)
    }

    /// Register the consumer of what the server of a remote capture copies.
    pub fn set_clipboard_sink(
        &self,
        sink: Arc<dyn crate::sink::ClipboardSink>,
    ) -> Result<(), Error> {
        self.remote.set_clipboard_sink(sink)
    }

    /// Begin a capture of the VNC server `settings` name, or else of monitor `settings.display_id`, delivering every frame to `sink`, once
    /// whatever this handle captured before has stopped. Returns when the source and the encoder
    /// are up, or why they are not. While Windows shows a desktop of its own that refuses the
    /// capture, it returns too, and the frames start once the user's is back.
    pub fn start_capture(
        &self,
        sink: Arc<dyn crate::sink::FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        self.stop_capture()?;
        if !settings.vnc_url.is_empty() {
            return self.remote.start_capture(sink, settings);
        }
        crate::log::set_debug(settings.debug_logging);
        SHUTDOWN.store(false, Ordering::Relaxed);
        cursor::set_size_cap(settings.cursor_size_cap);
        println!(
            "[Windows] Configuring Output: {}x{} @ {:.2} FPS (Monitor: {}, Encode Node: {})",
            settings.width,
            settings.height,
            settings.target_fps,
            settings.display_id,
            settings.encode_node_index
        );
        if !settings.recording_socket.is_empty() {
            eprintln!("[Windows] The recording socket is a Unix one; nothing is served on it.");
        }

        let controls = Arc::new(Controls::new(&settings));
        let err: Arc<Mutex<Option<String>>> = Arc::default();
        // One batch in flight: a slower consumer holds the encoder back by exactly that and no
        // frame is dropped, and encode(N+1) never waits behind deliver(N).
        let (deliver_tx, deliver_rx) = std::sync::mpsc::sync_channel::<Delivery>(1);
        let opening = crate::still::opening(settings.width, settings.height);
        let deliver_handle = thread::spawn(move || {
            crate::boost_thread_priority(-10);
            sink.still(opening);
            while let Ok(delivery) = deliver_rx.recv() {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    continue;
                }
                match delivery {
                    Delivery::Frame(frame) => sink.frames(frame),
                    Delivery::ChoppedFrame(frame, chop) => sink.frames_with_chop(frame, Some(chop)),
                    Delivery::Still(updates) => sink.still(updates),
                }
            }
        });
        let report = controls.report.clone();
        let still_tx = settings.still_lossless.then(|| deliver_tx.clone());
        let sinks = Sinks {
            frames: Box::new(move |frame: Vec<EncodedStripe>| {
                report.tally(&frame);
                let _ = deliver_tx.send(Delivery::Frame(frame));
            }),
            still: still_tx.map(|tx| -> crate::still::StillSink {
                Box::new(move |updates| {
                    let _ = tx.send(Delivery::Still(updates));
                })
            }),
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        self.inner.lock().unwrap().controls = Some(controls.clone());
        LIVE.lock().unwrap().push(controls.clone());
        let handle = {
            let (controls, err) = (controls.clone(), err.clone());
            thread::spawn(move || {
                let watched = cursor::Watched::new();
                let ended = run::run(settings, controls.clone(), &started_tx, sinks);
                controls.stop.store(true, Ordering::Release);
                if let Err(e) = ended {
                    eprintln!("[Windows] capture error: {e}");
                    *err.lock().unwrap() = Some(e.clone());
                    let _ = started_tx.send(Err(e));
                }
                LIVE.lock().unwrap().retain(|c| !Arc::ptr_eq(c, &controls));
                drop(watched);
            })
        };
        let failure = match started_rx.recv_timeout(START_TIMEOUT) {
            Ok(started) => started.err(),
            Err(RecvTimeoutError::Disconnected) => Some("the capture thread ended".to_string()),
            Err(RecvTimeoutError::Timeout) => Some(format!(
                "the capture did not come up within {} s",
                START_TIMEOUT.as_secs()
            )),
        };
        let mut state = self.inner.lock().unwrap();
        let ours = state
            .controls
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &controls));
        if ours && failure.is_none() {
            *state = State {
                controls: Some(controls),
                running: true,
                handle: Some(handle),
                deliver_handle: Some(deliver_handle),
                err: Some(err),
            };
            return Ok(());
        }
        if ours {
            *state = State {
                err: Some(Arc::new(Mutex::new(failure.clone()))),
                ..State::default()
            };
        }
        drop(state);
        controls.stop.store(true, Ordering::Relaxed);
        join_within(handle, "Windows", "capture");
        join_within(deliver_handle, "Windows", "delivery");
        // A stop or a newer start took this one's place, and its outcome is theirs.
        match failure {
            Some(why) if ours => Err(Error::Capture(why)),
            _ => Ok(()),
        }
    }
}

/// Flag a dropped handle's capture to stop; its threads own all they touched and end alone.
impl Drop for ScreenCapture {
    fn drop(&mut self) {
        let _ = self.tell(|c| c.stop.store(true, Ordering::Relaxed));
        cursor::set_sink(self.id, None);
    }
}

/// Stop every live capture ahead of the process's exit, and raise the consumer-gone gate first
/// so no thread left behind calls a sink again. An active recording is finalized ahead of them, so
/// its last frame is written. Each capture lets its encoder go on its own
/// thread, which is waited for, bounded: a process that ends within it leaves the driver a
/// session to clean up.
pub fn shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
    crate::recorder::finalize_on_exit();
    cursor::shutdown();
    crate::vnc::shutdown();
    for c in LIVE.lock().unwrap().iter() {
        c.stop.store(true, Ordering::Relaxed);
    }
    let until = Instant::now() + SHUTDOWN_WAIT;
    while !LIVE.lock().unwrap().is_empty() && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
}

/// A PNG of monitor `display` as the desktop shows it now.
pub fn screenshot_png(display: u32) -> Result<Vec<u8>, Error> {
    crate::computer_use::resolve_backend()
        .and_then(|b| b.screenshot_png(display))
        .map_err(Error::Capture)
}

#[cfg(test)]
mod tests {
    use super::super::secure::{Handed, Order, Painter, SecureDesktop, install_secure_desktop};
    use super::*;
    use crate::webcam::decode::{Decoder, VideoDecoder};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::mpsc::{Receiver, channel};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CDS_FULLSCREEN, ChangeDisplaySettingsW, CreateSolidBrush, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DM_PELSHEIGHT, DM_PELSWIDTH, DeleteObject, FillRect, GetDC, ReleaseDC,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK,
        OpenInputDesktop, SwitchDesktop,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG,
        PM_REMOVE, PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
        WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    /// How long any one thing may take on a slow machine.
    const PATIENCE: Duration = Duration::from_secs(20);

    unsafe extern "system" fn procedure(
        window: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        // SAFETY: hands the message on as it came.
        unsafe { DefWindowProcW(window, message, w, l) }
    }

    /// The desktop is one, so the tests that draw on it take turns.
    static DESKTOP: Mutex<()> = Mutex::new(());

    /// A window over the top left of the primary monitor in one gray, on a thread of its own.
    struct Window {
        gray: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Window {
        const SIZE: i32 = 400;

        fn open(gray: u8) -> Self {
            let gray = Arc::new(AtomicU32::new(u32::from(gray)));
            let stop = Arc::new(AtomicBool::new(false));
            let (g, s) = (gray.clone(), stop.clone());
            let thread = thread::spawn(move || {
                // SAFETY: the window, its class, and its messages are this thread's own.
                unsafe {
                    let class = w!("pixelflux capture test");
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(procedure),
                        lpszClassName: class,
                        ..Default::default()
                    });
                    let window = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                        class,
                        PCWSTR::null(),
                        WS_POPUP,
                        0,
                        0,
                        Self::SIZE,
                        Self::SIZE,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    let _ = SetWindowPos(
                        window,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        Self::SIZE,
                        Self::SIZE,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let mut drawn = (u32::MAX, Instant::now());
                    while !s.load(Ordering::Relaxed) {
                        let mut message = MSG::default();
                        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                            DispatchMessageW(&message);
                        }
                        let gray = g.load(Ordering::Relaxed);
                        if gray != drawn.0 {
                            let context = GetDC(Some(window));
                            let brush = CreateSolidBrush(COLORREF(gray * 0x0001_0101));
                            let whole = RECT {
                                left: 0,
                                top: 0,
                                right: Self::SIZE,
                                bottom: Self::SIZE,
                            };
                            FillRect(context, &whole, brush);
                            let _ = DeleteObject(brush.into());
                            ReleaseDC(Some(window), context);
                            drawn = (gray, Instant::now());
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                    let _ = DestroyWindow(window);
                }
            });
            Self {
                gray,
                stop,
                thread: Some(thread),
            }
        }

        fn show(&self, gray: u8) {
            self.gray.store(u32::from(gray), Ordering::Relaxed);
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.thread.take().map(thread::JoinHandle::join);
        }
    }

    /// A capture's frames as a client shows them.
    struct Client {
        frames: Receiver<Vec<EncodedStripe>>,
        decoder: VideoDecoder,
        count: usize,
        keys: usize,
        numbers: Vec<i32>,
    }

    impl Client {
        /// The gray in the middle of the window, as the stream shows it by now.
        fn gray(&mut self, monitor: (u32, u32)) -> Option<u8> {
            while let Ok(frame) = self.frames.try_recv() {
                for stripe in frame {
                    self.count += 1;
                    self.numbers.push(stripe.frame_id);
                    self.keys += usize::from(
                        stripe.reference == crate::encoders::reference::Reference::None,
                    );
                    self.decoder.decode(&stripe.data).expect("a frame decodes");
                }
            }
            let picture = self.decoder.frame()?;
            let at = |size: usize, of: u32| size * Window::SIZE as usize / 2 / of as usize;
            let (x, y) = (at(picture.width, monitor.0), at(picture.height, monitor.1));
            Some(picture.y[y * picture.y_stride + x])
        }

        /// Wait until the stream shows a luma that `is` what is looked for.
        fn sees(&mut self, monitor: (u32, u32), is: impl Fn(u8) -> bool) -> Option<Duration> {
            let start = Instant::now();
            while start.elapsed() < PATIENCE {
                if self.gray(monitor).is_some_and(&is) {
                    return Some(start.elapsed());
                }
                thread::sleep(Duration::from_millis(2));
            }
            None
        }
    }

    fn settings(codec: Codec, use_cpu: bool) -> CaptureSettings {
        CaptureSettings {
            codec,
            use_cpu,
            width: 640,
            height: 480,
            target_fps: 30.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 4_000,
            omit_stripe_headers: true,
            ..Default::default()
        }
    }

    fn started(settings: &CaptureSettings) -> (ScreenCapture, Client, (u32, u32)) {
        let (capture, client) = asked(settings);
        let info = capture.stream_info().unwrap().info;
        let monitor = (info.source_width as u32, info.source_height as u32);
        (capture, client, monitor)
    }

    /// A capture that was started, whether or not it has a source yet.
    fn asked(settings: &CaptureSettings) -> (ScreenCapture, Client) {
        let capture = ScreenCapture::new();
        let (tx, frames) = channel();
        let tx = Mutex::new(tx);
        capture
            .start_capture(
                Arc::new(move |frame: Vec<EncodedStripe>| {
                    let _ = tx.lock().unwrap().send(frame);
                }),
                settings.clone(),
            )
            .expect("the desktop is captured");
        let client = Client {
            frames,
            decoder: VideoDecoder::new(settings.codec).unwrap(),
            count: 0,
            keys: 0,
            numbers: Vec::new(),
        };
        (capture, client)
    }

    /// What the screen shows reaches the client however briefly it moved: each single change is
    /// streamed without a key frame being asked for, and nothing is streamed after the cleanup of
    /// a screen that stands still.
    fn every_change_arrives(settings: &CaptureSettings) {
        let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let window = Window::open(200);
        thread::sleep(Duration::from_millis(300));
        let (capture, mut client, monitor) = started(settings);
        let bright = |y: u8| y > 150;
        let dark = |y: u8| y < 90;
        client.sees(monitor, bright).expect("the first picture");
        for _ in 0..4 {
            window.show(20);
            client.sees(monitor, dark).expect("the dark window");
            window.show(200);
            client.sees(monitor, bright).expect("the bright window");
        }
        // Two changes within one frame's time: the second is what stays.
        window.show(20);
        thread::sleep(Duration::from_millis(12));
        window.show(200);
        thread::sleep(Duration::from_millis(12));
        window.show(20);
        client
            .sees(monitor, dark)
            .expect("the last of three changes");
        let info = capture.stream_info().unwrap().info;
        println!("{info:?}, {} frames, {} keys", client.count, client.keys);
        assert_eq!(
            capture.active_codec().unwrap().as_deref(),
            Some(info.codec),
            "the codec streamed is the codec told"
        );
        assert!(capture.is_capturing());
        capture.stop_capture().unwrap();
        assert!(!capture.is_capturing());
        assert_eq!(capture.active_codec().unwrap(), None);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; draws over its top left corner"]
    fn every_change_of_the_desktop_arrives() {
        every_change_arrives(&settings(Codec::H264, true));
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU"]
    fn gpu_every_change_of_the_desktop_arrives_through_nvenc() {
        for codec in [Codec::H264, Codec::H265, Codec::Av1] {
            every_change_arrives(&settings(codec, false));
        }
    }

    /// Whatever is retuned, within reason or not, the capture goes on, and its stream with it.
    #[test]
    #[ignore = "requires an interactive Windows desktop; draws over its top left corner"]
    fn a_retune_never_ends_the_capture() {
        let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let window = Window::open(200);
        let mut wanted = settings(Codec::H264, true);
        let (capture, mut client, monitor) = started(&wanted);
        client
            .sees(monitor, |y| y > 150)
            .expect("the first picture");
        let mut gray = 200;
        for (kbps, fps, vbv) in [
            (1, 1.0, -3.0),
            (100_000, 240.0, 10.0),
            (0, 0.0, 0.0),
            (4_000, 60.0, 1.5),
        ] {
            capture.update_video_bitrate(kbps).unwrap();
            capture.update_framerate(fps).unwrap();
            capture.update_vbv_multiplier(vbv).unwrap();
            capture.update_link_rate(kbps).unwrap();
            wanted.video_streaming_mode ^= true;
            wanted.capture_cursor ^= true;
            capture.update_tunables(&wanted).unwrap();
            capture.invalidate_reference(3, false).unwrap();
            capture.acknowledge_reference(4, true).unwrap();
            gray = 220 - gray;
            window.show(gray);
            client
                .sees(monitor, |y| (y > 125) == (gray > 125))
                .unwrap_or_else(|| panic!("the stream goes on at {kbps} kbps, {fps} fps"));
            assert_eq!(capture.capture_state(0), ("running".into(), None));
        }
        capture.stop_capture().unwrap();
    }

    /// Put the primary monitor in a mode of `width` x `height`, or with `None` in its own again.
    fn set_mode(size: Option<(u32, u32)>) -> bool {
        let mode = size.map(|(width, height)| DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            dmPelsWidth: width,
            dmPelsHeight: height,
            ..Default::default()
        });
        let mode = mode.as_ref().map(std::ptr::from_ref);
        // SAFETY: the call reads the mode whose size it is told, for this session alone.
        unsafe { ChangeDisplaySettingsW(mode, CDS_FULLSCREEN) == DISP_CHANGE_SUCCESSFUL }
    }

    /// A monitor that changes its mode is captured on, at its new size and under running frame
    /// numbers, and so it is in its old mode again.
    #[test]
    #[ignore = "requires an interactive Windows desktop; changes its size and back"]
    fn a_mode_change_is_followed() {
        let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let window = Window::open(200);
        let mut wanted = settings(Codec::H264, true);
        wanted.auto_adjust_screen_capture_size = true;
        let (capture, mut client, before) = started(&wanted);
        client.sees(before, |y| y > 150).expect("the first picture");
        let smaller = (800, 600);
        assert!(set_mode(Some(smaller)), "the monitor has a mode of 800x600");
        let follows = |client: &mut Client, to: (u32, u32)| {
            let start = Instant::now();
            loop {
                client.gray(to);
                let picture = client.decoder.frame().unwrap();
                if (picture.width as u32, picture.height as u32) == to {
                    break;
                }
                assert!(start.elapsed() < PATIENCE, "the stream stays as it was");
                thread::sleep(Duration::from_millis(5));
            }
            let info = capture.stream_info().unwrap().info;
            assert_eq!((info.source_width as u32, info.source_height as u32), to);
            println!("followed to {to:?} within {:?}", start.elapsed());
        };
        follows(&mut client, smaller);
        window.show(20);
        client
            .sees(smaller, |y| y < 90)
            .expect("the smaller desktop");
        assert!(set_mode(None));
        follows(&mut client, before);
        window.show(200);
        client
            .sees(before, |y| y > 150)
            .expect("the desktop as it was");
        assert!(
            client.numbers.windows(2).all(|n| n[1] > n[0]),
            "{:?}",
            client.numbers
        );
        assert!(capture.is_capturing());
        capture.stop_capture().unwrap();
    }

    /// This process as the one that may capture Windows' own desktop, up whenever a test says so.
    struct Helper {
        up: AtomicBool,
        shown: Arc<AtomicU32>,
    }

    impl SecureDesktop for Helper {
        fn up(&self) -> bool {
            self.up.load(Ordering::Relaxed)
        }

        fn show(&self, order: Order) -> Result<Handed, String> {
            let list = SECURITY_ATTRIBUTES::default();
            let painter = Painter::start(order, &list, || true, |why| println!("{why}"))?
                .ok_or("no such monitor")?;
            self.shown.fetch_add(1, Ordering::Relaxed);
            let shown = self.shown.clone();
            // SAFETY: a pseudo-handle, and handles made for this process and handed on whole.
            unsafe {
                let handles = painter.hand_to(GetCurrentProcess())?;
                let end = Box::new(move || {
                    drop(painter);
                    shown.fetch_sub(1, Ordering::Relaxed);
                });
                Handed::open(order, handles, end)
            }
        }
    }

    /// The stream goes on as Windows shows a desktop of its own and as it returns to the user's: the
    /// frames keep their size and count on, each switch has a key frame, and the pictures come from
    /// the helper for as long as that desktop is up.
    #[test]
    #[ignore = "requires an interactive Windows desktop; draws over its top left corner"]
    fn a_switch_to_windows_own_desktop_and_back_is_followed() {
        let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let helper = Arc::new(Helper {
            up: AtomicBool::new(false),
            shown: Arc::default(),
        });
        install_secure_desktop(helper.clone());
        let window = Window::open(200);
        thread::sleep(Duration::from_millis(300));
        let (capture, mut client, monitor) = started(&settings(Codec::H264, true));
        client
            .sees(monitor, |y| y > 150)
            .expect("the first picture");
        let path = || capture.stream_info().unwrap().info.capture;
        let own = path();
        let size = |client: &Client| {
            let picture = client.decoder.frame().unwrap();
            (picture.width, picture.height)
        };
        let before = size(&client);
        for up in [true, false, true, false] {
            let keys = client.keys;
            helper.up.store(up, Ordering::Relaxed);
            let start = Instant::now();
            while (path() == "the secure-desktop helper") != up || client.keys == keys {
                client.gray(monitor);
                assert!(start.elapsed() < PATIENCE, "the stream stays as it was");
                thread::sleep(Duration::from_millis(2));
            }
            println!("switched within {:?}", start.elapsed());
            assert_eq!(helper.shown.load(Ordering::Relaxed), u32::from(up));
            window.show(20);
            client.sees(monitor, |y| y < 90).expect("the dark window");
            window.show(200);
            client.sees(monitor, |y| y > 150).expect("the bright one");
            assert_eq!(size(&client), before);
        }
        assert_eq!(path(), own);
        assert!(
            client.numbers.windows(2).all(|n| n[1] > n[0]),
            "{:?}",
            client.numbers
        );
        assert!(capture.is_capturing());
        capture.stop_capture().unwrap();
    }

    /// A desktop of this process's own on the screen in place of the user's, as Windows' own is
    /// while the computer is locked.
    struct Other {
        users: HDESK,
        own: HDESK,
    }

    impl Other {
        fn show() -> Self {
            const GENERIC_ALL: u32 = 0x1000_0000;
            // SAFETY: both handles are closed in `Drop`, once neither desktop is needed.
            unsafe {
                let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL);
                let users = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access).unwrap();
                let own = CreateDesktopW(
                    w!("pixelflux capture test"),
                    None,
                    None,
                    DESKTOP_CONTROL_FLAGS(0),
                    GENERIC_ALL,
                    None,
                )
                .unwrap();
                let other = Self { users, own };
                SwitchDesktop(own).unwrap();
                other
            }
        }
    }

    impl Drop for Other {
        fn drop(&mut self) {
            // SAFETY: handles of `show`.
            unsafe {
                let _ = SwitchDesktop(self.users);
                let _ = CloseDesktop(self.own);
                let _ = CloseDesktop(self.users);
            }
        }
    }

    /// `PIXELFLUX_WINDOWS_CAPTURE` for the length of a test.
    struct Named;

    impl Named {
        fn way(name: &str) -> Self {
            // SAFETY: always sound on Windows.
            unsafe { std::env::set_var("PIXELFLUX_WINDOWS_CAPTURE", name) };
            Self
        }
    }

    impl Drop for Named {
        fn drop(&mut self) {
            // SAFETY: as above.
            unsafe { std::env::remove_var("PIXELFLUX_WINDOWS_CAPTURE") };
        }
    }

    /// A capture that is started while another desktop is on the screen comes up once the user's is
    /// back, however long that takes, also where the way in is refused until then.
    #[test]
    #[ignore = "requires an interactive Windows desktop; puts another in its place for seconds"]
    fn a_capture_started_behind_another_desktop_comes_up_with_the_users() {
        let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let window = Window::open(200);
        thread::sleep(Duration::from_millis(300));
        for way in ["dda", ""] {
            let _named = Named::way(way);
            let other = Other::show();
            let (capture, mut client) = asked(&settings(Codec::H264, true));
            println!("{way:?} behind it: {:?}", capture.capture_state(0));
            thread::sleep(Duration::from_secs(4));
            let waited = capture.capture_state(0);
            println!("{way:?} after four seconds: {waited:?}");
            drop(other);
            let start = Instant::now();
            while capture.capture_state(0) != ("running".into(), None) {
                assert!(start.elapsed() < PATIENCE, "{:?}", capture.capture_state(0));
                thread::sleep(Duration::from_millis(2));
            }
            let monitor = monitors::at(0).unwrap();
            let monitor = (monitor.width(), monitor.height());
            window.show(20);
            client.sees(monitor, |y| y < 90).expect("the dark window");
            window.show(200);
            client.sees(monitor, |y| y > 150).expect("the bright one");
            println!("{way:?}: up within {:?} of the user's", start.elapsed());
            capture.stop_capture().unwrap();
            if way == "dda" && waited.1.is_none() {
                println!("skipped: the screen of another desktop is not refused here");
            }
        }
    }

    /// A monitor that is not there fails the start, and the handle says why.
    #[test]
    fn a_missing_monitor_fails_the_start() {
        let capture = ScreenCapture::new();
        let refused = capture.start_capture(
            Arc::new(|_: Vec<EncodedStripe>| {}),
            CaptureSettings {
                display_id: 77,
                ..settings(Codec::H264, true)
            },
        );
        assert!(refused.unwrap_err().to_string().contains("monitor 77"));
        assert!(!capture.is_capturing());
        let (state, why) = capture.capture_state(77);
        assert_eq!(state, "failed");
        assert!(why.unwrap().contains("monitor 77"));
    }
}
