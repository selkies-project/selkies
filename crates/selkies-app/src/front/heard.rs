/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server says of its connection, its streams, its settings, and itself, as the interface
//! shows it.
//!
//! The server may stop a stream by itself, and a display that is shared may stream with what
//! somebody else picked. The interface then shows what is, and the user's own pick stays kept
//! beneath: it holds again as the user picks anew, and on the next connection.
//!
//! Its own figures it sends to who asks, and is asked while they are on the screen.
//!
//! It may say that a program listens for a microphone (`CAPTURE_DEMAND`). A server's word turns on
//! nothing of this device's by itself ([`crate::consent`]), so the user is asked, once for a session;
//! after a yes the microphone is on while a program listens. A user who uses the switch has decided.

use selkies_client_core::decode::DecoderBackend;
use selkies_ui::contract::{ConnectionStatus, SessionRole, StreamKind, UiCommand};
use selkies_ui::i18n::{Locale, Translator};
use selkies_ui::settings::{SettingsStore, is_per_display_setting};
use selkies_ui::state::{ModalKind, StatsOverlayMode, TelemetrySample, ToastLevel};
use serde_json::{Value, json};

use super::{FrontController, PRIMARY_DISPLAY_ID};
use crate::consent;

/// The setting the answer to the question for a microphone comes as.
pub(super) const DEMAND: &str = "microphone_demand";

/// Why a virtual machine takes neither a copy nor an upload, and how long that is shown.
const NO_AGENT: &str = "notifications.machineNoAgent";
const NO_AGENT_MS: u32 = 12_000;

/// The button that asks for a machine's screen again.
pub(super) const MACHINE_AGAIN: &str = "machine_again";

/// What was heard, and asked for.
#[derive(Debug, Default)]
pub struct Heard {
    /// The server's part of the figures, as it was last told.
    pub(super) figures: TelemetrySample,
    asked_figures: bool,
    demand: Demand,
    told_of_agent: bool,
}

/// Who has the say over the microphone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Demand {
    /// Nobody was asked.
    #[default]
    New,
    /// The user was asked, and a program listens or does not any more.
    Asked { listens: bool },
    /// The user said yes: the programs of the session.
    Session,
    /// The user, by the switch.
    User,
}

impl FrontController {
    /// Takes one of the server's plain words; whether it was one of these.
    pub(super) fn hear_word(&mut self, word: &str) -> bool {
        match word {
            "CONNECTION poor" => self.ui.state.poor_connection = true,
            "CONNECTION ok" => self.ui.state.poor_connection = false,
            "VIDEO_STARTED" => self.stream_is("video_enabled", true),
            // Said as well of a picture that was stopped here for want of anybody to see it.
            "VIDEO_STOPPED" if self.seen.has_stopped() => {}
            "VIDEO_STOPPED" => self.stream_is("video_enabled", false),
            "AUDIO_STARTED" => self.stream_is("audio_enabled", true),
            "AUDIO_STOPPED" | "AUDIO_DISABLED" => self.stream_is("audio_enabled", false),
            "MICROPHONE_DISABLED" => self.turn_microphone(false),
            _ => {
                let Some(demand) = word.strip_prefix("CAPTURE_DEMAND ") else {
                    return false;
                };
                if let Some(wanted) = demand.strip_prefix("microphone ") {
                    self.hear_demand(wanted == "1");
                }
            }
        }
        self.ui.mark_dirty();
        true
    }

    /// A program of the session listens for a microphone, or none does any more.
    fn hear_demand(&mut self, listens: bool) {
        if !consent::MICROPHONE.allowed(&self.ui.state.settings) {
            return;
        }
        match self.heard.demand {
            Demand::New if listens && !self.ui.state.on("microphone_enabled") => {
                let command = UiCommand::SetSetting {
                    key: DEMAND.to_owned(),
                    value: json!(true),
                };
                let words = self.ui.state.translator().t("client.micWanted").to_owned();
                let yes = "buttons.microphoneEnableTitle";
                self.ui.state.push_offer(words, yes, command);
                self.heard.demand = Demand::Asked { listens };
            }
            Demand::Asked { .. } => self.heard.demand = Demand::Asked { listens },
            Demand::Session => self.turn_microphone(listens),
            Demand::New | Demand::User => {}
        }
    }

    /// The user lets the session's programs have the microphone while they listen.
    pub(super) fn grant_demand(&mut self) {
        if let Demand::Asked { listens } = self.heard.demand {
            self.heard.demand = Demand::Session;
            self.turn_microphone(listens);
        }
    }

    /// The user used the microphone's switch.
    pub(super) fn microphone_is_the_users(&mut self) {
        self.heard.demand = Demand::User;
    }

    /// Turns the microphone on or off, and its switch with it.
    pub(super) fn turn_microphone(&mut self, on: bool) {
        let demand = self.heard.demand;
        let settings = &mut self.ui.state.settings;
        settings.set_client_override("microphone_enabled", json!(on), true);
        self.execute_ui_command(UiCommand::ToggleStream {
            kind: StreamKind::Microphone,
            enabled: on,
        });
        self.heard.demand = demand;
    }

    /// Whether the session or its room has the microphone now, which the window's own bar shows.
    #[must_use]
    pub fn has_microphone(&self) -> bool {
        let own = self.ui.state.settings.client_override("microphone_enabled");
        self.room_mic.is_on() || (self.session.is_some() && own == Some(&Value::Bool(true)))
    }

    /// The user turns the microphone off, with its badge.
    pub fn close_microphone(&mut self) {
        self.turn_room_mic(false);
        self.turn_microphone(false);
        self.microphone_is_the_users();
    }

    /// Closes the microphone where the server takes none any more, and has the interface show its switch
    /// as it is: one the server locks or hides would leave it open out of its user's sight.
    pub(super) fn tend_microphone(&mut self) -> bool {
        if self.session.is_none() {
            return false;
        }
        let is_on = |settings: &SettingsStore| {
            let own = settings.client_override(consent::MICROPHONE.switch());
            own == Some(&Value::Bool(true))
        };
        let settings = &self.ui.state.settings;
        if is_on(settings) && !consent::MICROPHONE.allowed(settings) {
            self.turn_microphone(false);
        }
        let on = is_on(&self.ui.state.settings);
        self.show_switch(consent::MICROPHONE, on)
    }

    /// Asks the server for its figures while they are on the screen, and no longer. The head of the
    /// open interface has the round trip, which is one of them.
    pub(super) fn ask_figures(&mut self) {
        let state = &self.ui.state;
        let shown = state.snapshot.status == ConnectionStatus::Connected
            && (state.stats_overlay.mode != StatsOverlayMode::Off
                || state.modal == ModalKind::Diagnostics
                || state.dashboard_open);
        if shown == self.heard.asked_figures {
            return;
        }
        self.heard.asked_figures = shown;
        self.heard.figures = TelemetrySample::default();
        self.send_control(format!("_stats,{}", u8::from(shown)));
    }

    /// The server's figures (`stream_stats`), which the next sample carries.
    pub(super) fn hear_figures(&mut self, message: &Value) {
        let stats = message.get("stats");
        let figure = |key: &str| stats?.get(key)?.as_f64().filter(|n| n.is_finite());
        let of = |key| figure(key).unwrap_or(0.0) as f32;
        let used = figure("mem_total")
            .filter(|total| *total > 0.0)
            .and_then(|total| Some(figure("mem_used")? / total * 100.0));
        self.heard.figures = TelemetrySample {
            encoded_fps: figure("encoded_fps").map(|rate| rate as f32),
            encode_ms: of("encode_ms"),
            capture_ms: (of("pipeline_ms") - of("encode_ms")).max(0.0),
            cpu_pct: of("cpu_percent"),
            gpu_pct: of("gpu_percent"),
            mem_pct: used.unwrap_or(0.0) as f32,
            ..TelemetrySample::default()
        };
    }

    /// How the server makes the stream (`stream_info`).
    pub(super) fn hear_stream_info(&mut self, message: &Value) -> bool {
        let Some(info) = message.get("info") else {
            return false;
        };
        let word = |key: &str| info.get(key).and_then(Value::as_str).unwrap_or_default();
        let is = |key: &str| info.get(key).and_then(Value::as_bool) == Some(true);
        let shown = &mut self.ui.state.stream_info;
        word("backend").clone_into(&mut shown.backend);
        word("capture").clone_into(&mut shown.capture);
        shown.zero_copy = is("zero_copy");
        word("encoder").clone_into(&mut shown.encoder_name);
        shown.hardware_encode = is("hardware");
        word("gpu").clone_into(&mut shown.gpu_name);
        true
    }

    /// The switch `key` of a stream shows whether it runs.
    fn stream_is(&mut self, key: &str, on: bool) {
        self.ui.state.settings.release(key);
        if self.ui.state.on(key) != on {
            self.ui.state.settings.hold(key, json!(on));
        }
    }

    /// What this display streams with (`display_settings`), where another shares it.
    pub(super) fn hear_display_settings(&mut self, message: &Value) -> bool {
        let display = message.get("displayId").and_then(Value::as_str);
        if display.is_some_and(|display| display != PRIMARY_DISPLAY_ID) {
            return false;
        }
        let Some(said) = message.get("settings").and_then(Value::as_object) else {
            return false;
        };
        // Of anything else, this device's own above all, the switch would show what is not so.
        let of_stream = |key: &str| is_per_display_setting(key);
        let said = said
            .iter()
            .filter(|(key, value)| of_stream(key) && !value.is_null());
        for (key, value) in said {
            self.ui.state.settings.hold(key, value.clone());
        }
        true
    }

    /// Says why the screen of the machine this session shows is away (`machine_trouble` of the
    /// server's settings), over its last picture too. A machine that refused is not asked again by
    /// itself, which could lock the login out, so a controller has a button for it: once, until the
    /// server's answer has it said again.
    pub(super) fn say_machine(&mut self) {
        let state = &mut self.ui.state;
        let trouble = state.settings.server_setting("machine_trouble");
        let words = match trouble.and_then(|said| said.value.as_str()) {
            Some("away") => Some("client.machineAway"),
            Some("login") => Some("client.machineLogin"),
            Some("certificate") => Some("client.machineCertificate"),
            Some("refused") => Some("client.machineRefused"),
            _ => None,
        };
        let asks =
            words != Some("client.machineAway") && state.snapshot.role == SessionRole::Controller;
        let again = UiCommand::SetSetting {
            key: MACHINE_AGAIN.to_owned(),
            value: json!(true),
        };
        let offer = asks.then_some(("appsModal.retryButton", again));
        state.say_while("machine", words, offer);
        self.ui.mark_dirty();
    }

    /// Says that a copy did not reach the virtual machine, as no guest agent runs in it: once,
    /// however often its user copies.
    pub(super) fn say_no_agent(&mut self) {
        if std::mem::replace(&mut self.heard.told_of_agent, true) {
            return;
        }
        let words = self.ui.state.translator().t(NO_AGENT).to_owned();
        self.ui
            .state
            .push_toast(ToastLevel::Warn, words, NO_AGENT_MS);
        self.ui.mark_dirty();
    }

    /// Why an upload was refused, and how long that is shown: a virtual machine without a guest
    /// agent is told of in the server's English, and said in the user's language.
    pub(super) fn in_words<'a>(&self, refusal: &'a str) -> (&'a str, u32) {
        if refusal.contains(Translator::new(Locale::En).t(NO_AGENT)) {
            (self.ui.state.translator().t(NO_AGENT), NO_AGENT_MS)
        } else {
            (refusal, 8_000)
        }
    }

    /// What decodes the picture here, which stands beside what encodes it.
    pub(super) fn note_decoder(&mut self, decoder: DecoderBackend) {
        let shown = &mut self.ui.state.stream_info;
        if shown.decoder_name == decoder.name() && shown.hardware_decode == decoder.is_hardware() {
            return;
        }
        decoder.name().clone_into(&mut shown.decoder_name);
        shown.hardware_decode = decoder.is_hardware();
        self.ui.mark_dirty();
    }

    /// Another connection, whose server has said nothing yet.
    pub(super) fn hear_anew(&mut self) {
        self.ui.state.settings.release_all();
        self.ui.state.poor_connection = false;
        self.heard.asked_figures = false;
        self.heard.figures = TelemetrySample::default();
    }
}

#[cfg(test)]
pub(super) mod tests;
