/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! When the camera of this device is open.
//!
//! A [`Switch`] says whether it is on, from what its user does and what the server asks for
//! (`CAPTURE_DEMAND`, which follows the programs of the session as they open and close their camera,
//! and the `webcam_on_start` setting). A browser asks its user before a page gets a camera, and most
//! systems ask nobody before a program does. So what a server asks for is a question here first, once
//! in a session: after a yes the server's word is followed until the session ends, and a notice that
//! goes unanswered is a no. A user who uses the switch has decided, whatever is asked meanwhile.
//!
//! Whether the server allows a camera is read from its settings each time ([`consent`]), so a lock
//! that comes later closes it. No setting of the server's opens it, or keeps from sight that it is
//! open: the switch in the interface shows what is so, each opening is told, and while it is open the
//! window's own bar says so and closes it ([`FrontController::has_camera`]). The window is out of
//! sight in seamless mode, so there is no camera there.
//!
//! [`FrontController::tend_capture`] compares what should be open with what is, after everything
//! that may have changed either. The camera is open while its switch is on and the session is on the
//! screen: back in the hub it is closed, and opened again with the session. It stays open while the
//! connection is found again, and sends nothing meanwhile.
//!
//! A room around the session has the camera by a switch of its own ([`FrontController::film_for_room`]),
//! which no server asks for. It is one camera that is open while either has it, and the room keeps it
//! while the session is another.

use std::sync::Arc;
use std::thread::JoinHandle;

use bytes::Bytes;
use selkies_client_core::camera::{DEFAULT_BITRATE, MAX_LONG_SIDE, START_BITRATE};
use selkies_client_core::carrier::Carrier;
use selkies_client_core::transport::NativeTransport as _;
use selkies_client_core::{InUse, Wire};
use selkies_ui::contract::{ConnectionStatus, SessionRole, UiCommand};
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{Toast, ToastLevel};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::{FrontController, FrontMode, SessionUpdate};
use crate::camera::uplink::{Aim, Sends, Shows, Uplink};
use crate::camera::{self, Cameras, Wish};
use crate::consent;

/// The setting that the answer to the question comes as.
pub(super) const ANSWER: &str = "webcam_demand";
/// The setting the interface shows the switch by.
pub(super) const SETTING: &str = "webcam_enabled";
/// The least the transport may hold a camera to, in bits a second.
const LEAST: u32 = 100_000;

/// What is said where the server lets nobody here send a camera.
const REFUSED: &str = "client.camRefused";

/// Whether `toast` is the question.
fn asks(toast: &Toast) -> bool {
    matches!(&toast.offer, Some((_, UiCommand::SetSetting { key, .. })) if key == ANSWER)
}

/// What a server says of the camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    /// Whether something in the session reads it.
    Demand(bool),
    /// The server takes nothing of it from this client.
    Disabled,
    /// Its decoder needs a key frame.
    Keyframe,
    /// The way to it has room for a camera of so many bits a second, which the transport finds out.
    Room(u32),
}

/// Reads a verb.
fn word(text: &str) -> Option<Word> {
    match text {
        "CAPTURE_DEMAND webcam 1" => Some(Word::Demand(true)),
        "CAPTURE_DEMAND webcam 0" => Some(Word::Demand(false)),
        "WEBCAM_DISABLED" => Some(Word::Disabled),
        "WEBCAM_KEYFRAME" => Some(Word::Keyframe),
        _ => {
            let room = text.strip_prefix("WEBCAM_BITRATE ")?.parse::<u32>().ok()?;
            Some(Word::Room(room.max(LEAST)))
        }
    }
}

/// Whether the camera is on, and by whose word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Switch {
    on: bool,
    /// Its user turned it on or off, or said no, so that the server is not listened to.
    by_hand: bool,
    /// The server asks for it, and the question is still shown.
    asked: bool,
    /// Its user answered that the server may ask for it.
    allowed: bool,
    /// The system refused it as the server asked.
    refused: bool,
    /// The server takes nothing of it.
    disabled: bool,
}

impl Switch {
    /// Its user turns it on or off; false where the server takes nothing of it.
    fn turned(&mut self, on: bool) -> bool {
        self.refused = false;
        if on && self.disabled {
            return false;
        }
        self.by_hand = true;
        self.asked = false;
        self.on = on;
        true
    }

    /// Its user answers the server's question, where it still stands.
    fn answered(&mut self, yes: bool) {
        if std::mem::take(&mut self.asked) {
            self.allowed = yes;
            self.by_hand = !yes;
            self.on = yes;
        }
    }

    /// The server asks for it or needs it no more; whether its user is to be asked.
    fn demanded(&mut self, wanted: bool) -> bool {
        if self.by_hand || self.disabled {
            return false;
        }
        if !wanted {
            (self.on, self.asked) = (false, false);
            return false;
        }
        if self.allowed {
            self.on = !self.refused;
            return false;
        }
        !std::mem::replace(&mut self.asked, true)
    }

    fn failed(&mut self, refusal: bool) {
        self.on = false;
        self.refused |= refusal && !self.by_hand;
    }

    fn disable(&mut self) {
        self.disabled = true;
        self.close();
    }

    /// Closes it on no word of its user's; whether it was open.
    fn close(&mut self) -> bool {
        self.asked = false;
        std::mem::take(&mut self.on)
    }
}

/// The camera of a session.
pub(super) struct Capture {
    cameras: Arc<dyn Cameras>,
    webcam: Switch,
    /// What sends the camera's frames, once there is a session.
    sends: Option<Sends>,
    /// The connection is there, and it carries JPEG.
    connected: bool,
    takes_jpeg: bool,
    /// The bitrate the server allows a camera, in bits a second.
    bitrate: u32,
    /// The size the server gives its programs a camera of, which this one is asked for as it is
    /// opened.
    wish: Wish,
    /// What the way to the server has room for, in bits a second, as the transport says it: a
    /// connection that is another one begins anew.
    room: u32,
    /// The server's settings were read once in this session.
    settled: bool,
    /// They ask for the camera as the session starts, and its user was not asked yet.
    begins: bool,
    uplink: Option<Uplink>,
    /// What shows the camera to a room, while its user has it on there.
    shows: Option<Shows>,
    /// The thread of the camera that was open last.
    closing: Option<JoinHandle<()>>,
    /// The program is out of its user's sight.
    put_away: bool,
}

impl Default for Capture {
    fn default() -> Self {
        Self::of(camera::system())
    }
}

impl Capture {
    pub(super) const fn is_put_away(&self) -> bool {
        self.put_away
    }

    pub(super) fn of(cameras: Arc<dyn Cameras>) -> Self {
        Self {
            cameras,
            webcam: Switch::default(),
            sends: None,
            put_away: false,
            connected: false,
            takes_jpeg: true,
            bitrate: DEFAULT_BITRATE,
            wish: Wish::default(),
            room: START_BITRATE,
            settled: false,
            begins: false,
            uplink: None,
            shows: None,
            closing: None,
        }
    }

    fn close_camera(&mut self) {
        if let Some(uplink) = self.uplink.take() {
            self.closing = uplink.stop();
        }
    }

    /// Tells the camera's thread that the connection is another one.
    fn renewed(&self) {
        if let Some(uplink) = &self.uplink {
            uplink.renewed();
        }
    }
}

/// What carries the session, on its way from the session's task.
pub(super) struct Carried(pub Arc<Carrier>);

impl std::fmt::Debug for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Carried")
    }
}

/// Hands frames to the session from the camera's thread, which does not wait for it: a task sends
/// them in turn, and how many may wait there is bounded where they are made ([`Uplink`]).
fn through(carrier: Arc<Carrier>, runtime: &tokio::runtime::Handle) -> Sends {
    let (frames, mut waiting) = mpsc::unbounded_channel::<(u8, u8, Bytes)>();
    runtime.spawn(async move {
        while let Some((codec, flags, frame)) = waiting.recv().await {
            // What a lost connection did not take is made up for by the key frame of the next.
            let _ = carrier.send_webcam_frame(codec, flags, frame).await;
        }
    });
    Arc::new(move |codec, flags, frame| {
        let _ = frames.send((codec, flags, frame));
    })
}

impl FrontController {
    /// Forgets the camera of a session that is over, and closes it where no room has it.
    pub(super) fn end_capture(&mut self) {
        if self.capture.shows.is_none() {
            self.capture.close_camera();
        }
        let capture = Capture::of(Arc::clone(&self.capture.cameras));
        let ended = std::mem::replace(&mut self.capture, capture);
        (self.capture.closing, self.capture.put_away) = (ended.closing, ended.put_away);
        (self.capture.uplink, self.capture.shows) = (ended.uplink, ended.shows);
        self.tend_capture();
    }

    /// Shows the camera to a room by `shows`, or to none any more.
    pub(super) fn film_for_room(&mut self, shows: Option<Shows>) {
        self.capture.shows = shows;
        self.tend_capture();
    }

    /// Closes the camera for everybody, by its user's hand.
    pub fn close_camera(&mut self) {
        self.turn_room_camera(false);
        self.turn_camera(false);
    }

    /// Turns the camera on or off by its user's hand.
    pub fn turn_camera(&mut self, on: bool) {
        self.end_question();
        let barred = self.camera_barred().filter(|_| on);
        if let Some(why) = barred {
            self.notice(ToastLevel::Warn, why, "");
        } else if !self.capture.webcam.turned(on) {
            self.notice(ToastLevel::Warn, REFUSED, "");
        }
        self.tend_capture();
    }

    /// Whether the session or its room has the camera now, which the window's own bar shows.
    #[must_use]
    pub fn has_camera(&self) -> bool {
        self.capture.uplink.is_some()
    }

    /// Why this session cannot have a camera at all, as the key of the words for it.
    fn camera_barred(&self) -> Option<&'static str> {
        let state = &self.ui.state;
        if state.snapshot.role == SessionRole::Viewer || !consent::CAMERA.allowed(&state.settings) {
            Some(REFUSED)
        } else if self.seamless.wanted {
            Some("client.camSeamless")
        } else {
            None
        }
    }

    /// Takes a question whose notice is gone as a no, and a notice away whose question is.
    fn end_question(&mut self) {
        let toasts = &mut self.ui.state.toasts;
        let webcam = &mut self.capture.webcam;
        if !toasts.iter().any(asks) {
            webcam.answered(false);
        } else if !webcam.asked {
            toasts.retain(|toast| !asks(toast));
            self.ui.mark_dirty();
        }
    }

    /// Reads what an update of the session means for the devices.
    pub(super) fn capture_hears(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::Carried(carrier) => {
                let sends = through(Arc::clone(&carrier.0), self.runtime.handle());
                self.capture.sends = Some(sends);
                self.capture.connected = true;
            }
            // The session is over, and what its user allowed was for this one.
            SessionUpdate::ConnectionFailed(_)
            | SessionUpdate::UntrustedCertificate(_)
            | SessionUpdate::ConnectionChanged(
                ConnectionStatus::Failed | ConnectionStatus::Disconnected,
            ) => self.end_capture(),
            SessionUpdate::ConnectionChanged(status) => {
                self.capture.connected = *status == ConnectionStatus::Connected;
                self.capture.renewed();
            }
            SessionUpdate::InUse(InUse { wire, .. }) => {
                self.capture.takes_jpeg = *wire != Wire::WebRtc;
                self.capture.renewed();
            }
            SessionUpdate::ServerSettings(settings) => self.settle_capture(settings),
            SessionUpdate::ControlText(text) => match word(text) {
                Some(Word::Demand(wanted)) => self.demand_camera(wanted),
                Some(Word::Disabled) => {
                    let was_on = self.capture.webcam.on;
                    self.capture.webcam.disable();
                    if was_on {
                        self.notice(ToastLevel::Warn, REFUSED, "");
                    }
                }
                Some(Word::Keyframe) => {
                    if let Some(uplink) = &self.capture.uplink {
                        uplink.ask_keyframe();
                    }
                }
                Some(Word::Room(bitrate)) => self.capture.room = bitrate,
                None => {}
            },
            _ => {}
        }
    }

    fn settle_capture(&mut self, settings: &Map<String, Value>) {
        let value = |key: &str| settings.get(key).and_then(|entry| entry.get("value"));
        let is = |key: &str| value(key) == Some(&Value::Bool(true));
        if let Some(kbps) = value("webcam_max_bitrate").and_then(Value::as_u64) {
            let kbps = u32::try_from(kbps).unwrap_or(u32::MAX);
            self.capture.bitrate = match kbps {
                0 => DEFAULT_BITRATE,
                kbps => kbps.saturating_mul(1000),
            };
        }
        let side = |key: &str| {
            let side = value(key)
                .and_then(Value::as_u64)
                .filter(|side| *side > 0)?;
            Some(u32::try_from(side).map_or(MAX_LONG_SIDE, |side| side.min(MAX_LONG_SIDE)))
        };
        let usual = Wish::default();
        (self.capture.wish.width, self.capture.wish.height) = (
            side("webcam_width").unwrap_or(usual.width),
            side("webcam_height").unwrap_or(usual.height),
        );
        if std::mem::replace(&mut self.capture.settled, true) {
            return;
        }
        self.capture.begins = is("webcam_on_start") && !is("webcam_on_demand");
    }

    fn demand_camera(&mut self, wanted: bool) {
        if !camera::SUPPORTED || (wanted && self.camera_barred().is_some()) {
            return;
        }
        self.end_question();
        if self.capture.webcam.demanded(wanted) {
            let words = self.ui.state.translator().t("client.camWanted").to_owned();
            let answer = UiCommand::SetSetting {
                key: ANSWER.to_owned(),
                value: json!(true),
            };
            let yes = "buttons.webcamEnableTitle";
            self.ui.state.push_offer(words, yes, answer);
            self.ui.mark_dirty();
        }
    }

    /// Takes in the user's yes to what the server asked.
    pub(super) fn allow_camera(&mut self) {
        if self.camera_barred().is_none() {
            self.capture.webcam.answered(true);
        }
        self.tend_capture();
    }

    /// Closes the camera, and the microphone of a room, while a phone has the program put away, at once,
    /// and opens them again after. Their switches stay as they are.
    pub fn film_while_seen(&mut self, seen: bool) {
        self.capture.put_away = !seen;
        self.tend_room_mic();
        self.tend_capture();
    }

    /// Opens and closes the camera as its switch and the session have it, and shows the switch as it
    /// is; whether anything of it is to be drawn.
    pub(super) fn tend_capture(&mut self) -> bool {
        let mut seen = false;
        if let Some(why) = self.capture.uplink.as_ref().and_then(Uplink::take_failure) {
            self.capture.close_camera();
            self.capture.webcam.failed(why.is_refusal());
            self.turn_room_camera(false);
            self.notice(ToastLevel::Error, "client.noCamera", &why.to_string());
            seen = true;
        }
        if self.session.is_none() {
            self.capture.sends = None;
        } else {
            if std::mem::take(&mut self.capture.begins) {
                self.demand_camera(true);
            }
            if let Some(why) = self.camera_barred()
                && self.capture.webcam.close()
            {
                self.notice(ToastLevel::Warn, why, "");
            }
        }
        if self.seamless.wanted && self.capture.shows.is_some() {
            self.turn_room_camera(false);
            self.notice(ToastLevel::Warn, "client.camSeamless", "");
        }
        self.end_question();
        seen |= self.show_switch(consent::CAMERA, self.capture.webcam.on);

        // A phone takes the camera from a program that is put away.
        let shown =
            self.session.is_some() && self.mode == FrontMode::Streaming && !self.capture.put_away;
        let sent = shown && consent::CAMERA.granted(&self.ui.state.settings);
        let sends = self.capture.sends.clone().filter(|_| sent);
        let shows = self.capture.shows.clone();
        let shows = shows.filter(|_| self.mode != FrontMode::Hub && !self.capture.put_away);
        self.tell_room_camera(shows.is_some());
        let aim = (sent || shows.is_some()).then(|| Aim {
            wish: Wish {
                jpeg: sent && self.ui.state.word("webcam_encoder") == "mjpeg",
                ..self.capture.wish
            },
            bitrate: self.capture.bitrate.min(self.capture.room),
        });
        let open = self.capture.uplink.as_ref();
        if open.is_some_and(|open| !aim.is_some_and(|aim| open.follow(aim))) {
            self.capture.close_camera();
        }
        if self.capture.uplink.is_none()
            && let Some(aim) = aim.filter(|_| sends.is_some() || shows.is_some())
        {
            let cameras = Arc::clone(&self.capture.cameras);
            let before = self.capture.closing.take();
            self.capture.uplink = Some(Uplink::start(cameras, aim, before));
        }
        if let Some(uplink) = &self.capture.uplink {
            uplink.send_by(sends);
            uplink.show_by(shows);
            uplink.connected(self.capture.connected, self.capture.takes_jpeg);
            if let Some(name) = uplink.take_opened() {
                self.notice(ToastLevel::Info, "client.camOpened", &name);
                seen = true;
            }
        }
        seen
    }

    /// Has the interface show the switch of a device as it is; whether that is another look than before.
    ///
    /// Of a switch the server locked the interface shows the server's value. That is off where the
    /// server forbids the device, and else is brought to what is so, for its user to change.
    pub(super) fn show_switch(&mut self, device: consent::Own, on: bool) -> bool {
        let mut seen = false;
        let (key, value) = (device.switch(), Value::Bool(on));
        let settings = &mut self.ui.state.settings;
        if settings.client_override(key) != Some(&value) {
            settings.set_client_override(key, value.clone(), true);
            seen = true;
        }
        if let Some(said) = settings.server_setting(key)
            && device.allowed(settings)
            && (said.locked || said.allowed.is_some())
        {
            let said = ServerSettingState {
                value,
                locked: false,
                allowed: None,
                ..said.clone()
            };
            settings.set_server_setting(key, said);
            seen = true;
        }
        if seen {
            self.ui.mark_dirty();
        }
        seen
    }
}

#[cfg(test)]
mod tests;
