/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What the interface is made of, before any look or place: a tree of controls.
//!
//! [`crate::panels`] describes each panel once as [`Node`]s. A node says what it is ([`What`]),
//! what it is called, what it holds, and what a press does ([`Act`]); it knows no position, color,
//! or font. [`crate::layout`] places a tree in a [`crate::look::Look`], and drawing, hit tests,
//! focus, the agent's report, and the screen reader read the same nodes, so none of them can say
//! something the others do not.
//!
//! Text that came from a server passes [`clean`] on its way in: it is shown, never obeyed.

use serde_json::Value;

use crate::contract::{StreamKind, UiCommand};
use crate::state::GamepadSnapshot;

/// The longest text a node shows of what a server sent, in characters.
pub const LONGEST_TEXT: usize = 400;

/// A server's text as it may be shown: one line, without control characters or the marks that
/// reorder the text around them, and no longer than [`LONGEST_TEXT`].
pub fn clean(text: &str) -> String {
    clean_to(text, LONGEST_TEXT)
}

/// [`clean`] for a text that may be `longest` characters long.
pub fn clean_to(text: &str, longest: usize) -> String {
    let mut out: String = text
        .chars()
        // Where nothing of it shows, no more is looked through with every frame.
        .take(longest * 4)
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(longest + 1)
        .collect();
    if out.chars().count() > longest {
        out.pop();
        out.pop();
        out.push('\u{2026}');
    }
    out
}

/// What a press, a pick, or a slide does.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Act {
    /// Nothing: the node is only read.
    #[default]
    None,
    /// Gives a setting this value.
    Set(&'static str, Value),
    /// Turns a switch of the settings over.
    Flip(&'static str),
    /// Moves a setting to where on its track the pointer is.
    Slide(&'static str),
    /// Turns a stream on or off.
    Stream(StreamKind, bool),
    /// Opens the list of the choice with this id, or shuts it.
    List(String),
    /// Puts a question before the user, or takes it back with an empty one.
    Ask(String),
    /// Hands the host a command as it stands.
    Run(UiCommand),
    /// An action of the shared dispatcher, by its name.
    Named(String),
}

impl Act {
    /// An action of the shared dispatcher.
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }
}

/// The weight a node carries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tone {
    /// As any other.
    #[default]
    Plain,
    /// The one its group is for.
    Primary,
    /// Set apart from its neighbors, for what is opened often.
    Accent,
    /// Ends or removes something.
    Danger,
}

/// How much of its row a node takes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Width {
    /// All of it.
    #[default]
    Full,
    /// An equal part of it with its neighbors, as long as each has this many pixels.
    Share(f32),
    /// Room for its words in one row with all its neighbors, which share what is left alike.
    Abreast,
    /// As much as its words need, on a [`What::Bar`].
    Words,
    /// This many pixels, on a [`What::Bar`].
    Own(f32),
}

/// How a text is set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Prose {
    /// A heading over what follows.
    Heading,
    /// A paragraph.
    Body,
    /// A paragraph that says something is wrong.
    Alarm,
    /// What somebody else wrote, whom the interface does not speak for, with a line beside it.
    Quote,
    /// A line of what a program said.
    Console,
}

impl Prose {
    /// How many lines it takes at most before it is cut short. A heading may be the address the user
    /// is asked about, which is shown whole even in large letters on a phone.
    pub const fn lines(self) -> usize {
        match self {
            Self::Heading | Self::Quote => 32,
            Self::Body | Self::Alarm => 8,
            Self::Console => 1,
        }
    }
}

/// The picture of a thing.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Picture {
    /// None.
    #[default]
    None,
    /// A glyph of [`crate::icons::ui`].
    Mark(&'static str),
    /// A texture the host uploaded, by its number, with its size.
    Texture(u32, [u32; 2]),
    /// The first letter of its name, on a color of its own.
    Letter,
}

/// One line of a graph.
#[derive(Clone, Debug, PartialEq)]
pub struct Trace {
    /// Its samples, oldest first.
    pub samples: Vec<f32>,
    /// What it is at the sample that is read, in words.
    pub value: String,
}

/// What a node is, with what it holds.
#[derive(Clone, Debug, PartialEq)]
pub enum What {
    /// A titled part of a panel; `aside` is a figure beside its title.
    Card {
        /// The figure beside the title.
        aside: String,
    },
    /// A collapsible sidebar section frame: child 0 is its [`What::Disclosure`] header button, and
    /// any remaining children are its expanded body controls.
    Section {
        /// Whether the section is currently expanded.
        open: bool,
        /// Smooth accordion expansion progress (`0.0` collapsed to `1.0` expanded).
        open_t: f32,
    },
    /// The clickable header row of a [`What::Section`]: `Some(true)` is expanded, `Some(false)` is
    /// collapsed, and `None` is a link row that opens a dialog directly.
    Disclosure {
        /// Expansion state, or `None` for a dialog link row.
        open: Option<bool>,
    },
    /// Nodes laid beside each other without a frame of their own.
    Group,
    /// Nodes on one line: those with a width of their own have it, the others share the rest.
    Bar,
    /// A button; `sub` is a second line under its name.
    Button {
        /// The second line.
        sub: String,
    },
    /// A button that stays down while what it names is on.
    Chip {
        /// Whether it is on.
        on: bool,
        /// The second line.
        sub: String,
    },
    /// A switch.
    Switch {
        /// Whether it is on.
        on: bool,
    },
    /// A slider.
    Slider {
        /// Where it stands, from 0 to 1.
        at: f32,
        /// The share of the track one step of an arrow key covers.
        step: f32,
        /// What it stands at, in words.
        value: String,
    },
    /// One of a few, all shown: its children are [`What::Pick`]s.
    Choice,
    /// One of the picks of a [`What::Choice`], or of an open list.
    Pick {
        /// Whether it is the one picked.
        on: bool,
        /// The second line.
        sub: String,
    },
    /// One of many: its children are the [`What::Pick`]s of the list it opens.
    Select {
        /// What is picked.
        value: String,
    },
    /// One of the views of the interface.
    Tab {
        /// Whether it is the one shown.
        on: bool,
    },
    /// Words.
    Text(Prose),
    /// The picture of what a card is about, a texture the host uploaded with its size. As the first
    /// thing in a card it stands at the end of the card's title and the words under it, as high as
    /// they are.
    Cover(u32, [u32; 2]),
    /// A figure under its name.
    Figure {
        /// The figure.
        value: String,
        /// Whether it is past what is good.
        bad: bool,
    },
    /// A figure on the line of its name, with a mark of whether it is as it should be.
    Line {
        /// The figure.
        value: String,
        /// Good, not good, or neither.
        good: Option<bool>,
    },
    /// A share of a whole.
    Meter {
        /// The share, from 0 to 1.
        at: f32,
        /// The share in words.
        value: String,
    },
    /// A figure over time.
    Graph {
        /// The figure as the client has it and, where there is one, as the server has it.
        lines: Vec<Trace>,
        /// The figure at the top of the axis, and how it is written there.
        top: (f32, String),
        /// The sample the pointer is at, whose figures are written in place of the newest.
        at: Option<usize>,
    },
    /// The parts of a whole along one bar, with a name each.
    Parts(Vec<(String, f32)>),
    /// A ring filled to a share, with a figure in it.
    Ring {
        /// The share, from 0 to 1.
        at: f32,
        /// The figure in the ring.
        value: String,
        /// The line under the name.
        sub: String,
    },
    /// A long text of a machine's, to be read whole: its lines go on in the next where they are wider,
    /// and only those in sight are drawn.
    Listing(String),
    /// The key or button, a glyph of [`crate::icons::prompt`], that does what the name says.
    Prompt(&'static str),
    /// What opens the interface, resting at an edge; `figure` shows once it is pointed at.
    Handle {
        /// The figure it shows.
        figure: String,
        /// How far it is out, from 0 to 1.
        out: f32,
        /// How much of it is seen, from 0 to 1.
        seen: f32,
        /// Whether the interface is open.
        open: bool,
    },
    /// The interface's mark with its title; `sub` is a line under it.
    Brand {
        /// The line under the title.
        sub: String,
        /// Whether what the line speaks of is as it should be.
        good: bool,
    },
    /// A line, or several, that takes text.
    Field {
        /// What stands in it.
        text: String,
        /// What it says while it is empty.
        empty: String,
        /// Whether its text is covered.
        secret: bool,
        /// How many lines it shows.
        lines: u8,
    },
    /// One thing of a list: a file, an app, a host, a session. Its children are what can be done
    /// with it.
    Item {
        /// The line under its name.
        sub: String,
        /// Short words on it, each with whether it is a good one.
        badges: Vec<(String, bool)>,
        /// Its picture.
        picture: Picture,
        /// Whether it is laid out as a card with the picture above rather than as a row.
        tile: bool,
    },
    /// A line that somebody wrote, by its name; its children, if any, stand under it.
    Said {
        /// Who wrote it, or nothing for what nobody did.
        from: String,
        /// The line it answers, in short.
        answers: String,
        /// Whether its user wrote it.
        own: bool,
    },
    /// Somebody, by their name: the picture of their camera, or the first letter of the name.
    Face {
        /// The picture.
        picture: Picture,
        /// Glyphs of [`crate::icons::ui`] for what they have or have not.
        marks: Vec<&'static str>,
        /// Whether they speak.
        speaks: bool,
    },
    /// Something that happened; its children are what can be done about it.
    Status {
        /// Good, bad, or neither.
        good: Option<bool>,
        /// Whether it tells of something under way, and changes as that goes on.
        goes_on: bool,
    },
    /// A square of black and white modules, a side of `side` of them, row by row.
    Code {
        /// How many modules a side has.
        side: usize,
        /// Whether each module is dark.
        dark: Vec<bool>,
    },
    /// A gamepad with what is pressed on it.
    Pad(Box<GamepadSnapshot>),
}

/// One control, or a group of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// Its name in the program: the key of focus, hover, and motion, the same in every look.
    pub id: String,
    /// What it is called, in the user's language.
    pub name: String,
    /// What it does, where the name does not say it, or why it cannot be used.
    pub hint: String,
    /// Its mark, a glyph of [`crate::icons::ui`], or nothing.
    pub icon: &'static str,
    /// The weight it carries.
    pub tone: Tone,
    /// How much of its row it takes.
    pub width: Width,
    /// Whether it cannot be used now.
    pub disabled: bool,
    /// What using it does.
    pub act: Act,
    /// What it is.
    pub what: What,
    /// What is in it.
    pub children: Vec<Node>,
}

impl Node {
    /// A node of `what`, called `name`.
    pub fn new(id: impl Into<String>, name: impl Into<String>, what: What) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            hint: String::new(),
            icon: "",
            tone: Tone::Plain,
            width: Width::Full,
            disabled: false,
            act: Act::None,
            what,
            children: Vec::new(),
        }
    }

    /// A titled part of a panel that shares its row with others while each has room.
    pub fn card(id: impl Into<String>, name: impl Into<String>, children: Vec<Node>) -> Self {
        Self {
            children,
            width: Width::Share(320.0),
            ..Self::new(
                id,
                name,
                What::Card {
                    aside: String::new(),
                },
            )
        }
    }

    /// A collapsible sidebar section containing its clickable header and optional expanded body.
    pub fn section(
        id: impl Into<String>,
        title: impl Into<String>,
        open: bool,
        open_t: f32,
        act: Act,
        body: Vec<Node>,
    ) -> Self {
        let id = id.into();
        let header = Node::new(
            format!("{id}:head"),
            title,
            What::Disclosure { open: Some(open) },
        )
        .acting(act);
        let open_t = open_t.clamp(0.0, 1.0);
        let show_body = open || open_t > 0.01;
        let mut children = Vec::with_capacity(if show_body { 1 + body.len() } else { 1 });
        children.push(header);
        if show_body {
            children.extend(body);
        }
        Self {
            children,
            ..Self::new(id, "", What::Section { open, open_t })
        }
    }

    /// A sidebar section row that opens a dialog directly rather than folding inline.
    pub fn dialog_row(
        id: impl Into<String>,
        title: impl Into<String>,
        hint: impl Into<String>,
        act: Act,
    ) -> Self {
        let id = id.into();
        let header = Node::new(id.clone(), title, What::Disclosure { open: None })
            .with_hint(hint)
            .acting(act);
        Self {
            children: vec![header],
            ..Self::new(
                format!("section:{id}"),
                "",
                What::Section {
                    open: false,
                    open_t: 0.0,
                },
            )
        }
    }

    /// A notice of something that happened, `good`, bad, or neither.
    pub fn notice(id: impl Into<String>, name: impl Into<String>, good: Option<bool>) -> Self {
        let goes_on = false;
        Self::new(id, name, What::Status { good, goes_on })
    }

    /// Nodes beside each other.
    pub fn group(id: impl Into<String>, children: Vec<Node>) -> Self {
        Self {
            children,
            ..Self::new(id, "", What::Group)
        }
    }

    /// Nodes on one line.
    pub fn bar(id: impl Into<String>, children: Vec<Node>) -> Self {
        Self {
            children,
            ..Self::new(id, "", What::Bar)
        }
    }

    /// A button.
    pub fn button(id: impl Into<String>, name: impl Into<String>, act: Act) -> Self {
        Self::new(id, name, What::Button { sub: String::new() }).acting(act)
    }

    /// A button that stays down while `on`.
    pub fn chip(id: impl Into<String>, name: impl Into<String>, on: bool, act: Act) -> Self {
        Self::new(
            id,
            name,
            What::Chip {
                on,
                sub: String::new(),
            },
        )
        .acting(act)
    }

    /// Words.
    pub fn text(id: impl Into<String>, words: impl Into<String>, prose: Prose) -> Self {
        Self::new(id, words, What::Text(prose))
    }

    /// Gives it an action.
    #[must_use]
    pub fn acting(mut self, act: Act) -> Self {
        self.act = act;
        self
    }

    /// Gives it a mark.
    #[must_use]
    pub const fn with_icon(mut self, icon: &'static str) -> Self {
        self.icon = icon;
        self
    }

    /// Gives it a hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Gives it a weight.
    #[must_use]
    pub const fn with_tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    /// Lets it share its row while each of the row has `least` pixels.
    #[must_use]
    pub const fn sharing(mut self, least: f32) -> Self {
        self.width = Width::Share(least);
        self
    }

    /// Gives it this width.
    #[must_use]
    pub const fn wide(mut self, width: Width) -> Self {
        self.width = width;
        self
    }

    /// Gives a field the words it says while it is empty.
    #[must_use]
    pub fn saying_while_empty(mut self, words: impl Into<String>) -> Self {
        if let What::Field { empty, .. } = &mut self.what {
            *empty = words.into();
        }
        self
    }

    /// Gives it a second line: a button's, a chip's, or a pick's, or the figure beside a card's title.
    #[must_use]
    pub fn with_sub(mut self, words: impl Into<String>) -> Self {
        if let What::Button { sub }
        | What::Chip { sub, .. }
        | What::Pick { sub, .. }
        | What::Card { aside: sub } = &mut self.what
        {
            *sub = words.into();
        }
        self
    }

    /// A line that takes text; Enter in it does `act`.
    pub fn field(
        id: impl Into<String>,
        name: impl Into<String>,
        text: impl Into<String>,
        act: Act,
    ) -> Self {
        let what = What::Field {
            text: text.into(),
            empty: String::new(),
            secret: false,
            lines: 1,
        };
        Self::new(id, name, what).acting(act)
    }

    /// Makes it unusable while `disabled`.
    #[must_use]
    pub const fn disabled_if(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Whether it can take the focus and be used.
    pub fn is_control(&self) -> bool {
        matches!(
            self.what,
            What::Button { .. }
                | What::Chip { .. }
                | What::Disclosure { .. }
                | What::Switch { .. }
                | What::Slider { .. }
                | What::Pick { .. }
                | What::Select { .. }
                | What::Tab { .. }
                | What::Handle { .. }
                | What::Field { .. }
        ) || (matches!(
            self.what,
            What::Item { .. } | What::Said { .. } | What::Face { .. }
        ) && self.act != Act::None)
    }

    /// The first node of the tree with this id.
    pub fn find(&self, id: &str) -> Option<&Node> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }

    /// This node without what `others` have too, or nothing where that was all of it.
    pub fn beside(mut self, others: &[Node]) -> Option<Node> {
        if others.iter().any(|other| other.find(&self.id).is_some()) {
            return None;
        }
        let had = !self.children.is_empty();
        self.children = self
            .children
            .into_iter()
            .filter_map(|child| child.beside(others))
            .collect();
        (!had || !self.children.is_empty()).then_some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_text_is_one_line_without_marks_that_reorder_it() {
        assert_eq!(
            clean("report\u{202e}gpj.exe\n\u{7}now"),
            "reportgpj.exe now"
        );
        assert_eq!(clean("한국어 نص"), "한국어 نص");
        let unseen = "\u{7}".repeat(LONGEST_TEXT * 4);
        assert_eq!(clean(&format!("{unseen}x")), "", "nor is it looked through");
        let long = clean(&"x".repeat(5_000));
        assert_eq!(long.chars().count(), LONGEST_TEXT);
        assert!(long.ends_with('\u{2026}'));
    }
}
