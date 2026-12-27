/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a user set is there at the next start: every control of every page is used once, the client
//! starts anew, and the pages show the same. The settings are those of a server with a graphics card.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use selkies_client_core::ClientConfig;
use selkies_ui::contract::{ClientCapabilities, ConnectionStatus};
use selkies_ui::input::{UiInput, ViewportPreset};
use selkies_ui::panels::View;
use selkies_ui::tree::{Act, What};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::tests::TempDirGuard;
use super::*;

/// What is the session's alone and off or on again in the next: how the window is, what plays, and what
/// listens and watches, which a user turns on anew each time. What a preset sets is kept, and its mark
/// is not.
const PASSES: [&str; 7] = [
    "mode:fullscreen",
    "mode:seamless",
    "preset:",
    "stream:audio",
    "stream:microphone",
    "stream:video",
    "stream:webcam",
];

/// A control's page and id.
type Place = (usize, String);

/// A session as the client begins one.
struct Desk {
    front: FrontController,
    told: mpsc::Receiver<SessionCommand>,
}

impl Desk {
    fn begun(dir: &Path, settings: &Map<String, Value>) -> Self {
        let vault = ClientVault::open(dir).expect("a vault");
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let native = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, native).expect("a front");
        let (cmd_tx, told) = mpsc::channel(256);
        let (mic_tx, _) = mpsc::channel(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &Arc::default());
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        front.mode = FrontMode::Streaming;
        let state = &mut front.ui.state;
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::OsdCaptured;
        state.dashboard_open = true;
        front.apply_session_update(SessionUpdate::ServerSettings(settings.clone().into()));
        Self { front, told }
    }

    /// Shows a page.
    fn turn_to(&mut self, page: usize) {
        self.front.ui.state.active_tab = page;
        self.front.ui.rebuild();
    }

    /// How each control of each page stands.
    fn stands(&mut self) -> BTreeMap<Place, What> {
        let before = self.front.ui.state.active_tab;
        let mut stands = BTreeMap::new();
        for (page, _) in View::available(&self.front.ui.state) {
            self.turn_to(page);
            for item in self.front.ui.scene().items() {
                let node = &item.node;
                if node.act != Act::None && !node.disabled {
                    stands.insert((page, node.id.clone()), node.what.clone());
                }
            }
        }
        self.turn_to(before);
        stands
    }

    /// Uses a control: a slider goes to another place, and a list to its last entry.
    fn change(&mut self, (page, id): &Place, what: &What) {
        self.turn_to(*page);
        let id = id.clone();
        if let What::Slider { at, .. } = what {
            let at = if *at > 0.5 { 0.3 } else { 0.7 };
            self.front.handle_ui_input(&UiInput::SlideTo { id, at });
            return;
        }
        let ids = |desk: &Self| -> Vec<String> {
            let items = desk.front.ui.scene().items();
            let usable = items.filter(|item| item.node.act != Act::None);
            usable.map(|item| item.node.id.clone()).collect()
        };
        let before: BTreeSet<_> = ids(self).into_iter().collect();
        self.front.handle_ui_input(&UiInput::Use { id });
        if matches!(what, What::Select { .. }) {
            self.front.ui.rebuild();
            let mut entries = ids(self).into_iter().filter(|id| !before.contains(id));
            if let Some(id) = entries.next_back() {
                self.front.handle_ui_input(&UiInput::Use { id });
            }
        }
    }

    /// What the server is told of its settings.
    fn told(&mut self) -> Map<String, Value> {
        let mut told = Map::new();
        while let Ok(command) = self.told.try_recv() {
            if let SessionCommand::SendSettings(settings) = command {
                told.extend(settings);
            }
        }
        told
    }
}

fn settings() -> Map<String, Value> {
    serde_json::from_str(include_str!("kept/settings.json")).expect("settings")
}

#[test]
fn what_a_user_set_is_there_at_the_next_start() {
    let settings = settings();
    let first = TempDirGuard::new("kept-first");
    let all = Desk::begun(&first.0, &settings).stands();
    let (mut tried, mut kept) = (BTreeSet::new(), 0);
    let mut lost = Vec::new();
    for (place, what) in &all {
        // The quick panel is beside every page.
        let holds = !matches!(what, What::Button { .. } | What::Tab { .. });
        let passes = PASSES.iter().any(|id| place.1.starts_with(id));
        if !holds || !tried.insert(&place.1) || passes {
            continue;
        }
        let dir = TempDirGuard::new("kept-one");
        let mut desk = Desk::begun(&dir.0, &settings);
        desk.change(place, what);
        let after = desk.stands().remove(place);
        if after.as_ref() == Some(what) {
            continue;
        }
        drop(desk);
        let again = Desk::begun(&dir.0, &settings).stands().remove(place);
        kept += 1;
        if again != after {
            lost.push(format!(
                "{place:?}: {what:?}, then {after:?}, now {again:?}"
            ));
        }
    }
    assert!(lost.is_empty(), "{}", lost.join("\n"));
    // Some are there only where the machine has the device: one of the CI's has 38.
    assert!(kept > 30, "{kept} of {} were tried", all.len());
}

#[test]
fn files_that_could_not_be_listed_are_once_the_server_is_back() {
    let dir = TempDirGuard::new("kept-files");
    let mut desk = Desk::begun(&dir.0, &settings());
    let mut listed_anew = |failed: bool| {
        let result = if failed {
            Err("the server was not reached".to_owned())
        } else {
            Ok(BrowseResponse::default())
        };
        let path = "docs".to_owned();
        let browsed = SessionUpdate::FilesBrowsed { path, result };
        desk.front.ui.state.files.cwd = "docs".to_owned();
        desk.front.apply_session_update(browsed);
        while desk.told.try_recv().is_ok() {}
        desk.front.met_anew();
        let told = std::iter::from_fn(|| desk.told.try_recv().ok());
        let mut asked = told.filter_map(|command| match command {
            SessionCommand::BrowseFiles(path) => Some(path),
            _ => None,
        });
        asked.next()
    };
    assert_eq!(listed_anew(true).as_deref(), Some("docs"));
    assert_eq!(listed_anew(false), None);
}

#[test]
fn a_still_screens_exact_pixels_are_asked_for_named_or_not() {
    const KEY: &str = "video_lossless_still";
    for named in [true, false] {
        let mut settings = settings();
        if !named {
            settings.remove(KEY);
        }
        let dir = TempDirGuard::new("kept-still");
        let mut desk = Desk::begun(&dir.0, &settings);
        assert!(!desk.told().contains_key(KEY));
        let place = (0, format!("set:{KEY}"));
        desk.change(&place, &What::Switch { on: false });
        assert_eq!(desk.told().get(KEY), Some(&json!(true)), "{named}");
        drop(desk);
        let told = Desk::begun(&dir.0, &settings).told();
        assert_eq!(told.get(KEY), Some(&json!(true)), "{named}, at the next");
    }
}

#[test]
fn the_scale_shown_is_the_windows_until_one_is_picked() {
    let dir = TempDirGuard::new("kept-scale");
    let mut desk = Desk::begun(&dir.0, &settings());
    let shown = |desk: &Desk| desk.front.ui.state.number("scaling_dpi");
    assert!((shown(&desk) - 96.0).abs() < 0.5);
    desk.front.on_window_resized((1920, 1080), 2.0);
    assert!((shown(&desk) - 192.0).abs() < 0.5);
    desk.front.ui.state.set("scaling_dpi", json!(120));
    desk.front.on_window_resized((1920, 1080), 1.5);
    assert!((shown(&desk) - 120.0).abs() < 0.5);
}

#[test]
fn controllers_that_were_turned_off_stay_so_and_no_server_is_told() {
    let (settings, dir) = (settings(), TempDirGuard::new("kept-pads"));
    let set = |desk: &mut Desk| {
        let actions = desk.front.drain_window_actions().into_iter();
        let set = actions.filter_map(|action| match action {
            WindowAction::SetGamepadEnabled(enabled) => Some(enabled),
            _ => None,
        });
        set.last()
    };
    let switch = (0, "stream:gamepad".to_owned());
    for (held, on) in [(None, false), (Some(false), true)] {
        let mut desk = Desk::begun(&dir.0, &settings);
        assert_eq!(set(&mut desk), held);
        assert!(!desk.told().contains_key(PADS));
        desk.change(
            &switch,
            &What::Status {
                good: None,
                goes_on: false,
            },
        );
        assert_eq!(set(&mut desk), Some(on));
        assert!(!desk.told().contains_key(PADS));
    }
    let mut desk = Desk::begun(&dir.0, &settings);
    assert_eq!(set(&mut desk), None, "on, as a program begins");
}
