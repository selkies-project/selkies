/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::sync::Arc;

use parking_lot::Mutex;
use selkies_client_core::{ClientConfig, UntrustedCertificate};
use selkies_ui::contract::ClientCapabilities;
use selkies_ui::input::ViewportPreset;
use tokio::sync::mpsc;

use super::*;
use crate::front::tests::TempDirGuard;
use crate::front::{
    ActiveSession, CertificateQuestion, FrontMode, SealSkinUpdate, SessionCommand, SessionUpdate,
    Waiting, WindowAction,
};
use crate::vault::ClientVault;

/// A session, and what its server is told.
pub struct Desk {
    pub front: FrontController,
    pub told: mpsc::Receiver<SessionCommand>,
    _dir: TempDirGuard,
}

impl Desk {
    pub fn new(name: &str) -> Self {
        let dir = TempDirGuard::new(name);
        let vault = ClientVault::open(&dir.0).expect("a vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .expect("a front");
        let (cmd_tx, told) = mpsc::channel(64);
        let (mic_tx, _) = mpsc::channel(4);
        let (update_tx, update_rx) =
            crate::front::tells::channel::<SessionUpdate>(16, &Arc::default());
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        front.mode = FrontMode::Streaming;
        front.ui.state.snapshot.status = ConnectionStatus::Connected;
        Self {
            front,
            told,
            _dir: dir,
        }
    }

    fn hear(&mut self, text: &str) {
        self.front.handle_control_text(text);
    }

    fn told(&mut self) -> Vec<String> {
        let mut verbs = Vec::new();
        while let Ok(command) = self.told.try_recv() {
            if let SessionCommand::SendControl(verb) = command {
                verbs.push(verb);
            }
        }
        verbs
    }

    /// Whether the microphone was turned on or off since the last look.
    fn microphone(&mut self) -> Vec<bool> {
        let actions = std::mem::take(&mut self.front.pending_actions);
        let turned = actions.into_iter().filter_map(|action| match action {
            WindowAction::SetMicCapture { enabled, .. } => Some(enabled),
            _ => None,
        });
        turned.collect()
    }

    fn on(&self, key: &str) -> bool {
        self.front.ui.state.on(key)
    }

    fn offers(&self) -> usize {
        let toasts = &self.front.ui.state.toasts;
        toasts.iter().filter(|toast| toast.offer.is_some()).count()
    }
}

#[test]
fn the_switches_show_what_the_server_says_and_keep_the_users_pick() {
    let mut desk = Desk::new("switches");
    for (stops, starts, key) in [
        ("VIDEO_STOPPED", "VIDEO_STARTED", "video_enabled"),
        ("AUDIO_STOPPED", "AUDIO_STARTED", "audio_enabled"),
        ("AUDIO_DISABLED", "AUDIO_STARTED", "audio_enabled"),
    ] {
        desk.hear(stops);
        assert!(!desk.on(key), "{stops}");
        desk.hear(starts);
        assert!(desk.on(key), "{starts}");
        desk.hear(stops);
        desk.front.met_anew();
        assert!(desk.on(key), "another connection");
    }
    assert!(desk.front.vault.prefs.picks.is_empty());

    desk.hear("CONNECTION poor");
    assert!(desk.front.ui.state.poor_connection);
    desk.hear("CONNECTION ok");
    assert!(!desk.front.ui.state.poor_connection);
}

#[test]
fn a_picture_stopped_out_of_sight_is_not_switched_off() {
    let mut desk = Desk::new("hidden");
    let now = std::time::Instant::now();
    desk.front.seen.gone(now);
    desk.front.look(false, None, now);
    assert_eq!(desk.told(), ["STOP_VIDEO"]);
    desk.hear("VIDEO_STOPPED");
    assert!(desk.on("video_enabled"));
    desk.front.look(true, None, now);
    assert_eq!(desk.told(), ["START_VIDEO"]);
}

#[test]
fn a_shared_display_shows_what_it_streams_with() {
    let mut desk = Desk::new("shared");
    let own = |front: &mut FrontController, crf| {
        let settings = &mut front.ui.state.settings;
        settings.set_client_override("video_crf", json!(crf), true);
    };
    own(&mut desk.front, 20);
    desk.hear(
        r#"{"type":"display_settings","displayId":"primary","settings":{"video_crf":33,"framerate":30.0,"encoder":null}}"#,
    );
    assert!((desk.front.ui.state.number("video_crf") - 33.0).abs() < f64::EPSILON);
    assert!((desk.front.ui.state.number("framerate") - 30.0).abs() < f64::EPSILON);
    let kept = desk.front.ui.state.settings.client_override("video_crf");
    assert_eq!(kept, Some(&json!(20)));
    desk.hear(r#"{"type":"display_settings","displayId":"display2","settings":{"video_crf":40}}"#);
    assert!((desk.front.ui.state.number("video_crf") - 33.0).abs() < f64::EPSILON);
    own(&mut desk.front, 25);
    assert!((desk.front.ui.state.number("video_crf") - 25.0).abs() < f64::EPSILON);
}

#[test]
fn a_display_is_told_of_and_no_switch_of_this_devices() {
    let mut desk = Desk::new("not-of-a-display");
    desk.front.turn_microphone(true);
    desk.front.poll_session_events();
    let mut said = json!({"microphone_enabled": false, "webcam_enabled": true, "clipboard_send": false,
        "video_crf": 33});
    for n in 0..1_000 {
        said[format!("key{n}")] = json!(n);
    }
    desk.hear(&json!({"type": "display_settings", "settings": said}).to_string());
    desk.front.poll_session_events();
    assert!(desk.on("microphone_enabled"), "it is open");
    assert!(!desk.on("webcam_enabled") && desk.on("clipboard_send"));
    let settings = &desk.front.ui.state.settings;
    assert_eq!(settings.held("video_crf"), Some(&json!(33)));
    assert!(settings.held("key7").is_none(), "nor is it kept");
}

#[test]
fn a_microphone_that_is_open_shows_and_can_be_closed() {
    for (said, open) in [
        (
            json!({"microphone_enabled": {"value": true, "locked": true}}),
            true,
        ),
        (
            json!({"microphone_enabled": {"value": false, "locked": true}}),
            false,
        ),
        (
            json!({"microphone_enabled": {"value": false, "allowed": [false]}}),
            false,
        ),
        (json!({"enable_mic": {"value": false}}), false),
        (json!({"microphone_enabled": {"value": false}}), true),
        (json!({"ui_show_core_buttons": {"value": false}}), true),
    ] {
        let mut desk = Desk::new("open-microphone");
        desk.front.turn_microphone(true);
        desk.microphone();
        let Value::Object(settings) = said.clone() else {
            panic!("settings");
        };
        let settings = SessionUpdate::ServerSettings(settings.into());
        desk.front.apply_session_update(settings);
        desk.front.poll_session_events();
        let turned = desk.microphone();
        assert_eq!(turned, if open { vec![] } else { vec![false] }, "{said}");
        assert_eq!(desk.on("microphone_enabled"), open, "{said}");
        let buttons = selkies_ui::panels::quick::streams(&desk.front.ui.state);
        let button = buttons.iter().find(|node| node.id == "stream:microphone");
        let usable = button.is_some_and(|button| !button.disabled);
        assert!(usable || !open, "{said}");
    }
    // Who only looks on may speak where the server lets them, and has the button while they do.
    let mut desk = Desk::new("viewers-microphone");
    let buttons = |desk: &Desk| {
        let nodes = selkies_ui::panels::quick::streams(&desk.front.ui.state);
        nodes.into_iter().map(|node| node.id).collect::<Vec<_>>()
    };
    let viewer = SessionUpdate::RoleChanged(SessionRole::Viewer);
    desk.front.apply_session_update(viewer);
    assert!(buttons(&desk).is_empty());
    desk.front.turn_microphone(true);
    desk.front.poll_session_events();
    assert_eq!(buttons(&desk), ["stream:microphone"]);
    // One that nobody turned on is off, whatever the server begins with.
    let mut desk = Desk::new("closed-microphone");
    let settings = json!({"microphone_enabled": {"value": true}});
    let settings = settings.as_object().expect("settings").clone();
    desk.front
        .apply_session_update(SessionUpdate::ServerSettings(settings.into()));
    desk.front.poll_session_events();
    assert!(!desk.on("microphone_enabled") && desk.microphone().is_empty());
}

#[test]
fn a_servers_last_words_are_said_as_its_own() {
    let mut desk = Desk::new("last-words");
    let words = "Your password has expired".to_owned();
    desk.front
        .apply_session_update(SessionUpdate::Notice(words));
    let toast = desk.front.ui.state.toasts.last().expect("a notice");
    assert!(toast.message.contains("host.example"), "{}", toast.message);
}

#[test]
fn the_figures_are_asked_for_while_they_show() {
    let mut desk = Desk::new("figures");
    desk.front.ask_figures();
    assert!(desk.told().is_empty());
    desk.front.ui.state.stats_overlay.mode = StatsOverlayMode::CompactStrip;
    desk.front.ask_figures();
    desk.front.ask_figures();
    assert_eq!(desk.told(), ["_stats,1"]);
    desk.hear(
        r#"{"type":"stream_stats","displayId":"primary","stats":{"cpu_percent":12.5,"mem_total":8000,"mem_used":2000,"encode_ms":3.0,"pipeline_ms":5.0}}"#,
    );
    let figures = desk.front.heard.figures;
    let near = |a: f32, b: f32| (a - b).abs() < 0.01;
    assert!(near(figures.cpu_pct, 12.5) && near(figures.mem_pct, 25.0));
    assert!(near(figures.encode_ms, 3.0) && near(figures.capture_ms, 2.0));
    assert!(near(figures.gpu_pct, 0.0));
    // The next connection knows of no question.
    desk.front.met_anew();
    desk.front.ask_figures();
    assert_eq!(desk.told(), ["_stats,1"]);
    desk.front.ui.state.stats_overlay.mode = StatsOverlayMode::Off;
    desk.front.ask_figures();
    assert_eq!(desk.told(), ["_stats,0"]);
    // The open interface says how long the line is, on whichever page it opens.
    desk.front.ui.state.dashboard_open = true;
    desk.front.ask_figures();
    assert_eq!(desk.told(), ["_stats,1"]);
}

#[test]
fn a_server_gets_the_microphone_from_its_user_alone() {
    let mut desk = Desk::new("demand");
    desk.hear("CAPTURE_DEMAND microphone 0");
    assert_eq!(desk.offers(), 0);
    desk.hear("CAPTURE_DEMAND microphone 1");
    desk.hear("CAPTURE_DEMAND microphone 0");
    desk.hear("CAPTURE_DEMAND microphone 1");
    assert_eq!(desk.offers(), 1, "asked once");
    assert!(desk.microphone().is_empty() && !desk.on("microphone_enabled"));

    let yes = UiCommand::SetSetting {
        key: DEMAND.to_owned(),
        value: json!(true),
    };
    desk.front.execute_ui_command(yes.clone());
    assert!(desk.on("microphone_enabled"));
    desk.hear("CAPTURE_DEMAND microphone 0");
    assert!(!desk.on("microphone_enabled"));
    desk.hear("CAPTURE_DEMAND microphone 1");
    assert_eq!(desk.microphone(), [true, false, true]);

    // The switch is the user's word against it.
    desk.front.execute_ui_command(UiCommand::ToggleStream {
        kind: StreamKind::Microphone,
        enabled: false,
    });
    desk.hear("CAPTURE_DEMAND microphone 1");
    assert_eq!(desk.microphone(), [false]);
    // An old question answers for no session that did not ask.
    desk.front.heard = Heard::default();
    desk.front.execute_ui_command(yes);
    assert!(desk.microphone().is_empty());
    assert!(desk.front.vault.prefs.picks.is_empty());
}

#[test]
fn the_decoder_stands_beside_the_encoder() {
    use selkies_client_core::decode::DecoderBackend;
    let mut desk = Desk::new("decoder");
    desk.hear(r#"{"type":"stream_info","info":{"encoder":"NVENC","hardware":true}}"#);
    desk.front.note_decoder(DecoderBackend::HardwareNvdec);
    let shown = &desk.front.ui.state.stream_info;
    assert_eq!(shown.encoder_name, "NVENC");
    assert!(shown.decoder_name == "NVDEC" && shown.hardware_decode);
    // A decoder that gave up hands over to another one.
    desk.front.note_decoder(DecoderBackend::SoftwareOpenH264);
    let shown = &desk.front.ui.state.stream_info;
    assert!(shown.decoder_name == "OpenH264" && !shown.hardware_decode);
}

#[test]
fn a_machine_whose_screen_is_away_is_said_until_it_is_back() {
    let mut desk = Desk::new("machine");
    let says = |desk: &mut Desk, trouble: Option<&str>| {
        let mut said = serde_json::Map::new();
        if let Some(trouble) = trouble {
            said.insert("machine_trouble".to_owned(), json!({"value": trouble}));
        }
        desk.front
            .apply_session_update(SessionUpdate::ServerSettings(said.into()));
        let toasts = &desk.front.ui.state.toasts;
        toasts
            .iter()
            .map(|toast| toast.offer.is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(says(&mut desk, Some("away")), [false], "it is asked anyway");
    assert_eq!(says(&mut desk, Some("login")), [true], "one, and a button");
    desk.told();
    desk.front.execute_ui_command(UiCommand::SetSetting {
        key: MACHINE_AGAIN.to_owned(),
        value: json!(true),
    });
    assert_eq!(desk.told(), ["vnc"]);
    assert!(desk.front.vault.prefs.picks.is_empty());
    assert!(says(&mut desk, None).is_empty());
    // A viewer sees why, and has nothing to press.
    desk.front.ui.state.snapshot.role = SessionRole::Viewer;
    assert_eq!(says(&mut desk, Some("refused")), [false]);
    let lost = SessionUpdate::ConnectionChanged(ConnectionStatus::Reconnecting);
    desk.front.apply_session_update(lost);
    let toasts = &desk.front.ui.state.toasts;
    assert!(toasts.iter().all(|toast| toast.about == "lost"));
}

#[test]
fn a_machine_without_an_agent_is_told_of_once_in_the_users_language() {
    let mut desk = Desk::new("no-agent");
    desk.front.ui.state.locale = Locale::De;
    let german = Translator::new(Locale::De).t(NO_AGENT);
    for _ in 0..2 {
        desk.hear(r#"system,{"action":"machine_no_agent"}"#);
    }
    let toasts = &desk.front.ui.state.toasts;
    assert_eq!(toasts.len(), 1, "however often one copies");
    assert_eq!(toasts[0].message, german);

    let english = Translator::new(Locale::En).t(NO_AGENT);
    let refusal = json!({"status": "error", "message": english});
    let refusal = format!("HTTP 503 for /api/upload: {refusal}");
    assert_eq!(desk.front.in_words(&refusal).0, german);
    assert_eq!(
        desk.front.in_words("the disk is full").0,
        "the disk is full"
    );
}

/// The workspace's server asks for a certificate to be trusted while a session goes on.
#[test]
fn a_question_of_the_workspace_leaves_the_session_and_its_microphone_as_they_are() {
    let asks = |desk: &mut Desk| {
        let certificate = UntrustedCertificate {
            host: "desk.example".to_owned(),
            port: 443,
            fingerprint: format!("sha256:{}", "a".repeat(64)),
            changed: true,
        };
        let waits = Waiting::SealSkinWorkspace;
        let question = CertificateQuestion { certificate, waits };
        let update = SealSkinUpdate::UntrustedCertificate(question);
        desk.front.apply_sealskin_update(update);
        desk.front.poll_session_events();
        desk.front.certificate_question.is_some()
    };
    for trusts in [false, true] {
        let mut desk = Desk::new("asked-behind");
        desk.front.turn_microphone(true);
        assert!(!asks(&mut desk), "nobody is in the hub to ask");
        assert_eq!(desk.front.mode, FrontMode::Streaming, "with its badges");

        desk.front.return_to_hub();
        assert!(asks(&mut desk));
        if trusts {
            desk.front.trust_certificate();
        } else {
            desk.front.refuse_certificate();
        }
        desk.front.poll_session_events();
        desk.front.ui.rebuild();
        assert_eq!(desk.front.mode, FrontMode::Hub);
        assert!(desk.front.session.is_some() && desk.front.has_microphone());
        for id in ["hub:microphone", "hub:resume"] {
            assert!(desk.front.ui.scene().find(id).is_some(), "{id}, {trusts}");
        }
    }
}
