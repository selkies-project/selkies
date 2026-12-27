/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The MIDI devices of this machine in the session: off for each server until its user turns them on
//! there, which is kept, as the page keeps it in the browser.
//!
//! What the server has the setting begin as does not count: a browser asks its user first, and here it
//! is the switch that asks.

use std::sync::Arc;

use selkies_client_core::transport::NativeTransport as _;
use selkies_ui::contract::{ConnectionStatus, SessionRole};
use selkies_ui::state::{PageTool, ToastLevel};
use tokio::sync::mpsc;

use super::{FrontController, FrontMode, SessionUpdate};
use crate::consent;
use crate::midi_io::{self, Listed, Machine, Midi, Say, State};

/// The tool that turns the devices on and off, and what the ones that leave one out begin with.
pub(super) const SWITCH: &str = "midi";
pub(super) const DEVICE: &str = "midi:";

#[cfg(test)]
type Machines = Box<dyn Fn() -> Option<Box<dyn Machine>>>;

/// What the session has of them.
#[derive(Default)]
pub(super) struct Devices {
    /// Whether the user has them on in this session.
    on: bool,
    /// Whether that was asked of what is kept.
    known: bool,
    midi: Option<Midi>,
    /// What the thread sends through.
    say: Option<Say>,
    connected: bool,
    /// The system's MIDI in place of the real one.
    #[cfg(test)]
    machine: Option<Machines>,
}

impl Devices {
    fn machine(&self) -> Option<Box<dyn Machine>> {
        #[cfg(test)]
        if let Some(machine) = &self.machine {
            return machine();
        }
        midi_io::machine()
    }
}

impl FrontController {
    /// Whether this session takes the devices of its user, who is not one that looks on.
    fn takes_midi(&self) -> bool {
        let state = &self.ui.state;
        midi_io::HERE
            && self.session.is_some()
            && state.snapshot.role != SessionRole::Viewer
            // A server that does not know of them says nothing.
            && state.settings.server_setting("midi_enabled").is_some()
            && consent::MIDI.allowed(&state.settings)
    }

    /// The switch, and one more for each device while it is on.
    pub(super) fn midi_tools(&self) -> Vec<PageTool> {
        let state = &self.ui.state;
        if !self.takes_midi() || !(state.renderable().core_buttons || self.midi.on) {
            return Vec::new();
        }
        let tool = |card: &str, id: String, name: String, on| PageTool {
            card: card.to_owned(),
            id,
            name,
            on: Some(on),
            own: false,
        };
        let name = state.translator().t("topMenu.midi").to_owned();
        let mut out = vec![tool("streams", SWITCH.to_owned(), name, self.midi.on)];
        let listed = self.midi.midi.iter().flat_map(Midi::listed);
        for Listed { name, state } in listed {
            let id = format!("{DEVICE}{name}");
            // Two devices of one kind have one name, and one switch.
            if !out.iter().any(|tool| tool.id == id) {
                out.push(tool("midi", id, name, state == State::Played));
            }
        }
        out
    }

    /// Turns the devices on or off by the user's hand, for this server from now on.
    pub(super) fn turn_midi(&mut self) {
        if !self.takes_midi() {
            return;
        }
        let on = !self.midi.on;
        self.midi.on = on;
        if let Some(server) = self.server()
            && let Err(error) = self.vault.play_midi_to(server, on)
        {
            log::warn!(target: "midi", "the choice is not kept: {error}");
        }
        self.tend_midi();
    }

    /// Leaves a device out, or takes it again.
    pub(super) fn turn_midi_device(&mut self, name: &str) {
        let Some(midi) = &self.midi.midi else {
            return;
        };
        let busy = |one: &Listed| one.name == name && one.state == State::Busy;
        if midi.listed().iter().any(busy) {
            self.notice(ToastLevel::Warn, "client.midiBusy", name);
            return;
        }
        let left_out = &mut self.vault.prefs.midi_left_out;
        if !left_out.remove(name) {
            left_out.insert(name.to_owned());
        }
        midi.leave_out(left_out.clone());
        if let Err(error) = self.vault.save_prefs() {
            log::warn!(target: "midi", "the choice is not kept: {error}");
        }
    }

    /// The session has nowhere to publish an input. The next one is asked again, as it can be without a
    /// daemon for a time only.
    pub(super) fn midi_unavailable(&mut self) {
        if std::mem::take(&mut self.midi.on) {
            self.notice(ToastLevel::Warn, "client.midiNowhere", "");
        }
        self.tend_midi();
    }

    /// Reads what an update of the session means for the devices.
    pub(super) fn midi_hears(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::Carried(carrier) => {
                let carrier = Arc::clone(&carrier.0);
                let (verbs, mut waiting) = mpsc::unbounded_channel::<String>();
                self.runtime.spawn(async move {
                    while let Some(verb) = waiting.recv().await {
                        // What a lost connection did not take is over: the server lets go of the keys.
                        let _ = carrier.send_control(verb).await;
                    }
                });
                self.midi.say = Some(Arc::new(move |verb| {
                    let _ = verbs.send(verb);
                }));
                self.midi.connected = true;
            }
            SessionUpdate::ConnectionChanged(status) => {
                self.midi.connected = *status == ConnectionStatus::Connected;
                match &self.midi.midi {
                    Some(midi) if self.midi.connected => midi.taken(),
                    Some(midi) => midi.lost(),
                    None => {}
                }
            }
            // Its word that this client may drive the session, and what it said before may not have been
            // taken.
            SessionUpdate::ServerSettings(_) | SessionUpdate::RoleChanged(_) => {
                if let Some(midi) = self.midi.midi.as_ref().filter(|_| self.midi.connected) {
                    midi.taken();
                }
            }
            _ => {}
        }
    }

    /// Forgets the devices of a session that is over, and closes them.
    pub(super) fn end_midi(&mut self) {
        self.midi.midi = None;
        self.midi.say = None;
        self.midi.on = false;
        self.midi.known = false;
        self.midi.connected = false;
    }

    /// Takes the devices or gives them back, as the switch and the server say.
    pub(super) fn tend_midi(&mut self) {
        if self.session.is_none() {
            if self.midi.known || self.midi.say.is_some() {
                self.end_midi();
            }
            return;
        }
        if !self.midi.known {
            self.midi.known = true;
            let kept = &self.vault.prefs.plays_midi_to;
            self.midi.on = self.server().is_some_and(|server| kept.contains(&server));
        }
        let wanted = self.midi.on && self.mode == FrontMode::Streaming && self.takes_midi();
        if !wanted {
            self.midi.midi = None;
            return;
        }
        if self.midi.midi.is_some() {
            return;
        }
        let Some(say) = self.midi.say.clone() else {
            return;
        };
        let painter = Arc::clone(&self.painter);
        let left_out = self.vault.prefs.midi_left_out.clone();
        let begun = self.midi.machine().and_then(|machine| {
            let begun = Midi::begin(machine, left_out, say, move || painter.wake());
            begun
                .inspect_err(|error| log::warn!(target: "midi", "no thread for MIDI: {error}"))
                .ok()
        });
        if let Some(midi) = &begun {
            if self.midi.connected {
                midi.taken();
            }
        } else {
            self.midi.on = false;
            self.notice(ToastLevel::Warn, "client.midiNone", "");
        }
        self.midi.midi = begun;
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use selkies_client_core::ClientConfig;
    use selkies_ui::contract::ClientCapabilities;
    use selkies_ui::input::ViewportPreset;
    use serde_json::{Value, json};

    use super::super::{ActiveSession, SessionCommand, UiCommand, tells};
    use super::*;
    use crate::midi_io::{Heard, Input};
    use crate::vault::ClientVault;

    /// One keyboard that nobody plays.
    struct Keyboard;

    impl Machine for Keyboard {
        fn inputs(&mut self) -> Vec<Input> {
            let (id, name) = ("1".to_owned(), "Keys".to_owned());
            vec![Input { id, name }]
        }

        fn open(&mut self, _: &str, _: Heard) -> Option<Box<dyn Any + Send>> {
            Some(Box::new(()))
        }
    }

    struct Stage {
        front: FrontController,
        said: Arc<Mutex<Vec<String>>>,
        folder: PathBuf,
        ends: Vec<mpsc::Receiver<SessionCommand>>,
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    impl Stage {
        fn new(name: &str) -> Self {
            let name = format!("selkies-app-midi-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let vault = ClientVault::open(&folder).expect("a vault");
            let metrics = ViewportPreset::Desktop720p.metrics();
            let capabilities = ClientCapabilities::desktop_native();
            let mut front = FrontController::new(vault, metrics, capabilities).expect("a front");
            front.midi.machine = Some(Box::new(|| Some(Box::new(Keyboard))));
            Self {
                front,
                said: Arc::default(),
                folder,
                ends: Vec::new(),
            }
        }

        /// Begins a session with the server at `address`, which has the setting as `midi`.
        fn connect(&mut self, address: &str, midi: Value) {
            let (cmd_tx, cmd_rx) = mpsc::channel(64);
            let (update_tx, update_rx) = tells::channel(16, &Arc::default());
            self.ends.push(cmd_rx);
            self.front.session = Some(ActiveSession {
                config: ClientConfig::new(address),
                cmd_tx,
                mic_tx: mpsc::channel(4).0,
                update_rx,
                update_tx,
                latest_video: Arc::new(Mutex::new(None)),
            });
            let said = Arc::clone(&self.said);
            self.front.midi.say = Some(Arc::new(move |verb| said.lock().push(verb)));
            self.front.midi.connected = true;
            self.front.mode = FrontMode::Streaming;
            let Value::Object(settings) = json!({ "midi_enabled": midi }) else {
                return;
            };
            let _ = self
                .front
                .apply_session_update(SessionUpdate::ServerSettings(settings.into()));
            self.front.tend_midi();
        }

        fn press(&mut self, id: &str) {
            self.front
                .execute_ui_command(UiCommand::PageTool(id.to_owned()));
        }

        /// The tools there are, each with whether it is on.
        fn tools(&self) -> Vec<(String, bool)> {
            let tools = self.front.midi_tools().into_iter();
            tools.map(|tool| (tool.id, tool.on == Some(true))).collect()
        }

        /// Waits until these are the tools.
        fn shows(&self, tools: &[(&str, bool)]) {
            let due: Vec<_> = tools
                .iter()
                .map(|(id, on)| ((*id).to_owned(), *on))
                .collect();
            let begun = Instant::now();
            while self.tools() != due {
                let late = begun.elapsed() > Duration::from_secs(5);
                assert!(!late, "{:?} instead of {due:?}", self.tools());
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    const FIRST: &str = "https://first.example";
    const OTHER: &str = "https://other.example";

    #[test]
    fn only_the_users_switch_hands_the_devices_over_and_to_that_server_alone() {
        let mut stage = Stage::new("switch");
        stage.connect(FIRST, json!({"value": true}));
        stage.shows(&[("midi", false)]);

        stage.press("midi");
        stage.shows(&[("midi", true), ("midi:Keys", true)]);
        stage.press("midi:Keys");
        stage.shows(&[("midi", true), ("midi:Keys", false)]);
        stage.press("midi:Keys");
        stage.shows(&[("midi", true), ("midi:Keys", true)]);

        stage.front.disconnect();
        stage.connect(OTHER, json!({"value": true}));
        stage.shows(&[("midi", false)]);
        stage.front.disconnect();
        stage.connect(FIRST, json!({"value": false}));
        stage.shows(&[("midi", true), ("midi:Keys", true)]);

        stage.press("midi");
        stage.shows(&[("midi", false)]);
        stage.front.disconnect();
        stage.connect(FIRST, json!({"value": true}));
        stage.shows(&[("midi", false)]);
    }

    #[test]
    fn a_server_that_takes_none_has_no_switch() {
        let mut stage = Stage::new("none");
        let refusals = [
            json!({"value": false, "locked": true}),
            json!({"value": false, "allowed": [false]}),
        ];
        for refusal in refusals {
            stage.connect(FIRST, refusal);
            stage.shows(&[]);
            stage.press("midi");
            stage.shows(&[]);
            assert!(stage.front.midi.midi.is_none());
            stage.front.disconnect();
        }
        stage.connect(FIRST, json!({"value": true}));
        stage.front.ui.state.snapshot.role = SessionRole::Viewer;
        stage.shows(&[]);
    }

    #[test]
    fn a_session_with_nowhere_to_play_them_turns_them_off_for_its_time() {
        let mut stage = Stage::new("nowhere");
        stage.connect(FIRST, json!({"value": false}));
        stage.press("midi");
        stage.shows(&[("midi", true), ("midi:Keys", true)]);

        let word = r#"system,{"action":"midi_unavailable"}"#.to_owned();
        let _ = stage
            .front
            .apply_session_update(SessionUpdate::ControlText(word.into()));
        stage.shows(&[("midi", false)]);
        let toasts = &stage.front.ui.state.toasts;
        assert!(toasts.iter().any(|toast| toast.message.contains("MIDI")));

        stage.front.disconnect();
        stage.connect(FIRST, json!({"value": false}));
        stage.shows(&[("midi", true), ("midi:Keys", true)]);

        stage.front.midi.machine = Some(Box::new(|| None));
        stage.press("midi");
        stage.press("midi");
        stage.shows(&[("midi", false)]);
    }
}
