/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whatever a server says, the client goes on: messages of every kind it knows, with values that
//! are none of theirs. `FUZZ_ROUNDS` makes it say more than an ordinary run of the tests has time
//! for; the parsers of `selkies-client-core` have a fuzz target of their own.

use selkies_ui::contract::ClientCapabilities;
use selkies_ui::input::ViewportPreset;
use serde_json::json;

use super::tests::TempDirGuard;
use super::*;

const NUMBERS: [&str; 16] = [
    "0",
    "-1",
    "1",
    "2",
    "60",
    "1e300",
    "-1e300",
    "0.0000001",
    "16384",
    "65536",
    "2147483648",
    "-2147483649",
    "4294967296",
    "9223372036854775807",
    "-9223372036854775808",
    "18446744073709551615",
];
const TEXTS: [&str; 12] = [
    "",
    "a",
    "a,b",
    "/",
    "..",
    "display",
    "primary",
    "display2",
    "0123456789abcdef0123456789abcdef",
    "\u{202e}x",
    "\u{1f600}",
    "\0",
];
/// What a message in JSON says it is.
const TYPES: [&str; 14] = [
    "clipboard_files",
    "copied",
    "display_settings",
    "file_dialog",
    "media_player",
    "notice",
    "ping",
    "print_document",
    "printers",
    "server_settings",
    "stream_info",
    "stream_resolution",
    "stream_stats",
    "window",
];
/// What the other messages begin with.
const WORDS: [&str; 19] = [
    "",
    "system,",
    "DISPLAY_CONFIG_UPDATE,",
    "pointer,",
    "caret,",
    "video_declined,",
    "windows,",
    "apps_state,",
    "apps_job,",
    "command_error,",
    "CAPTURE_DEMAND microphone ",
    "CAPTURE_DEMAND camera ",
    "WEBCAM_BITRATE ",
    "WEBCAM_KEYFRAME",
    "PAGE_VISIBILITY",
    "midi_unavailable",
    "VIDEO_STOPPED",
    "AUDIO_DISABLED",
    "MICROPHONE_DISABLED",
];
/// The names values go by.
const KEYS: &str = "action allowed app artist at count cpu_percent data directory displayId displays \
    encode_ms encoder error event files folder fps framerate h height id info installed jobs layouts \
    length locked max mem_total mem_used message min mode multiple name number path pen percent player \
    players position progress rate rects seq settings size size_bytes state stats status title touch \
    type value video_crf volume w width windows x y";
const SETTINGS: &str = "apps_catalog audio_bitrate audio_channels audio_target_buffer_ms \
    clipboard_enabled color_scheme command_enabled display_count enable_dual_mode encoder framerate \
    gamepad_enabled grab_shortcut is_manual_resolution_mode machine_trouble manual_height manual_width \
    max_displays microphone_enabled rate_control_mode scaling_dpi second_screen server_os text_scale \
    trackpad_speed ui_title use_css_scaling video_bitrate video_crf video_fullcolor";

/// Says things by chance, the same in every run.
struct Chance {
    state: u64,
    keys: Vec<&'static str>,
}

impl Chance {
    fn next(&mut self, below: usize) -> usize {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        usize::try_from(self.state % below as u64).expect("an index")
    }

    fn of(&mut self, all: &[&'static str]) -> &'static str {
        all[self.next(all.len())]
    }

    fn word(&mut self) -> &'static str {
        match self.next(4) {
            0 => self.of(&TYPES),
            1 => self.of(&NUMBERS),
            _ => self.of(&TEXTS),
        }
    }

    /// A value with at most `deep` more within each other.
    fn value(&mut self, deep: u32) -> Value {
        match self.next(if deep == 0 { 5 } else { 9 }) {
            0 => Value::Null,
            1 => Value::Bool(self.next(2) == 0),
            2 | 3 => serde_json::from_str(self.of(&NUMBERS)).expect("a number"),
            4 => self.word().into(),
            5 => (0..self.next(5)).map(|_| self.value(deep - 1)).collect(),
            _ => Value::Object(self.object(deep - 1)),
        }
    }

    fn object(&mut self, deep: u32) -> Map<String, Value> {
        let keys = self.keys.clone();
        (0..self.next(7))
            .map(|_| (self.of(&keys).to_owned(), self.value(deep)))
            .collect()
    }

    fn settings(&mut self) -> Map<String, Value> {
        let mut said = Map::new();
        for key in SETTINGS.split_whitespace() {
            if self.next(3) == 0 {
                let mut setting = json!({"value": self.value(1), "min": self.value(0),
                    "max": self.value(0), "allowed": self.value(2), "locked": self.value(0)});
                if key == "framerate" && self.next(2) == 0 {
                    setting["value"] = "display".into();
                }
                said.insert(key.to_owned(), setting);
            }
        }
        said
    }

    fn text(&mut self) -> String {
        match self.next(3) {
            0 => {
                let mut message = self.object(3);
                message.insert("type".to_owned(), self.of(&TYPES).into());
                Value::Object(message).to_string()
            }
            1 => format!("{}{}", self.of(&WORDS), self.value(4)),
            _ => {
                let mut text = self.of(&WORDS).to_owned();
                for _ in 0..self.next(7) {
                    text.push_str(self.word());
                    text.push(',');
                }
                text
            }
        }
    }
}

#[test]
fn whatever_a_server_says_the_client_goes_on() {
    let rounds = std::env::var("FUZZ_ROUNDS").ok();
    let rounds = rounds.and_then(|rounds| rounds.parse().ok()).unwrap_or(4);
    let dir = TempDirGuard::new("hostile");
    let mut chance = Chance {
        state: 0x9e37_79b9_7f4a_7c15,
        keys: KEYS.split_whitespace().collect(),
    };
    for _ in 0..rounds {
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .expect("create front controller");
        front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
        front.apply_session_update(SessionUpdate::ConnectionChanged(
            ConnectionStatus::Connected,
        ));
        for nth in 0..150 {
            match chance.next(5) {
                0 => {
                    let said = chance.settings();
                    println!("settings {}", json!(said));
                    front.apply_session_update(SessionUpdate::ServerSettings(said.into()));
                }
                1 => {
                    let cursor = chance.value(3).to_string();
                    println!("cursor {cursor}");
                    front.apply_session_update(SessionUpdate::CursorUpdate(cursor.into()));
                }
                _ => {
                    let text = chance.text();
                    println!("text {text}");
                    front.apply_session_update(SessionUpdate::ControlText(text.into()));
                }
            }
            if nth % 25 == 0 {
                front.ui.state.dashboard_open = chance.next(2) == 0;
                front.ui.state.active_tab = chance.next(7);
                front.ui.mark_dirty();
                let _ = front.ui.draw_cpu();
                let rate = 59.94 + chance.next(3) as f64;
                front.look(true, Some(rate), Instant::now());
                front.send_rate();
                front.poll_session_events();
                let _ = front.pointer_drawn();
                let _ = front.tools();
                front.drain_window_actions();
            }
        }
    }
}
