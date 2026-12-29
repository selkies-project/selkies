/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the program itself can do beside the session: play chords in it, the user's own among them,
//! show one more of the monitors its host has, hand over the MIDI devices, and open its assistant in a
//! browser.

use std::time::{Duration, Instant};

use selkies_client_core::input::keyboard::{Down, Keyboard, Press, System};
use selkies_client_core::monitors::{DISPLAYS_MAX, PRIMARY_DISPLAY_ID};
use selkies_ui::chord::{CHORDS, Chord, KEYS, Key, MODIFIERS, OWN_MAX};
use selkies_ui::contract::SessionRole;
use selkies_ui::state::{PageTool, ToastLevel};
use serde_json::Value;

use super::{DisplayPosition, FrontController, WindowAction, keeping, menu, midi, newer};

/// How long a chord is held, as the page holds it.
const HELD: Duration = Duration::from_millis(50);

/// What presses `chord` where the modifiers at `held` are down already, and what lets go of it, in the
/// reverse order.
fn verbs(chord: &Chord, held: &[&str]) -> (Vec<String>, Vec<String>) {
    // The names are a browser's already, and no system's habits are to change them.
    let mut keyboard = Keyboard::new(System::Linux);
    let mut down = Down::default();
    let mut press = |key: &Key| {
        match key.key.as_str() {
            "Control" => down.ctrl = true,
            "Alt" => down.alt = true,
            "Shift" => down.shift = true,
            "Meta" => down.meta = true,
            _ => {}
        }
        keyboard.press(&Press {
            code: &key.code,
            key: &key.key,
            down,
            ..Press::default()
        })
    };
    let modifiers = chord.modifiers.iter();
    let modifiers = modifiers.filter(|key| !held.contains(&key.code.as_str()));
    let mut pressed: Vec<String> = modifiers.flat_map(&mut press).collect();
    pressed.extend(press(&chord.key));
    let let_go = pressed.iter().rev();
    let let_go = let_go.filter_map(|verb| verb.strip_prefix("kd,"));
    let let_go = let_go.map(|keysym| format!("ku,{keysym}")).collect();
    (pressed, let_go)
}

impl FrontController {
    /// What there is of it now.
    pub(super) fn tools(&self) -> Vec<PageTool> {
        [
            self.monitors(),
            self.chords(),
            self.assistants(),
            self.midi_tools(),
            self.newer_tools(),
            self.menu_tools(),
        ]
        .concat()
    }

    /// The page of the server's assistant, which is a controller's.
    fn assistants(&self) -> Vec<PageTool> {
        let state = &self.ui.state;
        let may = self.session.is_some() && state.snapshot.role != SessionRole::Viewer;
        let page = self.assistant.iter().filter(|_| may);
        page.map(|_| PageTool {
            card: "pelorus".to_owned(),
            id: "pelorus:open".to_owned(),
            name: state.translator().t("pelorus.popout").to_owned(),
            on: None,
            own: false,
        })
        .collect()
    }

    /// The monitors of a Windows host, each of which is a display. Elsewhere displays are made as
    /// they are asked for.
    fn monitors(&self) -> Vec<PageTool> {
        let state = &self.ui.state;
        let said = |key: &str| state.settings.server_setting(key).map(|said| &said.value);
        let windows = said("server_os").and_then(Value::as_str) == Some("windows");
        let count = said("display_count").and_then(Value::as_u64).unwrap_or(2);
        let may = state.snapshot.role != SessionRole::Viewer && !state.is_phone();
        let more = state.renderable().second_screen && count > 1;
        if self.session.is_none() || !may || !windows || !more {
            return Vec::new();
        }
        let words = state.translator();
        (1..=count.min(DISPLAYS_MAX as u64))
            .map(|number| {
                let id = match number {
                    1 => PRIMARY_DISPLAY_ID.to_owned(),
                    _ => format!("display{number}"),
                };
                let n = number.to_string();
                PageTool {
                    card: "displays".to_owned(),
                    name: words.t_fmt("sections.screen.displayButton", &[("n", &n)]),
                    on: Some(self.topology.display(&id).is_some()),
                    id: format!("display:{id}"),
                    own: false,
                }
            })
            .collect()
    }

    /// The chords of the palette.
    fn chords(&self) -> Vec<PageTool> {
        let state = &self.ui.state;
        let types = state.snapshot.role != SessionRole::Viewer;
        if self.session.is_none() || !types || !state.renderable().soft_buttons {
            return Vec::new();
        }
        let tool = |id: String, name: &str, own| PageTool {
            card: "keys".to_owned(),
            id,
            name: name.to_owned(),
            on: None,
            own,
        };
        let chord = |name: &str, own| tool(format!("chord:{name}"), name, own);
        // A phone's keyboard has none of these.
        let phone = state.is_phone();
        let modifiers = MODIFIERS.iter().filter(|_| phone);
        let held = |code: &&str| Some(self.soft_held.contains(code));
        let modifiers = modifiers.map(|(name, code)| PageTool {
            on: held(code),
            ..tool(format!("hold:{code}"), name, false)
        });
        let keys = KEYS.iter().filter(|_| phone);
        let keys = keys.map(|(name, key)| tool(format!("chord:{key}"), name, false));
        modifiers
            .chain(keys)
            .chain(CHORDS.iter().map(|name| chord(name, false)))
            .chain(
                self.vault
                    .prefs
                    .own_chords
                    .iter()
                    .map(|name| chord(name, true)),
            )
            .collect()
    }

    /// Open the assistant, show a monitor, play a chord, or add or take away one of the user's own.
    pub(super) fn use_tool(&mut self, id: &str) {
        if let Some(display) = id.strip_prefix("display:") {
            self.show_monitor(display);
            return;
        }
        if let Some(code) = id.strip_prefix("hold:") {
            let action = WindowAction::HoldKey(code.to_owned());
            self.pending_actions.push(action);
            return;
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if let Some(path) = id.strip_prefix(super::coming::OPEN) {
            Self::open_kept(path.into());
            return;
        }
        if id == midi::SWITCH {
            self.turn_midi();
            return;
        }
        if id == newer::SWITCH {
            self.turn_newer();
            return;
        }
        if id == menu::SWITCH {
            self.turn_menu();
            return;
        }
        if let Some(tool) = id.strip_prefix(keeping::TOOL) {
            self.leave_kept(tool);
            return;
        }
        if let Some(device) = id.strip_prefix(midi::DEVICE) {
            self.turn_midi_device(device);
            return;
        }
        if id == "pelorus:open" {
            let page = self.assistant.clone().map(WindowAction::OpenPage);
            self.pending_actions.extend(page);
            return;
        }
        let Some(what) = id.strip_prefix("chord:") else {
            return;
        };
        let own = &mut self.vault.prefs.own_chords;
        if let Some(name) = what.strip_prefix("remove:") {
            own.retain(|kept| kept != name);
        } else if let Some(chord) = what.strip_prefix("add:").and_then(Chord::parse) {
            let name = chord.to_string();
            if own.len() >= OWN_MAX || own.contains(&name) || CHORDS.contains(&name.as_str()) {
                return;
            }
            own.push(name);
        } else {
            if let Some(chord) = Chord::parse(what) {
                self.play(&chord, Instant::now());
            }
            return;
        }
        if let Err(error) = self.vault.save_prefs() {
            log::warn!(target: "desktop", "the chords are not kept: {error}");
        }
    }

    /// Shows the address of a page no browser opened, to be typed into one.
    pub(crate) fn say_page(&mut self, page: String) {
        self.ui.state.push_toast(ToastLevel::Warn, page, 15_000);
        self.ui.mark_dirty();
    }

    /// Bring the window of `display` to the front, or open one.
    fn show_monitor(&mut self, display: &str) {
        let offered = self.monitors();
        let id = format!("display:{display}");
        let Some(tool) = offered.into_iter().find(|tool| tool.id == id) else {
            return;
        };
        let action = match (&self.session, tool.on) {
            (_, Some(true)) => WindowAction::ShowDisplay(display.to_owned()),
            (Some(session), _) => {
                let mut config = session.config.clone();
                display.clone_into(&mut config.display_id);
                config.display_position = Some(DisplayPosition::Right);
                WindowAction::LaunchDisplay(Box::new(config))
            }
            (None, _) => return,
        };
        self.pending_actions.push(action);
    }

    fn play(&mut self, chord: &Chord, now: Instant) {
        self.let_go_chord();
        let (pressed, let_go) = verbs(chord, &self.soft_held);
        for verb in pressed {
            self.send_control(verb);
        }
        self.chord_end = Some((now + HELD, let_go));
    }

    fn let_go_chord(&mut self) {
        for verb in self
            .chord_end
            .take()
            .into_iter()
            .flat_map(|(_, verbs)| verbs)
        {
            self.send_control(verb);
        }
    }

    /// Let go of a chord that was held long enough.
    pub(super) fn end_chord(&mut self, now: Instant) {
        if self.chord_end.as_ref().is_some_and(|(at, _)| *at <= now) {
            self.let_go_chord();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_is_pressed_in_its_order_and_let_go_in_reverse() {
        let played = |text: &str| {
            let (pressed, let_go) = verbs(&Chord::parse(text).expect("a chord"), &[]);
            [pressed, let_go].concat().join(" ")
        };
        assert_eq!(played("Alt+Tab"), "kd,65513 kd,65289 ku,65289 ku,65513");
        assert_eq!(
            played("Ctrl+Alt+Del"),
            "kd,65507 kd,65513 kd,65535 ku,65535 ku,65513 ku,65507"
        );
        assert_eq!(
            played("Ctrl+Shift+T"),
            "kd,65507 kd,65505 kd,84 ku,84 ku,65505 ku,65507"
        );
        assert_eq!(played("Win+D"), "kd,65515 kd,100 ku,100 ku,65515");
        assert_eq!(played("Alt+F4"), "kd,65513 kd,65473 ku,65473 ku,65513");
        assert_eq!(played("Up"), "kd,65362 ku,65362");
        // A modifier that is held already stays so.
        let chord = Chord::parse("Ctrl+Alt+Del").expect("a chord");
        let (pressed, let_go) = verbs(&chord, &["ControlLeft"]);
        assert_eq!(pressed, ["kd,65513", "kd,65535"]);
        assert_eq!(let_go, ["ku,65535", "ku,65513"]);
    }
}
