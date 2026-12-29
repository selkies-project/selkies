/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What stands in the fields, and writing in the one that has the focus.
//!
//! A field is one line of text, but the clipboard's box, by its id in [`UiState::fields`], and the field written in has a
//! caret, a selection, and what an input method is composing ([`Editing`]). A native program sends
//! keys and composition here; in a browser a real input element is written in over the drawn field,
//! and the whole of its text and selection arrives at once ([`UiState::replace_text`]).
//!
//! A caret moves by what a reader sees as one character: a letter with the marks that join it, an
//! emoji with its parts.

use serde::Serialize;

use crate::state::{Editing, UiState};

/// The field that is written in, for a host that lays an element of its own over it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FieldView {
    /// Its id.
    pub id: String,
    /// What it is called.
    pub name: String,
    /// What stands in it.
    pub text: String,
    /// Where its text is, in logical pixels.
    pub rect: [f32; 4],
    /// The size of its text.
    pub size: f32,
    /// The color of its text, as CSS writes it.
    pub ink: String,
    /// Whether what stands in it is not shown.
    pub secret: bool,
    /// Whether it can be read and copied from, but not changed: a part of a longer text would
    /// take the whole one's place.
    pub fixed: bool,
    /// How many lines it shows; one of several takes line breaks.
    pub lines: u8,
    /// Whether the interface is written from the right.
    pub right_to_left: bool,
    /// Whether it is used by touch.
    pub touch: bool,
}

/// The longest text a field takes, in bytes.
const LONGEST: usize = 64 * 1024;

/// The box whose text is put on the session's clipboard, line breaks and all.
pub const CLIPBOARD_BOX: &str = "clipboard:box";

/// The longest text that box takes, in bytes.
const LONGEST_COPY: usize = 1024 * 1024;

/// Whether `c` belongs to the character before it: a mark that combines with it, a joiner, or a
/// shade of an emoji.
const fn joins_the_last(c: char) -> bool {
    matches!(c,
        '\u{0300}'..='\u{036f}' | '\u{0610}'..='\u{061a}' | '\u{064b}'..='\u{065f}' | '\u{0670}'
        | '\u{0900}'..='\u{0903}' | '\u{093a}'..='\u{093c}' | '\u{093e}'..='\u{094f}' | '\u{0951}'..='\u{0957}'
        | '\u{0e31}' | '\u{0e34}'..='\u{0e3a}' | '\u{0e47}'..='\u{0e4e}'
        | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}' | '\u{200c}' | '\u{200d}' | '\u{20d0}'..='\u{20ff}'
        | '\u{302a}'..='\u{302f}' | '\u{3099}' | '\u{309a}' | '\u{fe00}'..='\u{fe0f}' | '\u{fe20}'..='\u{fe2f}'
        | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0020}'..='\u{e007f}')
}

/// The end of the character that starts at `from`.
pub(crate) fn after(text: &str, from: usize) -> usize {
    let mut last = None;
    for (at, c) in text[from..].char_indices() {
        if last.is_some_and(|last| !joins_the_last(c) && last != '\u{200d}') {
            return from + at;
        }
        last = Some(c);
    }
    text.len()
}

/// The start of the character that ends at `to`.
fn before(text: &str, to: usize) -> usize {
    let mut at = 0;
    while at < to {
        let next = after(text, at);
        if next >= to {
            return at;
        }
        at = next;
    }
    0
}

/// The end of the word `from` is in or before.
fn word_after(text: &str, from: usize) -> usize {
    let rest = &text[from..];
    let start = rest
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(rest.len());
    from + rest[start..]
        .find(char::is_whitespace)
        .map_or(rest.len(), |end| start + end)
}

/// The start of the word `to` is in or after.
fn word_before(text: &str, to: usize) -> usize {
    let head = text[..to].trim_end();
    head.rfind(char::is_whitespace).map_or(0, |at| {
        at + head[at..].chars().next().map_or(1, char::len_utf8)
    })
}

impl UiState {
    /// What stands in a field.
    pub fn text(&self, id: &str) -> &str {
        self.fields.get(id).map_or("", String::as_str)
    }

    /// Writes `text` into a field, as one line where it is not the clipboard's box.
    pub fn set_text(&mut self, id: &str, text: &str) {
        let copy = id == CLIPBOARD_BOX;
        let line: String = text
            .chars()
            .filter(|&c| !c.is_control() || (copy && matches!(c, '\n' | '\t')))
            .collect();
        let longest = if copy { LONGEST_COPY } else { LONGEST };
        let end = (0..=line.len().min(longest))
            .rev()
            .find(|&at| line.is_char_boundary(at))
            .unwrap_or(0);
        if end == 0 {
            self.fields.remove(id);
        } else {
            self.fields.insert(id.to_owned(), line[..end].to_owned());
        }
    }

    /// Starts writing at the end of a field.
    pub fn edit(&mut self, id: &str) {
        let end = self.text(id).len();
        self.editing = Some(Editing {
            id: id.to_owned(),
            caret: end,
            anchor: end,
            composing: String::new(),
        });
    }

    /// Puts the caret at the end of the field that is written in.
    pub fn place_caret_end(&mut self) {
        if let Some(id) = self.editing.as_ref().map(|e| e.id.clone()) {
            self.edit(&id);
        }
    }

    /// The field written in, its text, and its caret and anchor within that text.
    fn written(&self) -> Option<(String, String, usize, usize)> {
        let held = self.editing.as_ref()?;
        let text = self.text(&held.id).to_owned();
        let fit = |at: usize| {
            (0..=at.min(text.len()))
                .rev()
                .find(|&at| text.is_char_boundary(at))
                .unwrap_or(0)
        };
        let (caret, anchor) = (fit(held.caret), fit(held.anchor));
        Some((held.id.clone(), text, caret, anchor))
    }

    /// Replaces `from..to` of the field that is written in, and puts the caret after it.
    fn splice(&mut self, from: usize, to: usize, with: &str) {
        let Some((id, mut text, ..)) = self.written() else {
            return;
        };
        let with: String = with.chars().filter(|c| !c.is_control()).collect();
        text.replace_range(from..to, &with);
        self.set_text(&id, &text);
        let caret = (from + with.len()).min(self.text(&id).len());
        self.editing = Some(Editing {
            id,
            caret,
            anchor: caret,
            composing: String::new(),
        });
    }

    /// Writes text over what is selected.
    pub fn type_text(&mut self, text: &str) {
        if let Some((_, _, caret, anchor)) = self.written() {
            self.splice(caret.min(anchor), caret.max(anchor), text);
        }
    }

    /// Shows what an input method is composing, which is not in the text yet.
    pub fn compose(&mut self, text: &str) {
        if let Some((_, _, caret, anchor)) = self.written() {
            if caret != anchor && !text.is_empty() {
                self.splice(caret.min(anchor), caret.max(anchor), "");
            }
            if let Some(held) = &mut self.editing {
                text.clone_into(&mut held.composing);
            }
        }
    }

    /// Takes the whole of a field as the page's input element has it.
    pub fn replace_text(&mut self, id: &str, text: &str, caret: usize, anchor: usize) {
        if id == CLIPBOARD_BOX && !self.clipboard.truncated {
            self.copy_written |= text != self.text(id);
        }
        self.set_text(id, text);
        if self.editing.as_ref().is_some_and(|held| held.id == id) {
            self.editing = Some(Editing {
                id: id.to_owned(),
                caret,
                anchor,
                composing: String::new(),
            });
        }
    }

    /// Takes away what is selected, or a character, or a word, before the caret or after it.
    pub fn erase(&mut self, forward: bool, word: bool) {
        let Some((_, text, caret, anchor)) = self.written() else {
            return;
        };
        let (from, to) = if caret != anchor {
            (caret.min(anchor), caret.max(anchor))
        } else {
            match (forward, word) {
                (true, true) => (caret, word_after(&text, caret)),
                (true, false) => (caret, after(&text, caret)),
                (false, true) => (word_before(&text, caret), caret),
                (false, false) => (before(&text, caret), caret),
            }
        };
        self.splice(from, to, "");
    }

    /// Moves the caret by a character or a word, `selecting` what it passes.
    pub fn move_caret(&mut self, forward: bool, word: bool, selecting: bool) {
        let Some((_, text, caret, anchor)) = self.written() else {
            return;
        };
        let to = match (forward, word) {
            _ if caret != anchor && !selecting && !word => {
                if forward {
                    caret.max(anchor)
                } else {
                    caret.min(anchor)
                }
            }
            (true, true) => word_after(&text, caret),
            (true, false) => after(&text, caret),
            (false, true) => word_before(&text, caret),
            (false, false) => before(&text, caret),
        };
        self.put_caret(to, selecting);
    }

    /// Moves the caret to the end of the text, or to its start.
    pub fn move_caret_to(&mut self, end: bool, selecting: bool) {
        if let Some((_, text, ..)) = self.written() {
            self.put_caret(if end { text.len() } else { 0 }, selecting);
        }
    }

    /// Puts the caret at `to`.
    fn put_caret(&mut self, to: usize, selecting: bool) {
        if let Some(held) = &mut self.editing {
            held.caret = to;
            if !selecting {
                held.anchor = to;
            }
        }
    }

    /// Selects all of the text.
    pub fn select_all(&mut self) {
        self.move_caret_to(false, false);
        self.move_caret_to(true, true);
    }

    /// What is selected, but for a password's.
    pub fn copy_selection(&self) -> Option<String> {
        let (id, text, caret, anchor) = self.written()?;
        (caret != anchor && !id.ends_with("password"))
            .then(|| text[caret.min(anchor)..caret.max(anchor)].to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writing(text: &str) -> UiState {
        let mut state = UiState::new();
        state.set_text("f", text);
        state.edit("f");
        state
    }

    #[test]
    fn a_caret_steps_over_what_reads_as_one_character() {
        let mut state = writing("ne\u{301}\u{1f469}\u{200d}\u{1f4bb}한");
        state.erase(false, false);
        assert_eq!(state.text("f"), "ne\u{301}\u{1f469}\u{200d}\u{1f4bb}");
        state.erase(false, false);
        assert_eq!(state.text("f"), "ne\u{301}");
        state.erase(false, false);
        assert_eq!(state.text("f"), "n");
    }

    #[test]
    fn typing_replaces_what_is_selected_and_composition_is_not_text_yet() {
        let mut state = writing("one two");
        state.move_caret(false, true, true);
        assert_eq!(state.copy_selection().as_deref(), Some("two"));
        state.compose("ㅎ");
        assert_eq!(state.text("f"), "one ");
        state.compose("");
        state.type_text("한글\n");
        assert_eq!(state.text("f"), "one 한글");
    }

    #[test]
    fn a_caret_from_outside_never_splits_a_letter() {
        let mut state = writing("한글");
        state.replace_text("f", "한글", 1, 99);
        state.type_text("x");
        assert_eq!(state.text("f"), "x");
    }

    #[test]
    fn the_clipboards_box_alone_keeps_its_line_breaks() {
        let mut state = writing("one\n\ttwo\r\n\u{7}");
        assert_eq!(state.text("f"), "onetwo");
        state.set_text(CLIPBOARD_BOX, "one\n\ttwo\r\n\u{7}");
        assert_eq!(state.text(CLIPBOARD_BOX), "one\n\ttwo\n");
    }

    #[test]
    fn a_password_is_not_copied() {
        let mut state = UiState::new();
        state.set_text("host:password", "secret");
        state.edit("host:password");
        state.select_all();
        assert_eq!(state.copy_selection(), None);
    }
}
