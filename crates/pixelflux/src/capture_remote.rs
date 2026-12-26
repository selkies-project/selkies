/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! [`ScreenCapture`] of what comes over the network (`vnc`), in the interface a consumer drives a
//! screen capture with. It is the whole handle where the platform has no screen capture of its own,
//! and a start that names no server is refused there with the reason; on Windows the monitors'
//! handle holds one.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::encoders::Codec;
use crate::encoders::reference::ReferenceReport;
use crate::sink::{ClipboardSink, CursorSink, FrameSink};
use crate::stream_info::{StreamInfo, StreamStats};
use crate::vnc::{Remote, VncCapture};
use crate::{CaptureSettings, Error, LiveTunables, SHUTDOWN};

/// The capture handle a consumer holds. Every request of a running capture is dropped while none
/// runs.
#[derive(Default)]
pub struct ScreenCapture {
    vnc: Mutex<Option<Arc<VncCapture>>>,
}

impl ScreenCapture {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self) -> MutexGuard<'_, Option<Arc<VncCapture>>> {
        self.vnc.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with(&self, act: impl FnOnce(&VncCapture)) -> Result<(), Error> {
        let vnc = self.slot().clone();
        if let Some(vnc) = vnc {
            act(&vnc);
        }
        Ok(())
    }

    /// Whether a capture was started and not stopped since.
    pub(crate) fn holds(&self) -> bool {
        self.slot().is_some()
    }

    /// Register the process's consumer of cursor images; `None` withdraws it.
    pub fn set_cursor_sink(&self, sink: Option<Arc<dyn CursorSink>>) -> Result<(), Error> {
        crate::vnc::set_cursor_sink(sink);
        Ok(())
    }

    /// Begin a capture of the VNC server `settings` name, delivering every frame to `sink`. What
    /// ran before is stopped; a stop or a newer start meanwhile ends this one, which then reports
    /// nothing. One the server refused stays, stopped, to say why ([`Self::capture_state`],
    /// [`Remote::trouble`]).
    pub fn start_capture(
        &self,
        sink: Arc<dyn FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        crate::log::set_debug(settings.debug_logging);
        self.stop_capture()?;
        if settings.vnc_url.is_empty() {
            return Err(Error::Capture(
                "this platform has no screen capture of its own yet; vnc_url names a VNC server \
                 to stream"
                    .into(),
            ));
        }
        SHUTDOWN.store(false, Ordering::Relaxed);
        let capture = Arc::new(VncCapture::new(&settings)?);
        *self.slot() = Some(capture.clone());
        let started = capture.start(sink, settings);
        if self
            .slot()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &capture))
        {
            started
        } else {
            Ok(())
        }
    }

    pub fn stop_capture(&self) -> Result<(), Error> {
        let vnc = self.slot().take();
        if let Some(vnc) = vnc {
            vnc.stop();
        }
        Ok(())
    }

    pub fn is_capturing(&self) -> bool {
        self.slot().as_ref().is_some_and(|vnc| vnc.is_running())
    }

    /// The capture's state as `(state, last_error)`: `running`, `failed`, or `idle`, with why it
    /// failed or what a running one is getting over.
    pub fn capture_state(&self, _display_id: u32) -> (String, Option<String>) {
        let vnc = self.slot().clone();
        vnc.map_or(("idle".to_string(), None), |vnc| vnc.state())
    }

    /// The codec streamed, by name, once the pipeline was built.
    pub fn active_codec(&self) -> Result<Option<String>, Error> {
        let vnc = self.slot().clone();
        Ok(vnc
            .and_then(|vnc| Codec::from_id(vnc.codec()))
            .map(|codec| codec.name().to_string()))
    }

    /// What this capture streams and how it got there.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        let vnc = self.slot().clone()?;
        Some(StreamInfo {
            info: vnc.report().info(),
            renderer: None,
        })
    }

    /// This capture's counters since it started, and the extremes since the previous read.
    pub fn stream_stats(&self) -> Option<StreamStats> {
        let report = self.slot().clone()?.report();
        Some(StreamStats {
            totals: report.totals(),
            peaks: report.take_peaks(),
        })
    }

    /// The remote machine the capture shows, for its keys, pointer, and size.
    pub fn remote(&self) -> Option<Remote> {
        self.slot().as_ref().map(|vnc| vnc.remote())
    }

    pub fn request_idr_frame(&self) -> Result<(), Error> {
        self.with(VncCapture::request_idr)
    }

    pub fn request_still(&self) -> Result<(), Error> {
        self.with(VncCapture::request_still)
    }

    /// A client lost frame `frame_id`, or its sender withheld it.
    pub fn invalidate_reference(&self, frame_id: u16, withheld: bool) -> Result<(), Error> {
        self.with(|vnc| {
            vnc.hand_report(if withheld {
                ReferenceReport::Withheld(frame_id)
            } else {
                ReferenceReport::Lost(frame_id)
            });
        })
    }

    /// Every client holds frame `frame_id`, or where not `held` was sent it.
    pub fn acknowledge_reference(&self, frame_id: u16, held: bool) -> Result<(), Error> {
        self.with(|vnc| {
            vnc.hand_report(if held {
                ReferenceReport::Held(frame_id)
            } else {
                ReferenceReport::Sent(frame_id)
            });
        })
    }

    pub fn update_video_bitrate(&self, kbps: i32) -> Result<(), Error> {
        self.with(|vnc| vnc.update_bitrate(kbps))
    }

    pub fn update_link_rate(&self, kbps: i32) -> Result<(), Error> {
        self.with(|vnc| vnc.update_link_rate(kbps))
    }

    pub fn update_framerate(&self, fps: f64) -> Result<(), Error> {
        self.with(|vnc| vnc.update_framerate(fps))
    }

    pub fn update_vbv_multiplier(&self, multiplier: f64) -> Result<(), Error> {
        self.with(|vnc| vnc.update_vbv_multiplier(multiplier))
    }

    pub fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), Error> {
        self.with(|vnc| vnc.update_tunables(LiveTunables::from_settings(settings)))
    }

    /// Have the pointer painted into the picture, or handed to the cursor sink.
    pub fn set_cursor_rendering(&self, enabled: bool) -> Result<(), Error> {
        self.with(|vnc| vnc.set_cursor_rendering(enabled))
    }

    /// Give the server's clipboard the text among `entries`.
    pub fn set_clipboard(&self, entries: Vec<(String, Vec<u8>)>) -> Result<(), Error> {
        let vnc = self.slot().clone();
        vnc.ok_or_else(|| Error::Capture("no capture runs".into()))?
            .set_clipboard(&entries)
    }

    /// Register the consumer of what the running capture's server copies.
    pub fn set_clipboard_sink(&self, sink: Arc<dyn ClipboardSink>) -> Result<(), Error> {
        let vnc = self.slot().clone();
        vnc.ok_or_else(|| Error::Capture("no capture runs".into()))?
            .set_clipboard_sink(sink);
        Ok(())
    }
}

/// Stop every live capture ahead of the process's exit, and raise the consumer-gone gate first
/// so no detached thread calls a sink again.
#[cfg(not(windows))]
pub fn shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
    crate::vnc::shutdown();
    std::thread::sleep(std::time::Duration::from_millis(50));
}
