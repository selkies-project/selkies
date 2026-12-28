/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The window's keys on their way to the session: `winit`'s events in the names of
//! [`keyboard`](selkies_client_core::input::keyboard), behind the grab, which keeps its shortcut and
//! what belongs to this desktop.

use std::collections::HashMap;
use std::time::Instant;

use selkies_client_core::input::keyboard::{Down, Habits, Keyboard, Press, SOFT, Side, System};
use selkies_client_core::input::{
    GrabAction, GrabController, GrabKey, GrabKeyEvent, KeyTransition, ModifierMask,
};
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::keyboard::{Key, KeyCode, KeyLocation, NamedKey, PhysicalKey};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement as _;

/// What becomes of a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Does {
    /// The session is told this, which may be nothing.
    Say(Vec<String>),
    /// The grab begins or ends, and the session is told this.
    Grab {
        /// Whether it is on now.
        grabbed: bool,
        /// Whether the window leaves the full screen with it.
        exit_fullscreen: bool,
        /// What to tell.
        say: Vec<String>,
    },
    /// The key is this desktop's, or the interface's.
    Local,
}

/// The keys held in one of the program's windows.
#[derive(Debug)]
pub struct Keys {
    board: Keyboard,
    /// What each key that is down is to the grab.
    gate: HashMap<String, (GrabKey, u32)>,
    /// Whether the system does not know of a Windows key that is down.
    hidden_meta: bool,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            board: Keyboard::new(System::here()),
            gate: HashMap::new(),
            hidden_meta: false,
        }
    }
}

/// A key's place, as a browser calls it.
fn code_of(key: PhysicalKey) -> String {
    match key {
        PhysicalKey::Code(KeyCode::SuperLeft) => "MetaLeft".to_owned(),
        PhysicalKey::Code(KeyCode::SuperRight) => "MetaRight".to_owned(),
        PhysicalKey::Code(code) => format!("{code:?}"),
        PhysicalKey::Unidentified(_) => "Unidentified".to_owned(),
    }
}

/// The side of a key. On Windows a modifier's place tells it: Wine calls the right Alt a left one.
/// Elsewhere a layout may have made another key of it.
fn side_of(system: System, code: &str, location: KeyLocation) -> Side {
    match (system, code, location) {
        (System::Windows, "AltRight" | "ControlRight" | "MetaRight" | "ShiftRight", _)
        | (_, _, KeyLocation::Right) => Side::Right,
        (_, _, KeyLocation::Standard) => Side::Standard,
        (_, _, KeyLocation::Left) => Side::Left,
        (_, _, KeyLocation::Numpad) => Side::Numpad,
    }
}

/// What a key is or types, as a browser calls it.
fn name_of(key: &Key) -> String {
    match key {
        Key::Named(NamedKey::Super) => "Meta".to_owned(),
        Key::Named(NamedKey::Space) => " ".to_owned(),
        Key::Named(named) => format!("{named:?}"),
        Key::Character(text) => text.to_string(),
        Key::Dead(_) => "Dead".to_owned(),
        Key::Unidentified(_) => "Unidentified".to_owned(),
    }
}

/// The character a key types without modifiers.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn plain_of(event: &KeyEvent) -> Option<char> {
    match event.key_without_modifiers() {
        Key::Character(text) => text.chars().next(),
        Key::Dead(sign) => sign,
        _ => None,
    }
}

/// A phone does not say.
#[cfg(any(target_os = "android", target_os = "ios"))]
const fn plain_of(_event: &KeyEvent) -> Option<char> {
    None
}

/// What a key is to the grab: its shortcut is matched by the key's place where it has one of its
/// own there, and the number only has to be another one for another key.
fn gate_of(code: &str, name: &str, plain: Option<char>) -> (GrabKey, u32) {
    let at_place = match code {
        "ControlLeft" => Some((GrabKey::LeftCtrl, 0xffe3)),
        "ControlRight" => Some((GrabKey::RightCtrl, 0xffe4)),
        "AltLeft" => Some((GrabKey::LeftAlt, 0xffe9)),
        "AltRight" => Some((GrabKey::RightAlt, 0xffea)),
        "ShiftLeft" => Some((GrabKey::LeftShift, 0xffe1)),
        "ShiftRight" => Some((GrabKey::RightShift, 0xffe2)),
        "MetaLeft" => Some((GrabKey::Keysym(0xffeb), 0xffeb)),
        "MetaRight" => Some((GrabKey::Keysym(0xffec), 0xffec)),
        "ScrollLock" => Some((GrabKey::ScrollLock, 0xff14)),
        "Pause" => Some((GrabKey::Pause, 0xff13)),
        "Escape" => Some((GrabKey::Escape, 0xff1b)),
        "Tab" => Some((GrabKey::Keysym(0xff09), 0xff09)),
        "KeyG" => Some((GrabKey::KeyG, 0x67)),
        _ => code
            .strip_prefix('F')
            .and_then(|number| number.parse::<u8>().ok())
            .map(|number| (GrabKey::Function(number), 0xffbd + u32::from(number))),
    };
    at_place.unwrap_or_else(|| {
        let place = code.bytes().fold(0x4000_0000_u32, |sum, byte| {
            sum.wrapping_mul(31).wrapping_add(u32::from(byte)) | 0x4000_0000
        });
        let mut typed = name.chars();
        let own = typed.next().filter(|_| typed.next().is_none());
        let key = plain.or(own).map_or(GrabKey::Keysym(place), GrabKey::Char);
        (key.normalized(), place)
    })
}

impl Keys {
    /// Takes the settings that change what a key is.
    pub const fn set_habits(&mut self, habits: Habits) {
        self.board.habits = habits;
    }

    /// Notes that a Windows key goes past the system, whose modifiers then lack it.
    pub const fn set_hidden_meta(&mut self, hidden: bool) {
        self.hidden_meta = hidden;
    }

    /// Whether the user presses the key that switches an input method.
    pub fn switches_method(&mut self, event: &WindowEvent) -> bool {
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return false;
        };
        let (code, key) = (code_of(event.physical_key), name_of(&event.logical_key));
        let pressed = event.state == ElementState::Pressed;
        self.board.switches_method(&code, &key, pressed)
    }

    /// What a key's change is to the session, with the modifiers that are down after it.
    pub fn change(
        &mut self,
        event: &KeyEvent,
        modifiers: ModifierMask,
        grab: &mut GrabController,
    ) -> Does {
        let code = code_of(event.physical_key);
        let mut modifiers = modifiers;
        if self.hidden_meta && !code.starts_with("Meta") {
            modifiers.meta |= self.gate.keys().any(|held| held.starts_with("Meta"));
        }
        let mut name = name_of(&event.logical_key);
        if code == "Numpad5" && name == "Unidentified" {
            // X11's and Wayland's pad without its lock.
            "Clear".clone_into(&mut name);
        }
        let plain = plain_of(event);
        let down = Down {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
            meta: modifiers.meta,
        };
        let press = Press {
            code: &code,
            key: &name,
            plain,
            text: event.text.as_deref(),
            side: side_of(System::here(), &code, event.location),
            repeat: event.repeat,
            down,
        };
        self.press_or_release(&press, event.state, modifiers, grab)
    }

    fn press_or_release(
        &mut self,
        press: &Press<'_>,
        state: ElementState,
        modifiers: ModifierMask,
        grab: &mut GrabController,
    ) -> Does {
        let pressed = state == ElementState::Pressed;
        let now = gate_of(press.code, press.key, press.plain);
        let (key, keysym) = if pressed {
            *self.gate.entry(press.code.to_owned()).or_insert(now)
        } else {
            self.gate.remove(press.code).unwrap_or(now)
        };
        let passes = grab.on_key_event(GrabKeyEvent {
            key,
            keysym,
            transition: if pressed {
                KeyTransition::Down
            } else {
                KeyTransition::Up
            },
            modifiers,
        });
        match passes {
            GrabAction::ConsumedToggleGrab {
                grabbed,
                exit_fullscreen,
                release_verbs,
            } => {
                if !release_verbs.is_empty() {
                    self.board.clear();
                }
                Does::Grab {
                    grabbed,
                    exit_fullscreen,
                    say: release_verbs,
                }
            }
            // A key that went down before it was kept here goes up in the session too.
            _ if !pressed => {
                let say = self.board.release(press.code, press.down);
                if say.is_empty() && passes == GrabAction::PassToLocalOs {
                    Does::Local
                } else {
                    Does::Say(say)
                }
            }
            GrabAction::ConsumedSilent => Does::Say(Vec::new()),
            // Command is the shortcuts' key there, and macOS keeps its own of them to itself.
            GrabAction::PassToLocalOs if System::here() != System::Apple => Does::Local,
            GrabAction::PassToLocalOs | GrabAction::ForwardToRemote { .. } => {
                Does::Say(self.board.press(press))
            }
        }
    }

    /// Notes the text an input method has not finished, and the keys with it.
    pub const fn set_composing(&mut self, composing: bool) {
        self.board.set_composing(composing);
    }

    /// What finished text is to the session.
    #[must_use]
    pub fn commit(&self, text: &str) -> Vec<String> {
        self.board.commit(text)
    }

    /// Whether a key is down.
    #[must_use]
    pub fn holds_any(&self) -> bool {
        self.board.holds_any()
    }

    /// Says which keys are held, where that is due.
    pub fn beat(&mut self, now: Instant) -> Option<String> {
        self.board.beat(now)
    }

    /// Holds a modifier for the interface, or lets go of it.
    pub fn toggle_soft(&mut self, code: &str) -> Vec<String> {
        self.board.toggle_soft(code)
    }

    /// Lets go of what the interface holds.
    pub fn let_go_soft(&mut self) -> Vec<String> {
        self.board.let_go_soft()
    }

    /// The places of the modifiers the interface holds.
    pub fn soft(&self) -> impl Iterator<Item = &'static str> {
        let places = SOFT.iter().map(|(code, _)| *code);
        places.filter(|code| self.board.is_soft(code))
    }

    /// Lets go of Control for a click that is to come without it.
    pub fn let_go_control(&mut self) -> Vec<String> {
        self.board.let_go_control()
    }

    /// Forgets what is held: the window lost the keyboard, or its session ended.
    pub fn clear(&mut self) {
        self.board.clear();
        self.gate.clear();
    }
}

#[cfg(test)]
mod tests {
    use selkies_client_core::input::GrabShortcut;

    use super::*;

    #[test]
    fn keys_have_the_names_a_browser_gives_them() {
        let place = |code| code_of(PhysicalKey::Code(code));
        assert_eq!(place(KeyCode::KeyG), "KeyG");
        assert_eq!(place(KeyCode::Digit1), "Digit1");
        assert_eq!(place(KeyCode::AltRight), "AltRight");
        assert_eq!(place(KeyCode::SuperLeft), "MetaLeft");
        assert_eq!(place(KeyCode::Numpad5), "Numpad5");
        assert_eq!(place(KeyCode::IntlBackslash), "IntlBackslash");
        assert_eq!(place(KeyCode::F12), "F12");
        let name = |key| name_of(&Key::Named(key));
        assert_eq!(name(NamedKey::AltGraph), "AltGraph");
        assert_eq!(name(NamedKey::ArrowLeft), "ArrowLeft");
        assert_eq!(name(NamedKey::Super), "Meta");
        assert_eq!(name(NamedKey::Space), " ");
        assert_eq!(name(NamedKey::ContextMenu), "ContextMenu");
        assert_eq!(name(NamedKey::Process), "Process");
        assert_eq!(name(NamedKey::ZenkakuHankaku), "ZenkakuHankaku");
        assert_eq!(name_of(&Key::Character("п".into())), "п");
        assert_eq!(name_of(&Key::Dead(Some('^'))), "Dead");
    }

    #[test]
    fn a_modifiers_place_tells_its_side_on_windows() {
        let left = KeyLocation::Left;
        assert_eq!(side_of(System::Windows, "AltRight", left), Side::Right);
        assert_eq!(side_of(System::Windows, "AltLeft", left), Side::Left);
        assert_eq!(side_of(System::Linux, "AltRight", left), Side::Left);
        let standard = KeyLocation::Standard;
        let bracket = side_of(System::Windows, "BracketRight", standard);
        assert_eq!(bracket, Side::Standard);
    }

    /// Changes one key of a keyboard on which these modifiers are down.
    fn change(
        keys: &mut Keys,
        grab: &mut GrabController,
        (code, key): (&str, &str),
        pressed: bool,
        modifiers: ModifierMask,
    ) -> Does {
        let press = Press {
            code,
            key,
            down: Down {
                ctrl: modifiers.ctrl,
                alt: modifiers.alt,
                shift: modifiers.shift,
                meta: modifiers.meta,
            },
            ..Press::default()
        };
        let state = if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        };
        keys.press_or_release(&press, state, modifiers, grab)
    }

    #[test]
    fn the_grabs_shortcut_and_this_desktops_keys_are_not_sent_on() {
        let mut keys = Keys::default();
        let mut grab = GrabController::new(GrabShortcut::default(), false);
        let none = ModifierMask::default();
        let ctrl = ModifierMask { ctrl: true, ..none };
        let both = ModifierMask { alt: true, ..ctrl };
        let say = |text: &str| Does::Say(vec![text.to_owned()]);
        // The key at G's place types what it types.
        let russian = ("KeyG", "п");
        let typed = change(&mut keys, &mut grab, russian, true, none);
        assert_eq!(typed, say("kd,1744"));
        let typed = change(&mut keys, &mut grab, russian, false, none);
        assert_eq!(typed, say("ku,1744"));

        let _ = change(&mut keys, &mut grab, ("ControlLeft", "Control"), true, ctrl);
        let _ = change(&mut keys, &mut grab, ("AltLeft", "Alt"), true, both);
        // With Control and Alt, Windows does not say what the key is.
        let unnamed = ("KeyG", "Unidentified");
        let begun = change(&mut keys, &mut grab, unnamed, true, both);
        assert!(matches!(begun, Does::Grab { grabbed: true, .. }));
        let silent = Does::Say(Vec::new());
        assert_eq!(change(&mut keys, &mut grab, unnamed, true, both), silent);
        assert_eq!(change(&mut keys, &mut grab, unnamed, false, both), silent);
        assert!(keys.board.is_holding(), "Control and Alt are");
        let ended = change(&mut keys, &mut grab, unnamed, true, both);
        assert_eq!(
            ended,
            Does::Grab {
                grabbed: false,
                exit_fullscreen: false,
                say: vec!["kr".to_owned()],
            }
        );
        assert!(!keys.board.is_holding(), "all was let go");
        let _ = change(&mut keys, &mut grab, unnamed, false, both);

        let alt = ModifierMask { alt: true, ..none };
        keys.clear();
        let _ = change(&mut keys, &mut grab, ("AltLeft", "Alt"), true, alt);
        let tab = change(&mut keys, &mut grab, ("Tab", "Tab"), true, alt);
        // It is no key of the desktop's on macOS, where the session gets it.
        let local = System::here() != System::Apple;
        assert_eq!(tab == Does::Local, local, "Alt+Tab, without the grab");
    }
}
