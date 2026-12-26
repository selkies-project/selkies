/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The key palette: chords that are played in the session at one press, for what the user's own
//! system keeps for itself or a phone's keyboard lacks.
//!
//! A chord is written as modifiers and one key joined by `+`, in any case (`ctrl+shift+t`). These are
//! the names and the rules of the page's palette, so that a chord is the same in both.

use std::fmt;

/// The chords every palette has before the user's own.
pub const CHORDS: [&str; 4] = ["Alt+Tab", "Alt+F4", "Ctrl+Alt+Del", "Ctrl+Shift+Esc"];

/// Most chords of the user's own that are kept.
pub const OWN_MAX: usize = 24;

/// The single keys a phone's keyboard lacks, as they are shown, and each as a chord.
pub const KEYS: [(&str, &str); 24] = [
    ("TAB", "Tab"),
    ("ESC", "Esc"),
    ("F1", "F1"),
    ("F2", "F2"),
    ("F3", "F3"),
    ("F4", "F4"),
    ("F5", "F5"),
    ("F6", "F6"),
    ("F7", "F7"),
    ("F8", "F8"),
    ("F9", "F9"),
    ("F10", "F10"),
    ("F11", "F11"),
    ("F12", "F12"),
    ("\u{2191}", "Up"),
    ("\u{2193}", "Down"),
    ("\u{2190}", "Left"),
    ("\u{2192}", "Right"),
    ("Home", "Home"),
    ("End", "End"),
    ("PgUp", "PgUp"),
    ("PgDn", "PgDn"),
    ("Ins", "Ins"),
    ("Del", "Del"),
];

/// The modifiers a phone's keyboard lacks, which are held until they are pressed again: as they are
/// shown, and their places.
pub const MODIFIERS: [(&str, &str); 3] = [
    ("CTRL", "ControlLeft"),
    ("ALT", "AltLeft"),
    ("WIN", "MetaLeft"),
];

/// A key of a chord: its name here, and what a browser calls it and its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    /// `KeyboardEvent.key`.
    pub key: String,
    /// `KeyboardEvent.code`.
    pub code: String,
}

impl Key {
    fn new(name: &str, key: &str, code: &str) -> Self {
        Self {
            name: name.to_owned(),
            key: key.to_owned(),
            code: code.to_owned(),
        }
    }
}

/// Modifiers, in the order they are pressed, and the key that is pressed with them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<Key>,
    pub key: Key,
}

fn modifier(word: &str) -> Option<Key> {
    let (name, key, code) = match word {
        "ctrl" | "control" => ("Ctrl", "Control", "ControlLeft"),
        "alt" | "option" => ("Alt", "Alt", "AltLeft"),
        "shift" => ("Shift", "Shift", "ShiftLeft"),
        "win" | "meta" | "super" | "cmd" => ("Win", "Meta", "MetaLeft"),
        _ => return None,
    };
    Some(Key::new(name, key, code))
}

fn named(word: &str) -> Option<Key> {
    let (name, key, code) = match word {
        "tab" => ("Tab", "Tab", "Tab"),
        "esc" | "escape" => ("Esc", "Escape", "Escape"),
        "enter" | "return" => ("Enter", "Enter", "Enter"),
        "space" => ("Space", " ", "Space"),
        "backspace" => ("Backspace", "Backspace", "Backspace"),
        "del" | "delete" => ("Del", "Delete", "Delete"),
        "ins" | "insert" => ("Ins", "Insert", "Insert"),
        "home" => ("Home", "Home", "Home"),
        "end" => ("End", "End", "End"),
        "pgup" | "pageup" => ("PgUp", "PageUp", "PageUp"),
        "pgdn" | "pagedown" => ("PgDn", "PageDown", "PageDown"),
        "up" => ("Up", "ArrowUp", "ArrowUp"),
        "down" => ("Down", "ArrowDown", "ArrowDown"),
        "left" => ("Left", "ArrowLeft", "ArrowLeft"),
        "right" => ("Right", "ArrowRight", "ArrowRight"),
        "printscreen" | "prtsc" => ("PrtSc", "PrintScreen", "PrintScreen"),
        _ => return None,
    };
    Some(Key::new(name, key, code))
}

/// A letter, a digit, or a function key.
fn plain(word: &str, shifted: bool) -> Option<Key> {
    let upper = word.to_ascii_uppercase();
    if let [one] = word.as_bytes() {
        return match one {
            b'a'..=b'z' => {
                let key = if shifted { &upper } else { word };
                Some(Key::new(&upper, key, &format!("Key{upper}")))
            }
            b'0'..=b'9' => Some(Key::new(word, word, &format!("Digit{word}"))),
            _ => None,
        };
    }
    let number = word.strip_prefix('f')?;
    let whole = !number.starts_with('0') && number.bytes().all(|byte| byte.is_ascii_digit());
    (whole && (1..=24).contains(&number.parse::<u8>().ok()?))
        .then(|| Key::new(&upper, &upper, &upper))
}

impl Chord {
    /// Reads a chord; `None` where it is none.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let words: Vec<String> = text
            .split('+')
            .map(|word| word.trim().to_ascii_lowercase())
            .collect();
        let (last, before) = words.split_last()?;
        let mut modifiers: Vec<Key> = Vec::new();
        for word in before {
            let held = modifier(word)?;
            if modifiers.contains(&held) {
                return None;
            }
            modifiers.push(held);
        }
        let shifted = modifiers.iter().any(|held| held.key == "Shift");
        let key = named(last).or_else(|| plain(last, shifted))?;
        Some(Self { modifiers, key })
    }
}

/// The one way a chord is shown and kept.
impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for held in &self.modifiers {
            write!(f, "{}+", held.name)?;
        }
        f.write_str(&self.key.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_is_read_in_any_case_and_written_in_one() {
        for (written, kept) in [
            ("ctrl+shift+t", "Ctrl+Shift+T"),
            (" CONTROL + option+DELETE ", "Ctrl+Alt+Del"),
            ("Cmd+d", "Win+D"),
            ("super+Space", "Win+Space"),
            ("f24", "F24"),
            ("alt+7", "Alt+7"),
            ("escape", "Esc"),
        ] {
            let chord = Chord::parse(written).map(|chord| chord.to_string());
            assert_eq!(chord.as_deref(), Some(kept), "{written}");
        }
        for none in [
            "",
            "+",
            "ctrl",
            "ctrl+",
            "ctrl+ctrl+a",
            "win+cmd+a",
            "a+b",
            "f0",
            "f01",
            "f25",
            "f+1",
            "ctrl+\u{e9}",
            "ctrl+ab",
            "ctrl++",
        ] {
            assert_eq!(Chord::parse(none), None, "{none}");
        }
    }

    #[test]
    fn a_letter_with_shift_is_its_capital() {
        let key = |text: &str| Chord::parse(text).map(|chord| chord.key);
        assert_eq!(key("ctrl+t"), Some(Key::new("T", "t", "KeyT")));
        assert_eq!(key("ctrl+shift+t"), Some(Key::new("T", "T", "KeyT")));
    }

    #[test]
    fn all_that_is_offered_can_be_played() {
        for chord in CHORDS {
            let read = Chord::parse(chord).map(|chord| chord.to_string());
            assert_eq!(read.as_deref(), Some(chord));
        }
        assert!(KEYS.iter().all(|(_, key)| Chord::parse(key).is_some()));
    }
}
