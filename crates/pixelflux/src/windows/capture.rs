/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! [`ScreenCapture`] on Windows, the handle a consumer starts, steers, and stops a capture of one
//! monitor with, and the shutdown that acts on every capture of the process.

use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use super::Controls;
use crate::encoders::Codec;
use crate::encoders::reference::ReferenceReport;
use crate::encoders::software::EncodedStripe;
use crate::{CaptureSettings, Error, LiveTunables, SHUTDOWN, join_within, report};

/// How long a start waits for its first pipeline to come up.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// One monitor as `(id, x, y, width, height, scale, capturing)`.
pub type OutputDesc = (u32, i32, i32, i32, i32, f64, bool);

/// What a capture streams and how it got there (`ScreenCapture::stream_info`). `renderer` is a
/// Wayland compositor's, which no Windows capture has.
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

/// The controls of every live capture, so a shutdown reaches those whose handle is gone.
static LIVE: OnceLock<Mutex<Vec<Arc<Controls>>>> = OnceLock::new();

fn live() -> &'static Mutex<Vec<Arc<Controls>>> {
    LIVE.get_or_init(|| Mutex::new(Vec::new()))
}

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
#[derive(Default)]
pub struct ScreenCapture {
    inner: Mutex<State>,
}

impl ScreenCapture {
    pub fn new() -> Self {
        Self::default()
    }

    fn controls(&self) -> Option<Arc<Controls>> {
        self.inner.lock().unwrap().controls.clone()
    }

    /// Hand what a client said of a frame to the capture. Its session predicts from the picture
    /// before alone, so a lost or withheld one is repaired with a key frame.
    fn hand_report(&self, report: ReferenceReport) {
        if matches!(
            report,
            ReferenceReport::Lost(_) | ReferenceReport::Withheld(_)
        ) && let Some(c) = self.controls()
        {
            c.force_idr.store(true, Ordering::Release);
        }
    }

    /// Stop this capture: flag its thread, which tears the session down as it exits, then join it
    /// and the delivery thread behind it. A stop arriving on either thread cannot join itself, so
    /// it leaves them to exit on the flag, and a capture still starting is only flagged: its
    /// start joins it and publishes nothing.
    pub fn stop_capture(&self) -> Result<(), Error> {
        let state = std::mem::take(&mut *self.inner.lock().unwrap());
        let Some(controls) = state.controls else {
            return Ok(());
        };
        controls.stop.store(true, Ordering::Relaxed);
        live()
            .lock()
            .unwrap()
            .retain(|c| !Arc::ptr_eq(c, &controls));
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
                join_within(handle, what);
            }
        }
        Ok(())
    }

    /// The codec this capture streams, by name; None before a start and after a stop.
    pub fn active_codec(&self) -> Result<Option<String>, Error> {
        let running = self.inner.lock().unwrap().running;
        Ok(running.then(|| Codec::H264.name().to_string()))
    }

    /// What this capture streams and how it got there, or None before a start and after a stop.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        Some(StreamInfo {
            info: self.controls()?.report.info(),
            renderer: None,
        })
    }

    /// Cumulative counters of this capture since it started and the extremes since the previous
    /// read, or None without one.
    pub fn stream_stats(&self) -> Option<StreamStats> {
        let report = self.controls()?.report.clone();
        Some(StreamStats {
            totals: report.totals(),
            peaks: report.take_peaks(),
        })
    }

    pub fn request_idr_frame(&self) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            c.force_idr.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// A client lost frame `frame_id`, or its sender `withheld` it to hold the stream to a rate.
    pub fn invalidate_reference(&self, frame_id: u16, withheld: bool) -> Result<(), Error> {
        self.hand_report(if withheld {
            ReferenceReport::Withheld(frame_id)
        } else {
            ReferenceReport::Lost(frame_id)
        });
        Ok(())
    }

    /// Every client holds frame `frame_id`, or where not `held` was sent it.
    pub fn acknowledge_reference(&self, frame_id: u16, held: bool) -> Result<(), Error> {
        self.hand_report(if held {
            ReferenceReport::Held(frame_id)
        } else {
            ReferenceReport::Sent(frame_id)
        });
        Ok(())
    }

    /// Apply a live target-bitrate (kbps) change to the running capture.
    pub fn update_video_bitrate(&self, kbps: i32) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            c.bitrate_kbps.store(kbps, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Apply the rate (kbps) the path the stream crosses carries, 0 where nothing measures it.
    pub fn update_link_rate(&self, kbps: i32) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            c.link_kbps.store(kbps, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn update_framerate(&self, fps: f64) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            c.fps_bits.store(fps.max(1.0).to_bits(), Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Live CBR VBV change, as a multiple of one frame's bit budget (<= 0 = policy default).
    pub fn update_vbv_multiplier(&self, multiplier: f64) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            c.vbv_multiplier_milli
                .store((multiplier * 1000.0).round() as i32, Ordering::Relaxed);
            c.rate_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Retune the live per-frame knobs (`LiveTunables::from_settings`) of a running capture.
    pub fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), Error> {
        if let Some(c) = self.controls() {
            *c.tunables.lock().unwrap() = Some(LiveTunables::from_settings(settings));
            c.tunables_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn is_capturing(&self) -> bool {
        let state = self.inner.lock().unwrap();
        state.running
            && state
                .controls
                .as_ref()
                .is_some_and(|c| !c.stop.load(Ordering::Relaxed))
    }

    /// Lifecycle of this capture as `(state, last_error)`: `running`, `failed`, or `idle`, and
    /// why it failed.
    pub fn capture_state(&self, _display_id: u32) -> (String, Option<String>) {
        let err = {
            let state = self.inner.lock().unwrap();
            state.err.as_ref().and_then(|e| e.lock().unwrap().clone())
        };
        let state = if self.is_capturing() {
            "running"
        } else if err.is_some() {
            "failed"
        } else {
            "idle"
        };
        (state.to_string(), err)
    }

    /// Every monitor, whether or not this handle captures it.
    pub fn list_outputs(&self) -> Result<Vec<OutputDesc>, Error> {
        Ok(super::outputs())
    }

    /// Begin a capture of monitor `settings.display_id` delivering every frame to `sink`, once
    /// whatever this handle captured before has stopped. Returns when frames flow, or why none
    /// will.
    pub fn start_capture(
        &self,
        sink: Arc<dyn crate::sink::FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        self.stop_capture()?;
        crate::log::set_debug(settings.debug_logging);
        SHUTDOWN.store(false, Ordering::Relaxed);
        let mut settings = settings;
        // The hardware session codes H.264 at a constant rate alone.
        if settings.codec != Codec::H264 || !settings.video_cbr_mode {
            settings.use_cpu = true;
        }
        println!(
            "[Windows] Configuring Output: {}x{} @ {:.2} FPS",
            settings.width, settings.height, settings.target_fps
        );

        let controls = Arc::new(Controls::new());
        let err: Arc<Mutex<Option<String>>> = Arc::default();
        // One frame in flight: a slower consumer holds the encoder back by exactly that and no
        // frame is dropped, and encode(N+1) never waits behind deliver(N).
        let (deliver_tx, deliver_rx) = std::sync::mpsc::sync_channel::<Vec<EncodedStripe>>(1);
        let deliver_handle = thread::spawn(move || {
            while let Ok(frame) = deliver_rx.recv() {
                if !SHUTDOWN.load(Ordering::Relaxed) {
                    sink.frames(frame);
                }
            }
        });
        let report = controls.report.clone();
        let on_frame = move |frame: Vec<EncodedStripe>| {
            report.tally(&frame);
            let _ = deliver_tx.send(frame);
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        self.inner.lock().unwrap().controls = Some(controls.clone());
        live().lock().unwrap().push(controls.clone());
        let handle = {
            let (controls, err) = (controls.clone(), err.clone());
            thread::spawn(move || {
                let started = started_tx.clone();
                let ended = super::run_capture(settings, controls.clone(), started, on_frame);
                controls.stop.store(true, Ordering::Release);
                if let Err(e) = ended {
                    eprintln!("[Windows] capture error: {e}");
                    *err.lock().unwrap() = Some(e.clone());
                    let _ = started_tx.send(Err(e));
                }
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
                err: Some(err),
                ..State::default()
            };
        }
        drop(state);
        controls.stop.store(true, Ordering::Relaxed);
        live()
            .lock()
            .unwrap()
            .retain(|c| !Arc::ptr_eq(c, &controls));
        join_within(handle, "capture");
        join_within(deliver_handle, "delivery");
        // A stop or a newer start took this one's place, and its outcome is theirs.
        match failure {
            Some(why) if ours => Err(Error::Capture(why)),
            _ => Ok(()),
        }
    }
}

/// Flag a dropped handle's capture to stop; its threads own all they touched and exit alone.
impl Drop for ScreenCapture {
    fn drop(&mut self) {
        if let Some(c) = self.controls() {
            c.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Stop every live capture ahead of the process's exit, and raise the consumer-gone gate first
/// so no thread left behind calls a sink again.
pub fn shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
    for c in live().lock().unwrap().drain(..) {
        c.stop.store(true, Ordering::Relaxed);
    }
}
