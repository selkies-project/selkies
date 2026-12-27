/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's stream held to what the decoders here show ([`selkies_ui::playable`]).
//!
//! The settings are looked at whenever the server says them, and when a decoder refuses the stream
//! or the server says that it sends none. What is changed for it is asked of the server and not
//! kept as the user's own pick, since another device, or this one with another driver, may show it.

use std::time::{Duration, Instant};

use selkies_client_core::decode::{Abilities, StreamFormat};
use selkies_ui::playable::{Format, Playable, Settling};
use selkies_ui::state::{PageNotice, ToastLevel};
use serde_json::{Map, Value};

use super::FrontController;

/// The settings that decide the stream's format.
pub(super) const FORMAT_SETTINGS: [&str; 3] = ["encoder", "video_fullcolor", "video_10bit"];

/// How long the server has to do as asked; what it says before may be of an earlier message.
const ANSWER: Duration = Duration::from_secs(2);

/// What was asked of the server for its stream to be shown here.
#[derive(Debug)]
pub(super) struct Asked {
    at: Instant,
    values: Map<String, Value>,
}

/// The notice that says why there is no picture.
const NOTICE: &str = "cannot_decode";

fn format(format: StreamFormat) -> Format {
    Format {
        codec: format.codec.wire_name().to_owned(),
        full_color: format.full_color,
        ten_bit: format.ten_bit,
    }
}

/// A format as people write it.
fn words(wanted: &Format) -> String {
    StreamFormat::all()
        .into_iter()
        .find(|known| format(*known) == *wanted)
        .map_or_else(|| wanted.codec.clone(), |known| known.to_string())
}

/// What the decoders here show, for the interface.
fn playable(ours: &Abilities) -> Playable {
    let formats = ours.shown.iter().map(|shown| format(shown.format));
    Playable {
        formats: formats.collect(),
        ..Playable::default()
    }
}

impl FrontController {
    /// Forgets what the last session taught of the decoders.
    pub(super) fn begin_playing(&mut self) {
        if let Some(here) = &mut self.ui.state.device.playable {
            here.begin_session();
        }
        self.settling = None;
        // What the last server was asked for is not what this one's user picked.
        for key in FORMAT_SETTINGS {
            let settings = &mut self.ui.state.settings;
            settings.clear_client_override(key);
            if let Some(pick) = self.vault.prefs.picks.get(key) {
                settings.set_client_override(key, pick.clone(), true);
            }
        }
        self.say_undecodable(None);
    }

    /// Takes in that the server said its settings.
    pub(super) fn server_said_settings(&mut self) {
        // By now the session's own task has waited for the answers.
        let here = &mut self.ui.state.device.playable;
        here.get_or_insert_with(|| playable(Abilities::ours()));
        self.settled();
        if self.settling.is_none() {
            self.settle_stream();
        }
    }

    /// A picture came, so what was asked for has been done.
    pub(super) fn stream_shows(&mut self) {
        if self.settling.take().is_some() {
            self.say_undecodable(None);
        }
    }

    /// Looks whether the server did as asked. What it still has otherwise after a while it holds.
    fn settled(&mut self) {
        let Some(asked) = &mut self.settling else {
            return;
        };
        let settings = &mut self.ui.state.settings;
        asked.values.retain(|key, wanted| {
            let has = settings.server_setting(key);
            has.is_some_and(|has| has.value != *wanted)
        });
        if !asked.values.is_empty() && asked.at.elapsed() < ANSWER {
            return;
        }
        for (key, _) in std::mem::take(&mut asked.values) {
            settings.clear_client_override(&key);
            if let Some(here) = &mut self.ui.state.device.playable {
                here.held.insert(key);
            }
        }
        self.settling = None;
    }

    /// A decoder refused the stream.
    pub(super) fn stream_refused(&mut self, refused: StreamFormat) {
        self.refuse(&[format(refused)]);
    }

    /// The server sends no picture, as this client took none of `mime`.
    pub(super) fn video_declined(&mut self, mime: &str) {
        let name = mime.rsplit('/').next().unwrap_or_default();
        let codec = name.to_ascii_lowercase();
        let of_codec = StreamFormat::all().into_iter().map(format);
        let refused: Vec<Format> = of_codec.filter(|format| format.codec == codec).collect();
        self.refuse(&refused);
    }

    fn refuse(&mut self, refused: &[Format]) {
        self.settled();
        // What was asked for just now is still on its way, and so are frames of the stream before.
        if self.settling.is_some() {
            return;
        }
        if let Some(here) = &mut self.ui.state.device.playable {
            for format in refused {
                if !here.refused.contains(format) {
                    here.refused.push(format.clone());
                }
            }
        }
        if !self.settle_stream()
            && let Some(format) = refused.first()
        {
            // The settings say another format than the one that came.
            self.say_undecodable(Some(format));
        }
    }

    /// Asks for a stream that is shown here, or says that there is none; returns whether something
    /// was done.
    fn settle_stream(&mut self) -> bool {
        match self.ui.state.settle_stream() {
            Settling::Plays => {
                self.say_undecodable(None);
                false
            }
            Settling::Never(format) => {
                self.say_undecodable(Some(&format));
                true
            }
            Settling::Ask(changes) => {
                let mut asked = Map::new();
                for (key, value) in changes {
                    let settings = &mut self.ui.state.settings;
                    settings.set_client_override(key, value.clone(), true);
                    asked.insert(key.to_owned(), value);
                }
                log::warn!(
                    target: "decode",
                    "no decoder shows the stream; asking for {}",
                    Value::Object(asked.clone())
                );
                self.say_undecodable(None);
                let now = self.ui.state.format_now();
                self.notice(ToastLevel::Warn, "client.nowDecodes", &words(&now));
                self.settling = Some(Asked {
                    at: Instant::now(),
                    values: asked.clone(),
                });
                self.send_settings(asked);
                true
            }
        }
    }

    /// Shows why there is no picture for as long as there is none, or takes that away.
    fn say_undecodable(&mut self, format: Option<&Format>) {
        let message = format.map(|format| {
            let says = self.ui.state.translator().t("client.cannotDecode");
            says.replace("{format}", &words(format))
        });
        let notices = &mut self.ui.state.page_notices;
        let standing = notices.iter().position(|notice| notice.id == NOTICE);
        if standing.map(|at| &notices[at].message) == message.as_ref() {
            return;
        }
        if let Some(at) = standing {
            notices.remove(at);
        }
        self.ui.mark_dirty();
        let (Some(format), Some(message)) = (format, message) else {
            return;
        };
        log::error!(
            target: "decode",
            "this session streams {}, which no decoder here shows",
            words(format)
        );
        self.ui.state.page_notices.push(PageNotice {
            id: NOTICE.to_owned(),
            level: ToastLevel::Error,
            message,
            ..PageNotice::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use selkies_client_core::ClientConfig;
    use serde_json::json;

    use super::*;
    use crate::front::SessionUpdate;
    use crate::front::heard::tests::Desk;

    #[test]
    fn what_one_server_was_asked_for_is_no_pick_for_the_next() {
        let mut desk = Desk::new("format-picks");
        let front = &mut desk.front;
        front.keep_pick("encoder", json!("h265enc"));
        front.begin_playing();
        front.ui.state.device.playable = Some(Playable {
            formats: vec![Format {
                codec: "h264".to_owned(),
                full_color: false,
                ten_bit: false,
            }],
            ..Playable::default()
        });
        let said = json!({"encoder": {"value": "h265enc", "allowed": ["h265enc", "h264enc"]}});
        let said = said.as_object().expect("settings").clone();
        front.apply_session_update(SessionUpdate::ServerSettings(said.into()));
        let picked = |front: &FrontController| {
            let settings = &front.ui.state.settings;
            settings.client_override("encoder").cloned()
        };
        assert_eq!(picked(front), Some(json!("h264enc")));
        front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
        assert_eq!(picked(front), Some(json!("h265enc")));
    }

    #[test]
    fn every_format_has_its_name_and_its_words() {
        for known in StreamFormat::all() {
            assert_eq!(words(&format(known)), known.to_string());
        }
    }
}
