/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The interface in words, for those who do not see it.
//!
//! A screen reader is told of the same nodes that are drawn: each with what it is, what it is
//! called, what it stands at, and what it is in. A page keeps an element for each beside its
//! canvas, and a native program hands them to the system. Whatever a screen reader does with one
//! comes back by its id, as [`crate::input::UiInput::Use`], `SlideTo`, or `FocusOn`.

use serde::Serialize;

use crate::layout::{Ground, Placed, Rect, Scene};
use crate::tree::{Act, Node, Prose, What};

/// What a node is to a screen reader.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A part of the window.
    Region,
    /// A part that has the input for itself.
    Dialog,
    /// Things that belong together.
    Group,
    /// Words over what follows.
    Heading,
    /// Words.
    Text,
    /// Something that happened, to be said at once.
    Alert,
    /// A picture, told by its name and value.
    Image,
    /// What does something once pressed.
    Button,
    /// A button that stays down.
    Toggle,
    /// A switch.
    Switch,
    /// A slider.
    Slider,
    /// Several of which one is picked.
    Choice,
    /// One of those.
    Pick,
    /// What opens a list to pick from.
    Select,
    /// One of the views.
    Tab,
    /// A line that takes text.
    Field,
}

/// One node in words.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Said {
    /// Its id.
    pub id: String,
    /// What it is.
    pub role: Role,
    /// What it is called.
    pub name: String,
    /// What it stands at, where that is not a matter of on and off.
    pub value: String,
    /// What it does, or why it cannot be used.
    pub hint: String,
    /// Where it is, in logical pixels.
    pub rect: Rect,
    /// How deep it is in the tree: it is in the last one before it that is less deep.
    pub depth: u8,
    /// Whether it is on, picked, or opened, where it can be.
    pub on: Option<bool>,
    /// Where a slider stands, from 0 to 1.
    pub at: Option<f32>,
    /// Whether it cannot be used now.
    pub disabled: bool,
    /// Whether using it does something.
    pub usable: bool,
}

/// The interface in words.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Words {
    /// The control that has the focus, where it is moved by key or button.
    pub focus: Option<String>,
    /// Everything that can be reached, a node before what is in it.
    pub said: Vec<Said>,
}

/// Joins what is not empty.
fn joined(parts: &[&str]) -> String {
    let said: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    said.join(", ")
}

/// What a node is, what it stands at, whether it is on, and where it is on its track.
fn read(node: &Node) -> (Role, String, Option<bool>, Option<f32>) {
    let usable = node.act != Act::None;
    let plain = |role, value: &str| (role, value.to_owned(), None, None);
    match &node.what {
        What::Card { aside } => plain(Role::Group, aside),
        What::Group | What::Bar => plain(Role::Group, ""),
        What::Button { sub } => plain(Role::Button, sub),
        What::Chip { on, sub } => (Role::Toggle, sub.clone(), Some(*on), None),
        What::Switch { on } => (Role::Switch, String::new(), Some(*on), None),
        What::Slider { at, value, .. } => (Role::Slider, value.clone(), None, Some(*at)),
        What::Choice => plain(Role::Choice, ""),
        What::Pick { on, sub } => (Role::Pick, sub.clone(), Some(*on), None),
        What::Select { value } => plain(Role::Select, value),
        What::Tab { on } => (Role::Tab, String::new(), Some(*on), None),
        What::Text(Prose::Heading) => plain(Role::Heading, ""),
        What::Text(_) | What::Prompt(_) => plain(Role::Text, ""),
        What::Figure { value, .. } | What::Line { value, .. } => plain(Role::Text, value),
        What::Meter { value, .. } | What::Graph { value, .. } => plain(Role::Text, value),
        What::Ring { value, sub, .. } => plain(Role::Text, &joined(&[value, sub])),
        What::Brand { sub, .. } => plain(Role::Text, sub),
        What::Parts(parts) => {
            let named: Vec<&str> = parts.iter().map(|(name, _)| name.as_str()).collect();
            plain(Role::Text, &joined(&named))
        }
        What::Handle { figure, .. } => plain(Role::Button, figure),
        What::Field { secret: true, .. } => plain(Role::Field, ""),
        What::Field { text, empty, .. } if text.is_empty() => plain(Role::Field, empty),
        What::Field { text, .. } => plain(Role::Field, text),
        What::Item { sub, badges, .. } => {
            let mut parts = vec![sub.as_str()];
            parts.extend(badges.iter().map(|(words, _)| words.as_str()));
            plain(
                if usable { Role::Button } else { Role::Group },
                &joined(&parts),
            )
        }
        What::Status { .. } => plain(Role::Alert, ""),
        What::Code { .. } | What::Pad(_) => plain(Role::Image, ""),
    }
}

/// One node of a part in words, or nothing for one that only lays others out.
fn said(item: &Placed) -> Option<Said> {
    let node = &item.node;
    let (role, value, on, at) = read(node);
    if role == Role::Group && node.name.is_empty() && value.is_empty() {
        return None;
    }
    Some(Said {
        id: node.id.clone(),
        role,
        name: node.name.clone(),
        value,
        hint: node.hint.clone(),
        rect: item.rect,
        depth: item.depth.saturating_add(1),
        on,
        at,
        disabled: node.disabled,
        usable: node.act != Act::None || matches!(role, Role::Field),
    })
}

/// Everything that can be reached, a node before what is in it.
pub fn words(scene: &Scene) -> Vec<Said> {
    let mut out = Vec::new();
    for part in &scene.parts[scene.covered..] {
        let heading = part.items.iter().map(|item| &item.node);
        let mut heading = heading.filter(|node| !node.name.is_empty());
        out.push(Said {
            id: format!("part:{}", part.id),
            role: if part.ground == Ground::Dialog {
                Role::Dialog
            } else {
                Role::Region
            },
            name: heading
                .next()
                .map(|node| node.name.clone())
                .unwrap_or_default(),
            value: String::new(),
            hint: String::new(),
            rect: part.rect,
            depth: 0,
            on: None,
            at: None,
            disabled: false,
            usable: false,
        });
        out.extend(part.items.iter().filter_map(said));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_covered_text_is_not_read_out() {
        let field = |secret| {
            let what = What::Field {
                text: "hunter2".to_owned(),
                empty: String::new(),
                secret,
                lines: 1,
            };
            read(&Node::new("field", "Password", what)).1
        };
        assert_eq!(field(false), "hunter2");
        assert_eq!(field(true), "");
    }
}
