/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an iPhone's keyboard writes.
//!
//! iOS hands a program text and no keys, from the keyboard on the screen, from dictation, and from
//! one that is attached: a letter, a word it completed, or a line. `winit` passes each on as the
//! press and the release of a key it cannot name. Such text is finished text, as an input
//! method's is. The keyboard of Android sends keys with their codes.

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

/// What there is to do with a key's change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    /// It is a key.
    Key(KeyEvent),
    /// It is this text, whole.
    Text(String),
    /// It is the end of a text that was taken with its start.
    Nothing,
}

/// Tells written text from keys.
#[must_use]
pub fn sort(mut event: KeyEvent) -> Typed {
    if !cfg!(target_os = "ios") {
        return Typed::Key(event);
    }
    match read(event.physical_key, &event.logical_key) {
        Read::Key => Typed::Key(event),
        Read::Named(code, named) => {
            event.physical_key = PhysicalKey::Code(code);
            event.logical_key = Key::Named(named);
            event.text = None;
            Typed::Key(event)
        }
        Read::Text(text) if event.state == ElementState::Pressed => Typed::Text(text),
        Read::Text(_) => Typed::Nothing,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Read {
    Key,
    Named(KeyCode, NamedKey),
    Text(String),
}

fn read(place: PhysicalKey, meaning: &Key) -> Read {
    match (place, meaning) {
        (PhysicalKey::Unidentified(_), Key::Character(text)) => match text.as_str() {
            "\n" | "\r" => Read::Named(KeyCode::Enter, NamedKey::Enter),
            "\t" => Read::Named(KeyCode::Tab, NamedKey::Tab),
            text => Read::Text(text.to_owned()),
        },
        _ => Read::Key,
    }
}

#[cfg(test)]
mod tests {
    use winit::keyboard::NativeKeyCode;

    use super::*;

    #[test]
    fn text_without_a_key_is_text_and_return_is_a_key() {
        let nowhere = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        let written = |text: &str| read(nowhere, &Key::Character(text.into()));
        assert_eq!(written("a"), Read::Text("a".to_owned()));
        assert_eq!(written("na\u{ef}ve "), Read::Text("na\u{ef}ve ".to_owned()));
        assert_eq!(written("\n"), Read::Named(KeyCode::Enter, NamedKey::Enter));
        assert_eq!(written("\t"), Read::Named(KeyCode::Tab, NamedKey::Tab));
        // Its delete key comes with a code
        let delete = PhysicalKey::Code(KeyCode::Backspace);
        assert_eq!(read(delete, &Key::Named(NamedKey::Backspace)), Read::Key);
        assert_eq!(
            read(
                PhysicalKey::Code(KeyCode::KeyA),
                &Key::Character("a".into())
            ),
            Read::Key
        );
    }
}
