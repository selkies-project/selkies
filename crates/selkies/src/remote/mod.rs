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
//! capture runs: its keys are then dropped, since the page shows another machine. The gamepads and
//! the MIDI devices are the exception, which a VNC server has no notion of, and stay this host's.
//! So does Computer Use (`http::computer_use`), whose caller is no page.

pub mod display;
mod layout;
pub mod link;
#[cfg(test)]
pub(crate) mod tests;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use pixelflux::ScreenCapture;
use pixelflux::sink::{ClipboardSink, SelectionWatch};
use pixelflux::vnc::{Remote, Trouble};

use crate::clipboard::{CompositorClipboard, Entry};
use crate::session_screens::ScreenTransport;
use crate::settings::Settings;

/// Why a second display is refused.
pub const ONE_DISPLAY: &str =
    "The display is another machine's, which shows one screen to this server.";

/// How long the first update of a capture that started is waited for.
const FIRST_UPDATE: Duration = Duration::from_secs(2);
/// How often [`Machine::watch`] looks.
const LOOK: Duration = Duration::from_millis(250);

/// The word a page is told `trouble` by (the settings' `machine_trouble`), whose sentence is the
/// page's. What the operator reads in the log names the machine.
fn word(trouble: Trouble) -> &'static str {
    match trouble {
        Trouble::Away => "away",
        Trouble::Login => "login",
        Trouble::Certificate => "certificate",
        Trouble::Refused => "refused",
    }
}

/// The machine whose picture the primary display streams, whatever capture carries it.
#[derive(Default)]
pub struct Machine {
    /// The capture last started. It is not kept alive for its input.
    capture: Mutex<Weak<ScreenCapture>>,
    /// Its handle, which says what kept the picture away once the capture is gone too.
    last: Mutex<Option<Remote>>,
    /// Who takes what the machine copies, told to each capture as it starts.
    copies: Mutex<Option<Arc<dyn ClipboardSink>>>,
    /// When somebody last had it connect again after a refusal, and how long that holds for.
    asked: Mutex<Option<(Instant, Duration)>>,
    /// Whether somebody asked for another connection within that time, which [`Machine::watch`]
    /// makes at its end.
    waits: AtomicBool,
}

/// How long a machine that refused is left alone once it was asked again: this at first, twice as
/// long each time up to [`LEFT_LONGEST`], and from the start once it showed a picture or nobody
/// asked for twice that.
const LEFT_ALONE: Duration = Duration::from_secs(3);
const LEFT_LONGEST: Duration = Duration::from_secs(300);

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

    /// Drive the machine `capture` now shows, or was refused by, and ask it for a screen of `size`.
    pub fn attach(&self, capture: &Arc<ScreenCapture>, size: Option<(i32, i32)>) {
        *self.capture.lock() = Arc::downgrade(capture);
        *self.last.lock() = capture.remote();
        self.waits.store(false, Ordering::Relaxed);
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

    /// The word for what keeps the machine's picture from the pages. A machine that refused and is
    /// connected to again in a while has that of one tried again, which offers no button.
    pub fn told(&self) -> Option<&'static str> {
        let waits = self.waits.load(Ordering::Relaxed);
        let trouble = self.trouble()?;
        Some(word(if waits { Trouble::Away } else { trouble }))
    }

    /// What keeps the machine's picture away.
    pub fn trouble(&self) -> Option<Trouble> {
        self.last.lock().as_ref()?.trouble()
    }

    /// Whether the machine refused the last connection. The next one is then for somebody to ask
    /// for ([`Self::connect_again`]): a wrong password sent with every page that opens or comes
    /// back to its tab has the machine lock the address or the account out.
    pub fn refused(&self) -> bool {
        self.trouble().is_some_and(|why| why != Trouble::Away)
    }

    /// Let the next capture connect to a machine that refused, unless it was asked a moment ago:
    /// each time is a login, and a page that asks without a pause would have the account locked.
    /// Then [`Self::watch`] connects once the time is up. Whether the next capture may connect.
    pub fn connect_again(&self) -> bool {
        if !self.refused() {
            return true;
        }
        let may = self.may_ask(Instant::now());
        self.waits.store(!may, Ordering::Relaxed);
        if may {
            *self.last.lock() = None;
        }
        may
    }

    fn may_ask(&self, now: Instant) -> bool {
        let mut asked = self.asked.lock();
        let wait = match *asked {
            Some((at, wait)) if now < at + wait => return false,
            Some((at, wait)) if now < at + 2 * LEFT_LONGEST => (2 * wait).min(LEFT_LONGEST),
            _ => LEFT_ALONE,
        };
        *asked = Some((now, wait));
        true
    }

    /// Tell the pages of `transports`, of which one runs, each time what keeps the machine's
    /// picture from them changes, and connect again where that was asked for too early.
    pub async fn watch<const N: usize>(self: Arc<Self>, transports: [Arc<dyn ScreenTransport>; N]) {
        let mut told = None;
        loop {
            tokio::time::sleep(LOOK).await;
            if self.size().is_some() {
                *self.asked.lock() = None;
            }
            if self.waits.load(Ordering::Relaxed) && self.connect_again() {
                for transport in &transports {
                    transport.connect_machine().await;
                }
            }
            let now = self.told();
            if now != told {
                told = now;
                for transport in &transports {
                    transport.republish_second_screen().await;
                }
            }
        }
    }

    /// The size of the machine's screen, once it was shown.
    pub fn size(&self) -> Option<(i32, i32)> {
        let (width, height) = self.remote()?.size()?;
        Some((width.into(), height.into()))
    }

    /// Where something other than a page moved the machine's pointer, if that was the last move and
    /// the machine tells of it.
    pub fn moved_pointer(&self) -> Option<(i32, i32)> {
        let (x, y) = self.remote()?.moved_to()?;
        Some((x.into(), y.into()))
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
