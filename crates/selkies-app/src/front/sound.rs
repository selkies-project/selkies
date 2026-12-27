/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How much sound is held, as the user picked it (`audio_target_buffer_ms`).
//!
//! A size up to 10 ms is how long the packets are, which everybody on the display shares, so it is
//! asked of the server. A longer one is the reserve this program's player keeps, which nobody else
//! notices, over packets of 10 ms. Over WebRTC and WebTransport the server's packets and its
//! reserve hold.

use selkies_client_core::types::Wire;
use serde_json::Value;

use super::FrontController;

/// The size, as the server names it and the user picks it.
pub(super) const BUFFER: &str = "audio_target_buffer_ms";
/// The length of a packet, which the server takes.
pub(super) const PACKET: &str = "audio_frame_duration_ms";
/// The longest packet a size asks for. A longer one delays the sound and protects it from nothing.
const PACKET_MOST_MS: f64 = 10.0;

fn ms(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

impl FrontController {
    /// The user's size, where the server lets it be picked.
    fn picked_buffer(&self) -> Option<f64> {
        let held = self.ui.state.settings.server_setting(BUFFER)?;
        let pick = self.vault.prefs.picks.get(BUFFER)?;
        ms(pick).filter(|_| !held.locked && held.accepts(pick))
    }

    /// Has the player hold the user's size.
    pub(super) fn hold_buffer(&self) {
        let wire = self.transport_in_use.as_ref().map(|in_use| in_use.wire);
        let own = matches!(wire, None | Some(Wire::WebSocket));
        self.ear.choose(self.picked_buffer().filter(|_| own));
    }

    /// The packets the user's size asks for, as the server spells them: the longest it allows up to
    /// the size and 10 ms, or its shortest where all are longer.
    pub(super) fn packet_of_buffer(&self) -> Option<Value> {
        let most = self.picked_buffer()?.min(PACKET_MOST_MS);
        let held = self.ui.state.settings.server_setting(PACKET)?;
        let lengths = held.allowed.iter().flatten();
        let mut lengths: Vec<_> = lengths.filter_map(|v| Some((ms(v)?, v))).collect();
        lengths.sort_by(|a, b| a.0.total_cmp(&b.0));
        let fits = lengths.iter().rfind(|(length, _)| *length <= most);
        let packet = fits.or(lengths.first())?;
        (!held.locked).then(|| packet.1.clone())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::front::heard::tests::Desk;
    use crate::front::{SessionCommand, SessionUpdate, UiCommand};

    fn server(reserve: &str, packets: &[&str]) -> SessionUpdate {
        let said = json!({
            "encoder": {"value": "h264enc"},
            "audio_channels": {"value": 2},
            "audio_codec": {"value": "opus", "allowed": ["opus", "pcm"]},
            BUFFER: {"value": reserve, "allowed": ["2.5", "5", "10", "20", "40"]},
            PACKET: {"value": "10", "allowed": packets},
        });
        SessionUpdate::ServerSettings(said.as_object().cloned().unwrap_or_default().into())
    }

    fn pick(desk: &mut Desk, key: &str, value: &str) -> Vec<Value> {
        desk.front.execute_ui_command(UiCommand::SetSetting {
            key: key.to_owned(),
            value: json!(value),
        });
        settings(desk)
    }

    fn settings(desk: &mut Desk) -> Vec<Value> {
        std::iter::from_fn(|| desk.told.try_recv().ok())
            .filter_map(|command| match command {
                SessionCommand::SendSettings(map) => Some(Value::Object(map)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_size_is_the_packets_or_this_players_reserve() {
        let mut desk = Desk::new("buffer");
        desk.front
            .apply_session_update(server("10", &["2.5", "5", "10", "20"]));
        assert!(settings(&mut desk).is_empty(), "nothing was picked");
        assert_eq!(
            pick(&mut desk, "audio_codec", "pcm"),
            [json!({"audio_codec": "pcm", "picked": ["audio_codec"]})]
        );
        assert_eq!(
            pick(&mut desk, BUFFER, "5"),
            [json!({PACKET: "5", "picked": [PACKET]})]
        );
        assert_eq!(
            pick(&mut desk, BUFFER, "40"),
            [json!({PACKET: "10", "picked": [PACKET]})],
            "no longer packet than 10 ms"
        );
        let map = json!({"audio_channels": 2});
        desk.front.ear.told(map.as_object().expect("an object"));
        assert_eq!(desk.front.ear.stats().reserve, 40);
        // The server says its settings again.
        desk.front
            .apply_session_update(server("10", &["2.5", "5", "10", "20"]));
        assert_eq!(desk.front.ear.stats().reserve, 40);
    }

    #[test]
    fn a_kept_size_holds_on_the_next_connection() {
        let mut desk = Desk::new("buffer-kept");
        let picks = &mut desk.front.vault.prefs.picks;
        picks.insert(BUFFER.to_owned(), json!("2.5"));
        desk.front.apply_session_update(server("40", &["5", "10"]));
        assert_eq!(settings(&mut desk), [json!({PACKET: "5"})]);
        let map = json!({"audio_channels": 2, BUFFER: "40"});
        desk.front.ear.told(map.as_object().expect("an object"));
        assert_eq!(desk.front.ear.stats().reserve, 10, "not the server's 40");
    }
}
