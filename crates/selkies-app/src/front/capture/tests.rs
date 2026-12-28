/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use selkies_client_core::{AuthConfig, ClientConfig, ClientCoreError, TransportChoice};
use selkies_ui::contract::ClientCapabilities;
use selkies_ui::input::ViewportPreset;
use serde_json::json;

use super::super::ActiveSession;
use super::*;
use crate::camera::CameraError;
use crate::camera::uplink::tests::Painted;
use crate::failure::Unopened;
use crate::vault::ClientVault;

#[test]
fn the_transport_says_what_there_is_room_for() {
    assert_eq!(word("WEBCAM_BITRATE 700000"), Some(Word::Room(700_000)));
    assert_eq!(word("WEBCAM_BITRATE 0"), Some(Word::Room(LEAST)));
    assert_eq!(word("WEBCAM_BITRATE -1"), None);
}

#[test]
fn a_demand_is_a_question_until_its_user_answers() {
    let mut switch = Switch::default();
    assert!(switch.demanded(true), "asked");
    assert!(!switch.on);
    assert!(!switch.demanded(true), "asked once");
    switch.answered(true);
    assert!(switch.on && !switch.by_hand);
    // From here on the server's word is followed.
    assert!(!switch.demanded(false) && !switch.on);
    assert!(!switch.demanded(true) && switch.on);
}

#[test]
fn a_no_is_for_the_session_and_leaves_its_user_the_switch() {
    let mut switch = Switch::default();
    let _ = switch.demanded(true);
    switch.answered(false);
    for wanted in [false, true, true] {
        assert!(!switch.demanded(wanted) && !switch.on, "not asked again");
    }
    assert!(switch.turned(true) && switch.on);
    assert!(!switch.demanded(false) && switch.on);
}

#[test]
fn an_answer_to_no_question_does_nothing() {
    for yes in [true, false] {
        let mut switch = Switch::default();
        switch.answered(yes);
        assert_eq!(switch, Switch::default());
        let _ = switch.demanded(true);
        let _ = switch.demanded(false);
        switch.answered(yes);
        assert_eq!(switch, Switch::default(), "the need is over");
    }
}

#[test]
fn a_device_its_user_turned_is_theirs() {
    let mut switch = Switch::default();
    assert!(switch.turned(true));
    assert!(!switch.demanded(false) && switch.on);
    assert!(switch.turned(false));
    assert!(!switch.demanded(true) && !switch.on, "not even asked");

    // Turned on beside a question it is no yes to that.
    let mut switch = Switch::default();
    let _ = switch.demanded(true);
    assert!(switch.turned(true));
    switch.answered(true);
    assert!(switch.by_hand && !switch.allowed && switch.on);
    assert!(!switch.demanded(false) && switch.on);

    let mut switch = Switch::default();
    let _ = switch.demanded(true);
    switch.answered(true);
    assert!(switch.turned(false));
    assert!(!switch.demanded(true) && !switch.on, "turned off for good");
}

#[test]
fn a_refusal_is_not_tried_again_until_its_user_does() {
    let mut switch = Switch::default();
    let _ = switch.demanded(true);
    switch.answered(true);
    switch.failed(true);
    assert!(!switch.demanded(false) && !switch.demanded(true) && !switch.on);
    assert!(switch.turned(true) && switch.on);

    // A camera that was in use may be free by the next demand.
    let mut switch = Switch::default();
    let _ = switch.demanded(true);
    switch.answered(true);
    switch.failed(false);
    assert!(!switch.on && !switch.demanded(true) && switch.on);
}

#[test]
fn a_device_the_server_takes_nothing_of_stays_off() {
    let mut switch = Switch::default();
    assert!(switch.turned(true));
    switch.disable();
    assert!(!switch.on && !switch.demanded(true) && !switch.turned(true) && !switch.on);
}

/// A session without a server: a camera of the test's own, and its frames.
struct Stage {
    front: FrontController,
    cameras: Arc<Painted>,
    frames: std_mpsc::Receiver<(u8, u8)>,
    folder: std::path::PathBuf,
    _ends: (
        mpsc::Receiver<super::super::SessionCommand>,
        mpsc::Receiver<Bytes>,
    ),
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

impl Stage {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("selkies-app-capture-{}-{number}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let vault = ClientVault::open(&folder).expect("a vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let capabilities = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, capabilities).expect("a front");
        let cameras = Arc::new(Painted::default());
        front.capture = Capture::of(Arc::clone(&cameras) as _);

        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (mic_tx, mic_rx) = mpsc::channel(4);
        let (update_tx, update_rx) = super::super::tells::channel(16, &Arc::default());
        front.session = Some(ActiveSession {
            config: ClientConfig::new("http://localhost"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        let (tx, frames) = std_mpsc::channel();
        front.capture.sends = Some(Arc::new(move |codec, flags, _| {
            let _ = tx.send((codec, flags));
        }));
        front.capture.connected = true;
        front.mode = FrontMode::Streaming;
        Self {
            front,
            cameras,
            frames,
            folder,
            _ends: (cmd_rx, mic_rx),
        }
    }

    fn flip(&mut self, on: bool) {
        let (key, value) = ("webcam_enabled".to_owned(), json!(on));
        self.front
            .execute_ui_command(UiCommand::SetSetting { key, value });
    }

    fn says(&mut self, text: &str) {
        let _ = self
            .front
            .apply_session_update(SessionUpdate::ControlText(text.to_owned().into()));
        self.front.poll_session_events();
    }

    fn hears(&mut self, update: SessionUpdate) {
        let _ = self.front.apply_session_update(update);
        self.front.poll_session_events();
    }

    fn settings(&mut self, settings: Value) {
        let Value::Object(settings) = settings else {
            panic!("settings: {settings}");
        };
        self.hears(SessionUpdate::ServerSettings(settings.into()));
    }

    /// Whether the question for the camera is shown.
    fn asks(&self) -> bool {
        self.front.ui.state.toasts.iter().any(asks)
    }

    /// Presses the button of the question, as the interface does it, or closes its notice.
    fn answer(&mut self, yes: bool) {
        let toasts = &mut self.front.ui.state.toasts;
        let at = toasts.iter().position(asks).expect("the question");
        let (_, command) = toasts.remove(at).offer.expect("a button");
        if yes {
            self.front.execute_ui_command(command);
        } else {
            self.front.poll_session_events();
        }
    }

    /// Whether the switch the interface shows is on.
    fn shown(&self) -> bool {
        self.front.ui.state.on("webcam_enabled")
    }

    fn toasts(&self) -> Vec<String> {
        let toasts = self.front.ui.state.toasts.iter();
        toasts.map(|toast| toast.message.clone()).collect()
    }

    /// Waits until the camera is open or closed, as the program's loop goes on.
    fn camera(&mut self, open: bool) {
        let begun = Instant::now();
        while (self.cameras.open.load(Ordering::SeqCst) == 1) != open {
            assert!(begun.elapsed() < Duration::from_secs(5), "open: {}", !open);
            self.front.poll_session_events();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn frame(&self) -> (u8, u8) {
        let frame = self.frames.recv_timeout(Duration::from_secs(5));
        frame.expect("a frame")
    }

    fn never_opened(&mut self) {
        self.never_opened_again();
        assert_eq!(self.cameras.opened.load(Ordering::SeqCst), 0);
    }

    fn never_opened_again(&mut self) {
        let before = self.cameras.opened.load(Ordering::SeqCst);
        for _ in 0..20 {
            self.front.poll_session_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(self.cameras.opened.load(Ordering::SeqCst), before);
    }
}

#[test]
fn the_camera_is_off_until_asked_for_and_closed_when_turned_off() {
    let mut stage = Stage::new();
    // That the server would take a camera turns none on.
    let settings = json!({"webcam_enabled": {"value": true}, "webcam_max_bitrate": {"value": 900}});
    let settings = settings.as_object().expect("a map").clone();
    let _ = stage
        .front
        .apply_session_update(SessionUpdate::ServerSettings(settings.into()));
    stage.never_opened();
    assert!(!stage.shown());
    assert_eq!(stage.front.capture.bitrate, 900_000);

    stage.flip(true);
    stage.camera(true);
    assert!(stage.shown());
    assert_eq!(stage.frame(), (1, 1));
    stage.flip(false);
    stage.camera(false);
    assert!(!stage.shown());
    // It is not kept for the next start of the program.
    assert!(!stage.front.vault.prefs.picks.contains_key("webcam_enabled"));
}

#[test]
fn the_camera_is_closed_in_the_hub_and_comes_back_with_the_session() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.front.return_to_hub();
    stage.camera(false);
    stage.front.resume_active_session();
    stage.camera(true);
    stage.front.disconnect();
    stage.camera(false);
    assert!(
        !stage.front.capture.webcam.on,
        "the next session begins without"
    );
}

#[test]
fn a_connection_that_is_found_again_brings_nobody_back_from_the_hub() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.front.return_to_hub();
    stage.camera(false);
    for status in [ConnectionStatus::Reconnecting, ConnectionStatus::Connected] {
        stage.hears(SessionUpdate::ConnectionChanged(status));
    }
    assert_eq!(stage.front.mode, FrontMode::Hub);
    stage.never_opened_again();
    stage.front.resume_active_session();
    stage.camera(true);
}

#[test]
fn the_camera_stays_open_while_the_connection_is_found_again() {
    let mut stage = Stage::new();
    stage.flip(true);
    assert_eq!(stage.frame(), (1, 1));
    let changed = SessionUpdate::ConnectionChanged;
    let _ = stage
        .front
        .apply_session_update(changed(ConnectionStatus::Reconnecting));
    stage.front.poll_session_events();
    // One may have been on its way.
    std::thread::sleep(Duration::from_millis(100));
    while stage.frames.try_recv().is_ok() {}
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        stage.frames.try_recv().is_err(),
        "nothing is sent meanwhile"
    );
    let _ = stage
        .front
        .apply_session_update(changed(ConnectionStatus::Connected));
    stage.front.poll_session_events();
    assert_eq!(stage.frame(), (1, 1), "it goes on with a key frame");
    assert_eq!(stage.cameras.opened.load(Ordering::SeqCst), 1);
    let _ = stage
        .front
        .apply_session_update(changed(ConnectionStatus::Failed));
    stage.camera(false);
}

/// The interface hears of a choice, or of a silence that ended, over the connection it had, whose
/// way goes on being known.
#[test]
fn what_there_is_room_for_holds_until_another_connection_says_otherwise() {
    let mut stage = Stage::new();
    stage.says("WEBCAM_BITRATE 2100000");
    let in_use = InUse {
        wire: Wire::WebSocket,
        mode: "webtransport".to_owned(),
        choice: TransportChoice::Automatic,
        reason: Some("network".to_owned()),
    };
    stage.hears(SessionUpdate::InUse(in_use));
    for status in [ConnectionStatus::Reconnecting, ConnectionStatus::Connected] {
        stage.hears(SessionUpdate::ConnectionChanged(status));
    }
    assert_eq!(stage.front.capture.room, 2_100_000);
    stage.says("WEBCAM_BITRATE 800000");
    assert_eq!(stage.front.capture.room, 800_000);
}

#[test]
fn the_session_may_ask_for_the_camera_once_its_user_agrees() {
    let mut stage = Stage::new();
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.never_opened();
    assert!(!stage.shown());
    assert!(stage.asks());
    stage.answer(true);
    stage.camera(true);
    stage.says("CAPTURE_DEMAND webcam 0");
    stage.camera(false);
    assert!(!stage.shown());
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.camera(true);
    assert!(stage.shown());
    stage.says("WEBCAM_DISABLED");
    stage.camera(false);
    assert!(!stage.shown());
    stage.flip(true);
    assert!(!stage.shown(), "the server takes none");
}

#[test]
fn a_question_ends_with_its_notice() {
    // A need that ends takes the notice along, and so does the switch.
    let mut stage = Stage::new();
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.says("CAPTURE_DEMAND webcam 0");
    assert!(!stage.asks());
    stage.says("CAPTURE_DEMAND webcam 1");
    assert!(stage.asks(), "asked anew");
    stage.flip(true);
    assert!(!stage.asks());
    stage.camera(true);
    stage.says("CAPTURE_DEMAND webcam 0");
    assert!(stage.shown(), "by hand, and theirs");

    // One that passes, or that other notices push out, is a no.
    let passes: [fn(&mut Stage); 2] = [
        |stage| stage.front.ui.state.tick_toasts(60_000, u64::MAX),
        |stage| {
            for nth in 0..4 {
                stage.hears(SessionUpdate::Notice(format!("{nth}")));
            }
        },
    ];
    for pass in passes {
        let mut stage = Stage::new();
        stage.says("CAPTURE_DEMAND webcam 1");
        pass(&mut stage);
        stage.front.poll_session_events();
        stage.says("CAPTURE_DEMAND webcam 0");
        stage.says("CAPTURE_DEMAND webcam 1");
        assert!(!stage.asks());
        stage.never_opened();
    }
}

#[test]
fn there_is_no_camera_in_seamless_mode() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.front.seamless.wanted = true;
    stage.camera(false);
    assert!(!stage.shown() && !stage.toasts().is_empty());
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.flip(true);
    stage.never_opened_again();
    assert!(!stage.shown() && !stage.asks());
}

#[test]
fn a_no_is_not_asked_about_again_in_the_session() {
    let mut stage = Stage::new();
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.answer(false);
    assert!(!stage.asks());
    stage.says("CAPTURE_DEMAND webcam 0");
    stage.says("CAPTURE_DEMAND webcam 1");
    assert!(!stage.asks());
    stage.never_opened();
    stage.flip(true);
    stage.camera(true);
    stage.front.disconnect();
    stage.camera(false);
    assert_eq!(stage.front.capture.webcam, Switch::default());
}

#[test]
fn each_opening_is_told_with_the_cameras_name() {
    let mut stage = Stage::new();
    let told = |stage: &mut Stage| {
        stage.camera(true);
        let begun = Instant::now();
        while stage.toasts() != ["The session has your camera now: Painted"] {
            assert!(
                begun.elapsed() < Duration::from_secs(5),
                "{:?}",
                stage.toasts()
            );
            stage.front.poll_session_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        stage.front.ui.state.toasts.clear();
    };
    stage.says("CAPTURE_DEMAND webcam 1");
    stage.answer(true);
    told(&mut stage);
    for _ in 0..2 {
        stage.says("CAPTURE_DEMAND webcam 0");
        stage.camera(false);
        stage.says("CAPTURE_DEMAND webcam 1");
        told(&mut stage);
    }
    stage.front.return_to_hub();
    stage.camera(false);
    stage.front.resume_active_session();
    told(&mut stage);
}

#[test]
fn what_its_user_allowed_ends_with_the_session() {
    let ends: [fn(&mut Stage); 4] = [
        |stage| stage.front.disconnect(),
        |stage| stage.hears(SessionUpdate::ConnectionChanged(ConnectionStatus::Failed)),
        |stage| {
            let failure = ClientCoreError::Transport("gone".to_owned());
            let failure = Unopened::new(&failure, "host.example", &AuthConfig::None);
            stage.hears(SessionUpdate::ConnectionFailed(failure));
        },
        |stage| {
            stage
                .front
                .connect_direct(ClientConfig::new("http://127.0.0.1:9"))
        },
    ];
    for end in ends {
        let mut stage = Stage::new();
        stage.says("CAPTURE_DEMAND webcam 1");
        stage.answer(true);
        stage.camera(true);
        assert!(stage.front.capture.webcam.allowed);
        end(&mut stage);
        assert_eq!(stage.front.capture.webcam, Switch::default());
        stage.camera(false);
        assert!(!stage.shown());
        stage.front.mode = FrontMode::Streaming;
        stage.says("CAPTURE_DEMAND webcam 1");
        stage.never_opened_again();
    }
}

#[test]
fn a_lock_that_comes_later_closes_the_device() {
    let locks = [
        json!({"value": false, "locked": true}),
        json!({"value": false, "allowed": [false]}),
    ];
    for (nth, lock) in locks.into_iter().enumerate() {
        let mut stage = Stage::new();
        stage.settings(json!({"webcam_enabled": {"value": true}}));
        stage.flip(true);
        stage.camera(true);
        stage.settings(json!({ "webcam_enabled": lock }));
        assert!(stage.front.capture.uplink.is_none(), "{nth}: at once");
        stage.camera(false);
        assert!(!stage.shown());
        let said = stage.toasts();
        assert!(said.last().expect("a word").contains("takes no camera"));
        stage.flip(true);
        stage.says("CAPTURE_DEMAND webcam 1");
        stage.never_opened_again();
        assert!(!stage.shown() && !stage.asks());
        // Allowed again it stays off until its user turns it on.
        stage.settings(json!({"webcam_enabled": {"value": true}}));
        stage.never_opened_again();
        stage.flip(true);
        stage.camera(true);
    }
}

#[test]
fn no_setting_of_the_servers_turns_a_device_on_or_hides_that_it_is() {
    for said in [
        json!({"value": true, "locked": true}),
        json!({"value": true, "allowed": [true]}),
        json!({"value": true, "overridden": true}),
    ] {
        let mut stage = Stage::new();
        stage.settings(json!({ "webcam_enabled": said }));
        stage.never_opened();
        let shown = |stage: &Stage| {
            let state = &stage.front.ui.state;
            let switch = state.settings.server_setting("webcam_enabled");
            assert!(
                switch.is_some_and(|switch| switch.is_renderable()),
                "{said}"
            );
            state.on("webcam_enabled")
        };
        assert!(!shown(&stage) && !stage.front.has_camera(), "{said}");
        stage.flip(true);
        stage.camera(true);
        assert!(shown(&stage), "{said}");
        // The window's bar has it whatever the server says of what is shown.
        let hidden = json!({"value": false, "locked": true});
        stage.settings(json!({"webcam_enabled": said, "ui_sidebar_show_webcam": hidden}));
        assert!(stage.front.has_camera());
        stage.front.turn_camera(false);
        stage.camera(false);
        assert!(!shown(&stage));
        stage.says("CAPTURE_DEMAND webcam 1");
        stage.never_opened_again();
    }
}

#[test]
fn a_session_that_starts_with_the_camera_asks_for_it_where_it_is_allowed() {
    let start = json!({"value": true});
    let mut stage = Stage::new();
    stage.settings(json!({"webcam_on_start": start}));
    assert!(stage.asks());
    let mut stage = Stage::new();
    let lock = json!({"value": false, "locked": true});
    stage.settings(json!({"webcam_on_start": start, "webcam_enabled": lock}));
    assert!(!stage.asks());
}

#[test]
fn one_who_only_watches_from_now_on_sends_no_camera() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.hears(SessionUpdate::RoleChanged(SessionRole::Viewer));
    stage.camera(false);
    assert!(!stage.shown());
}

#[test]
fn a_failure_is_told_and_turns_the_switch_back() {
    for why in [
        CameraError::Missing,
        CameraError::Busy,
        CameraError::Denied("/dev/video0".to_owned()),
    ] {
        let mut stage = Stage::new();
        *stage.cameras.refuses.lock() = Some(why.clone());
        stage.flip(true);
        assert!(stage.shown());
        let begun = Instant::now();
        while stage.shown() {
            assert!(begun.elapsed() < Duration::from_secs(5), "{why}");
            stage.front.poll_session_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stage.toasts()[0].ends_with(&why.to_string()));
        // Free again, it can be turned on again.
        *stage.cameras.refuses.lock() = None;
        stage.flip(true);
        stage.camera(true);
    }
}

#[test]
fn a_viewer_sends_no_camera() {
    let mut stage = Stage::new();
    stage.front.ui.state.snapshot.role = SessionRole::Viewer;
    stage.flip(true);
    stage.never_opened();
    assert!(!stage.shown() && !stage.toasts().is_empty());
}

#[test]
fn the_camera_is_opened_anew_for_its_jpeg_alone() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.settings(json!({"webcam_max_bitrate": {"value": 500}}));
    stage.never_opened_again();
    assert!(stage.front.capture.uplink.is_some(), "the encoder follows");
    let (key, value) = ("webcam_encoder".to_owned(), json!("mjpeg"));
    let settings = &mut stage.front.ui.state.settings;
    settings.set_client_override(key.as_str(), value.clone(), true);
    stage
        .front
        .execute_ui_command(UiCommand::SetSetting { key, value });
    let begun = Instant::now();
    while stage.cameras.opened.load(Ordering::SeqCst) < 2 {
        assert!(begun.elapsed() < Duration::from_secs(5));
        stage.front.poll_session_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    stage.never_opened_again();
}

#[test]
fn a_camera_is_asked_for_the_size_the_servers_has() {
    let mut stage = Stage::new();
    let size = |stage: &Stage| {
        (
            stage.front.capture.wish.width,
            stage.front.capture.wish.height,
        )
    };
    let said =
        |w: Value, h: Value| json!({"webcam_width": {"value": w}, "webcam_height": {"value": h}});
    stage.settings(json!({}));
    assert_eq!(size(&stage), (1280, 720));
    stage.settings(said(json!(640), json!(480)));
    assert_eq!(size(&stage), (640, 480));
    for none in [json!(0), json!(-1), json!("x")] {
        stage.settings(said(none, json!(480)));
        assert_eq!(size(&stage), (1280, 480), "the usual where none is named");
    }
    stage.settings(said(json!(u64::MAX), json!(u32::MAX)));
    assert_eq!(size(&stage), (3840, 3840), "no larger than is sent");

    // One that changes while the camera is open is for the next opening.
    stage.flip(true);
    stage.camera(true);
    for width in [640, 1920, 640, 1280] {
        stage.settings(said(json!(width), json!(480)));
        stage.never_opened_again();
        assert!(stage.front.capture.uplink.is_some());
    }
}

#[test]
fn the_camera_rests_while_the_program_is_put_away() {
    let mut stage = Stage::new();
    stage.flip(true);
    stage.camera(true);
    stage.front.film_while_seen(false);
    stage.camera(false);
    assert!(stage.shown(), "its switch stays on");
    stage.front.film_while_seen(true);
    stage.camera(true);
}

#[test]
fn a_session_that_ends_out_of_sight_leaves_the_camera_resting() {
    let mut stage = Stage::new();
    stage.front.film_while_seen(false);
    stage.front.end_capture();
    assert!(stage.front.capture.put_away);
}
