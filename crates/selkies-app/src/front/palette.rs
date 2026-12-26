/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The key palette of the program: chords it plays in the session, the user's own among them.

use std::time::{Duration, Instant};

use selkies_client_core::input::keyboard::{Down, Keyboard, Press, System};
use selkies_ui::chord::{CHORDS, Chord, KEYS, Key, OWN_MAX};
use selkies_ui::contract::SessionRole;
use selkies_ui::state::PageTool;

use super::FrontController;

/// How long a chord is held, as the page holds it.
const HELD: Duration = Duration::from_millis(50);

/// What presses `chord`, and what lets go of it, in the reverse order.
fn verbs(chord: &Chord) -> (Vec<String>, Vec<String>) {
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
    let mut pressed: Vec<String> = chord.modifiers.iter().flat_map(&mut press).collect();
    pressed.extend(press(&chord.key));
    let let_go = pressed.iter().rev();
    let let_go = let_go.filter_map(|verb| verb.strip_prefix("kd,"));
    let let_go = let_go.map(|keysym| format!("ku,{keysym}")).collect();
    (pressed, let_go)
}

impl FrontController {
    /// What the palette offers now.
    pub(super) fn tools(&self) -> Vec<PageTool> {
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
        let keys = KEYS.iter().filter(|_| state.is_phone());
        keys.map(|(name, key)| tool(format!("chord:{key}"), name, false))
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

    /// Play a chord, or add or take away one of the user's own.
    pub(super) fn use_tool(&mut self, id: &str) {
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

    fn play(&mut self, chord: &Chord, now: Instant) {
        self.let_go_chord();
        let (pressed, let_go) = verbs(chord);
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
            let (pressed, let_go) = verbs(&Chord::parse(text).expect("a chord"));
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
    }
}
