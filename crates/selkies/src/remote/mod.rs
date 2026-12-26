/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Another machine as the session's display: the VNC server `vnc_url` names, streamed in place of
//! the desktop this server runs on.
//!
//! The picture comes through the primary display's capture like any other. This module is the way
//! back: [`Machine`] holds that capture while one runs, and the session's input
//! ([`link::RemoteLink`]), clipboard ([`crate::clipboard::CompositorClipboard`]), and size
//! ([`display::RemoteDisplay`]) go to it, over both transports. Each stands behind the interface
//! the local desktop's has, so the rules above them are the same ones.
//!
//! Nothing a page sends reaches the desktop of this host while `vnc_url` is set, not even while no
//! capture runs: its keys are then dropped, since the page shows another machine. The gamepads are
//! the exception, which a VNC server has no notion of, and stay this host's. So does Computer Use
//! (`http::computer_use`), whose caller is no page.

pub mod display;
pub mod link;
#[cfg(test)]
pub(crate) mod tests;

use std::fmt;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use pixelflux::ScreenCapture;
use pixelflux::sink::{ClipboardSink, SelectionWatch};
use pixelflux::vnc::Remote;

use crate::clipboard::{CompositorClipboard, Entry};
use crate::settings::Settings;

/// Why a second display is refused.
pub const ONE_DISPLAY: &str =
    "The display is another machine's, which shows one screen to this server.";

/// How long the first update of a capture that started is waited for.
const FIRST_UPDATE: Duration = Duration::from_secs(2);

/// The machine whose picture the primary display streams, whatever capture carries it.
#[derive(Default)]
pub struct Machine {
    /// The capture last started. It is not kept alive for its input.
    capture: Mutex<Weak<ScreenCapture>>,
    /// Who takes what the machine copies, told to each capture as it starts.
    copies: Mutex<Option<Arc<dyn ClipboardSink>>>,
}

impl fmt::Debug for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Machine")
    }
}

impl Machine {
    /// The machine the settings name, if they name one.
    pub fn from_settings(settings: &Settings) -> Option<Arc<Machine>> {
        (!settings.vnc_url().is_empty()).then(Arc::default)
    }

    /// Drive the machine `capture` now shows, and ask it for a screen of `size`.
    pub fn attach(&self, capture: &Arc<ScreenCapture>, size: Option<(i32, i32)>) {
        *self.capture.lock() = Arc::downgrade(capture);
        let copies = self.copies.lock().clone();
        if let Some(copies) = copies {
            let _ = capture.set_clipboard_sink(copies);
        }
        if let Some((width, height)) = size {
            self.resize(width, height);
        }
    }

    /// The handle of the machine's keys, pointer, and size; `None` while no capture shows it.
    pub fn remote(&self) -> Option<Remote> {
        self.capture
            .lock()
            .upgrade()
            .filter(|capture| capture.is_capturing())?
            .remote()
    }

    /// The size of the machine's screen, once it was shown.
    pub fn size(&self) -> Option<(i32, i32)> {
        let (width, height) = self.remote()?.size()?;
        Some((width.into(), height.into()))
    }

    /// Whether nothing shows the machine, or what does cannot reach it just now.
    fn away(&self) -> bool {
        let capture = self.capture.lock().upgrade();
        capture
            .filter(|capture| capture.is_capturing())
            .is_none_or(|capture| capture.capture_state(0).1.is_some())
    }

    /// [`Self::size`] with the scale of an output, waited for: a capture just started has shown
    /// nothing yet. Not for a machine that is away. Blocking.
    pub fn shown_size(&self) -> Option<(i32, i32, f64)> {
        let until = Instant::now() + FIRST_UPDATE;
        loop {
            if let Some((width, height)) = self.size() {
                return Some((width, height, 1.0));
            }
            if self.away() || Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ask the machine for a screen of this size, which it may refuse. Whether it was asked.
    fn resize(&self, width: i32, height: i32) -> bool {
        match (u16::try_from(width), u16::try_from(height)) {
            (Ok(width), Ok(height)) => self
                .remote()
                .is_some_and(|remote| remote.resize(width, height)),
            _ => false,
        }
    }
}

/// The machine's clipboard, which holds text alone. It has no compositor under it for the calls
/// that reach one.
impl CompositorClipboard for Machine {
    fn name(&self) -> &'static str {
        "VNC"
    }

    fn set_clipboard_sink(&self, sink: Arc<dyn ClipboardSink>) -> Result<(), String> {
        *self.copies.lock() = Some(sink.clone());
        let capture = self.capture.lock().upgrade();
        if let Some(capture) = capture.filter(|capture| capture.is_capturing()) {
            capture
                .set_clipboard_sink(sink)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn set_clipboard(&self, entries: Vec<Entry>) -> Result<(), String> {
        let capture = self
            .capture
            .lock()
            .upgrade()
            .filter(|capture| capture.is_capturing())
            .ok_or("no capture shows the machine")?;
        capture.set_clipboard(entries).map_err(|e| e.to_string())
    }

    fn clipboard_data_control_app(&self, _display: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn clipboard_session_app(&self, _display: &str) -> Result<bool, String> {
        Ok(false)
    }

    /// None: the machine says what it copies as it does, and is not asked.
    fn clipboard_types_app(&self, _display: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn clipboard_read_app(&self, _display: &str, _mime: &str) -> Result<Option<Vec<u8>>, String> {
        Err(NO_COMPOSITOR.into())
    }

    fn clipboard_write_app(&self, _display: &str, _entries: Vec<Entry>) -> Result<(), String> {
        Err(NO_COMPOSITOR.into())
    }

    fn clipboard_served_app(&self, _after: usize, _timeout: Duration) -> Vec<String> {
        Vec::new()
    }

    fn clipboard_clear_app(&self, _display: &str) -> Result<(), String> {
        Err(NO_COMPOSITOR.into())
    }

    fn clipboard_watch_app(
        &self,
        _display: &str,
        _watch: Arc<dyn SelectionWatch>,
    ) -> Result<(), String> {
        Err(NO_COMPOSITOR.into())
    }

    fn clipboard_unwatch_app(&self, _display: &str) {}
}

const NO_COMPOSITOR: &str = "a VNC server has no compositor";
