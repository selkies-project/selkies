/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A window's controls as Windows' UI Automation tells them, in the terms of [`Element`].
//!
//! UI Automation numbers what a control is and says apart from that what can be done with it, so
//! [`element`] names it by both: a button that keeps its state is a toggle button, a group that
//! can be pressed a button, a document that takes text a text field. The names are the ones the
//! outline knows from the accessibility bus, whose reader the rest of the crate shares. Every
//! rectangle comes in the screen's pixels already, so nothing is placed.
//!
//! [`read`] walks a tree of [`Source`]'s: only into what shows, no further than a budget of
//! controls and of time, since a page can hold many thousands of them and a program can answer
//! slowly. What was read by then is the answer, and says that it is a part. The text of a control
//! is asked for apart from everything else, and never of a password's: whether it is one is known
//! before.
//!
//! Nothing here calls Windows (`uia_win` does), so it is tested on every platform.

use crate::element::{Element, Rect, States};

/// The most characters read of a control's text.
pub const TEXT_LIMIT: usize = 400;

/// The deepest a tree is followed.
const DEPTH_LIMIT: usize = 48;

/// What stands at the end of a tree whose program was too slow for the rest.
const CUT: &str = "(the program answered too slowly to read the rest of this window)";

/// What UI Automation says of one control in one answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    /// The control type's number (`UIA_ButtonControlTypeId` and its like).
    pub kind: i32,
    pub name: String,
    /// What a tool tip would say, for a control without a name.
    pub help: String,
    pub enabled: bool,
    pub focused: bool,
    pub offscreen: bool,
    pub password: bool,
    /// It can be pressed (the invoke pattern).
    pub invokes: bool,
    /// It takes text: a value or a text that is not read-only.
    pub takes_text: bool,
    /// Whether it is on, off, or neither (0, 1, 2), for one that keeps such a state.
    pub toggle: Option<i32>,
    /// For one that can be selected among others.
    pub selected: Option<bool>,
    /// Collapsed, expanded, partly expanded, or a leaf (0 to 3), for one that opens.
    pub expand: Option<i32>,
    /// A number it holds, for a slider or a progress bar.
    pub number: Option<f64>,
    pub bounds: Rect,
}

/// The tree of a window, as a program answers for it.
pub trait Source {
    type Item;
    /// What the control is; `None` once it is gone.
    fn node(&self, item: &Self::Item) -> Option<Node>;
    fn children(&self, item: &Self::Item) -> Vec<Self::Item>;
    /// The start of the text it holds, [`TEXT_LIMIT`] characters where that can be said.
    fn text(&self, item: &Self::Item) -> Option<String>;
    /// Its value, which is the address for a link.
    fn value(&self, item: &Self::Item) -> Option<String>;
    /// Whether the time for the read is over.
    fn late(&self) -> bool;
}

/// The control types, by their numbers.
mod kind {
    pub const BUTTON: i32 = 50000;
    pub const COMBO_BOX: i32 = 50003;
    pub const EDIT: i32 = 50004;
    pub const HYPERLINK: i32 = 50005;
    pub const IMAGE: i32 = 50006;
    pub const MENU_ITEM: i32 = 50011;
    pub const PROGRESS_BAR: i32 = 50012;
    pub const SCROLL_BAR: i32 = 50014;
    pub const SLIDER: i32 = 50015;
    pub const SPINNER: i32 = 50016;
    pub const TEXT: i32 = 50020;
    pub const CUSTOM: i32 = 50025;
    pub const GROUP: i32 = 50026;
    pub const DOCUMENT: i32 = 50030;
    pub const PANE: i32 = 50033;
}

/// The role of every control type from [`kind::BUTTON`] on, before what can be done with the
/// control changes it.
const ROLES: [&str; 41] = [
    "button",
    "calendar",
    "check box",
    "combo box",
    "entry",
    "link",
    "image",
    "list item",
    "list",
    "popup menu",
    "menu bar",
    "menu item",
    "progress bar",
    "radio button",
    "scroll bar",
    "slider",
    "spin button",
    "status bar",
    "page tab list",
    "page tab",
    "label",
    "tool bar",
    "tool tip",
    "tree",
    "tree item",
    "panel",
    "grouping",
    "scroll bar",
    "table",
    "list item",
    "document web",
    "push button menu",
    "window",
    "panel",
    "header",
    "column header",
    "table",
    "title bar",
    "separator",
    "panel",
    "tool bar",
];

/// The role a control is written with.
fn role(node: &Node) -> &'static str {
    match node.kind {
        kind::EDIT if node.password => "password text",
        kind::DOCUMENT if node.takes_text => "text",
        kind::BUTTON if node.toggle.is_some() => "toggle button",
        kind::MENU_ITEM if node.toggle.is_some() => "check menu item",
        kind::PANE | kind::GROUP | kind::CUSTOM if node.invokes => "button",
        kind::IMAGE if node.invokes => "icon",
        other => other
            .checked_sub(kind::BUTTON)
            .and_then(|at| usize::try_from(at).ok())
            .and_then(|at| ROLES.get(at))
            .copied()
            .unwrap_or("unknown"),
    }
}

/// Whether the control holds text worth a call of its own; a password's is never asked for.
fn holds_text(node: &Node) -> bool {
    let known = matches!(
        node.kind,
        kind::EDIT | kind::COMBO_BOX | kind::SPINNER | kind::HYPERLINK
    );
    !node.password && (node.takes_text || known)
}

/// Whether what lies in the control is only what it is drawn with, or its text again.
fn whole(node: &Node) -> bool {
    matches!(
        node.kind,
        kind::EDIT | kind::PROGRESS_BAR | kind::SCROLL_BAR | kind::SLIDER | kind::TEXT
    )
}

/// One control without what it holds. `text` answers for the control's text where it is asked.
fn element(node: &Node, text: impl FnOnce() -> Option<String>) -> Element {
    let role = role(node);
    let name = if node.name.trim().is_empty() {
        &node.help
    } else {
        &node.name
    };
    // A label's name is its text.
    let held = (holds_text(node) && node.kind != kind::TEXT)
        .then(text)
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.chars().take(TEXT_LIMIT).collect::<String>());
    let (target, held) = if node.kind == kind::HYPERLINK {
        (held, None)
    } else {
        let number = node.number.map(|number| {
            let rounded = (number * 100.0).round() / 100.0;
            rounded.to_string()
        });
        (None, held.or(number))
    };
    let on = node.toggle == Some(1);
    Element {
        role: role.to_string(),
        name: name.clone(),
        text: held,
        target,
        states: States {
            showing: !node.offscreen,
            enabled: node.enabled,
            focused: node.focused,
            checked: on && role != "toggle button",
            pressed: on && role == "toggle button",
            selected: node.selected == Some(true),
            expandable: node.expand.is_some_and(|state| state != 3),
            expanded: matches!(node.expand, Some(1 | 2)),
            editable: node.takes_text,
        },
        bounds: (node.bounds.w > 0 && node.bounds.h > 0).then_some(node.bounds),
        children: Vec::new(),
    }
}

/// The tree under `root`, of at most `budget` controls; `None` where the window is gone.
pub fn read<S: Source>(source: &S, root: &S::Item, budget: usize) -> Option<Element> {
    let mut left = budget.max(1);
    let mut cut = false;
    let mut tree = walk(source, root, 0, &mut left, &mut cut)?;
    if cut {
        tree.children.push(Element {
            role: "label".to_string(),
            name: CUT.to_string(),
            ..Element::default()
        });
    }
    Some(tree)
}

/// One control and what shows beneath it; `None` for one that does not show.
fn walk<S: Source>(
    source: &S,
    item: &S::Item,
    depth: usize,
    left: &mut usize,
    cut: &mut bool,
) -> Option<Element> {
    if *left == 0 {
        return None;
    }
    let node = source.node(item)?;
    if depth > 0 && node.offscreen {
        return None;
    }
    *left -= 1;
    let mut found = element(&node, || match node.kind {
        kind::HYPERLINK => source.value(item),
        _ => source.text(item),
    });
    if depth < DEPTH_LIMIT && !whole(&node) {
        for child in source.children(item) {
            if *left == 0 {
                break;
            }
            if source.late() {
                *cut = true;
                break;
            }
            found
                .children
                .extend(walk(source, &child, depth + 1, left, cut));
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::outline::{Marks, Options, write};

    struct Item {
        node: Node,
        text: &'static str,
        children: Vec<Item>,
    }

    /// A program that answers from a tree, `answers` times.
    struct Program {
        answers: Cell<usize>,
        /// The controls whose text was asked for.
        asked: RefCell<Vec<String>>,
    }

    impl Program {
        fn patient() -> Self {
            Self {
                answers: Cell::new(usize::MAX),
                asked: RefCell::default(),
            }
        }
    }

    impl<'a> Source for &'a Program {
        type Item = &'a Item;
        fn node(&self, item: &&'a Item) -> Option<Node> {
            self.answers.set(self.answers.get().saturating_sub(1));
            Some(item.node.clone())
        }
        fn children(&self, item: &&'a Item) -> Vec<&'a Item> {
            item.children.iter().collect()
        }
        fn text(&self, item: &&'a Item) -> Option<String> {
            self.asked.borrow_mut().push(item.node.name.clone());
            Some(item.text.to_string())
        }
        fn value(&self, item: &&'a Item) -> Option<String> {
            Some(item.text.to_string())
        }
        fn late(&self) -> bool {
            self.answers.get() == 0
        }
    }

    fn item(kind: i32, name: &str, children: Vec<Item>) -> Item {
        Item {
            node: Node {
                kind,
                name: name.to_string(),
                enabled: true,
                bounds: Rect {
                    x: -1900,
                    y: 40,
                    w: 20,
                    h: 20,
                },
                ..Node::default()
            },
            text: "",
            children,
        }
    }

    fn outline(root: &Item, source: &Program) -> String {
        let tree = read(&source, &root, 100).unwrap();
        let clip = Rect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let options = Options {
            marks: Marks::Points,
            clip,
            covered: &|_, _| false,
            lines: 100,
        };
        write(&tree, &options).text
    }

    #[test]
    fn a_window_reads_as_one_on_the_bus_does() {
        let mut save = item(kind::BUTTON, "", vec![]);
        save.node.help = "Save".into();
        let mut bold = item(kind::BUTTON, "Bold", vec![]);
        bold.node.toggle = Some(1);
        let mut wrap = item(kind::MENU_ITEM, "Word wrap", vec![]);
        wrap.node.toggle = Some(1);
        let mut body = item(kind::DOCUMENT, "Text editor", vec![]);
        (body.node.takes_text, body.node.focused, body.text) = (true, true, "Dear all");
        let mut link = item(kind::HYPERLINK, "Help", vec![]);
        link.text = "https://example.com/";
        let thumb = item(50027, "Position", vec![]);
        let mut volume = item(kind::SLIDER, "Volume", vec![thumb]);
        volume.node.number = Some(33.333);
        let mut open = item(50024, "Documents", vec![]);
        (open.node.expand, open.node.selected) = (Some(0), Some(true));
        let mut hidden = item(kind::BUTTON, "Scrolled away", vec![]);
        hidden.node.offscreen = true;
        let pane = item(kind::PANE, "", vec![save, bold, wrap, body]);
        let root = item(50032, "App", vec![pane, link, volume, open, hidden]);
        assert_eq!(
            outline(&root, &Program::patient()),
            "button \"Save\" @-1890,50\n\
             toggle button \"Bold\" [pressed] @-1890,50\n\
             check menu item \"Word wrap\" [checked] @-1890,50\n\
             text \"Text editor\" =\"Dear all\" [focused] @-1890,50\n\
             link \"Help\" -> https://example.com/ @-1890,50\n\
             slider \"Volume\" =\"33.33\" @-1890,50\n\
             tree item \"Documents\" [selected, collapsed] @-1890,50\n"
        );
    }

    #[test]
    fn the_text_of_a_password_is_never_asked_for() {
        let mut password = item(kind::EDIT, "Password", vec![]);
        (password.node.password, password.node.takes_text) = (true, true);
        password.text = "hunter2";
        let mut user = item(kind::EDIT, "User", vec![]);
        user.text = "me";
        let root = item(50032, "Log in", vec![password, user]);
        let program = Program::patient();
        assert_eq!(
            outline(&root, &program),
            "password text \"Password\" @-1890,50\nentry \"User\" =\"me\" @-1890,50\n"
        );
        assert_eq!(*program.asked.borrow(), ["User"]);
    }

    #[test]
    fn a_control_is_named_by_what_can_be_done_with_it() {
        let named = |kind: i32, with: fn(&mut Node)| {
            let mut node = Node {
                kind,
                ..Node::default()
            };
            with(&mut node);
            role(&node)
        };
        assert_eq!(named(kind::PANE, |_| {}), "panel");
        assert_eq!(named(kind::PANE, |n| n.invokes = true), "button");
        assert_eq!(named(kind::IMAGE, |n| n.invokes = true), "icon");
        assert_eq!(named(kind::DOCUMENT, |_| {}), "document web");
        assert_eq!(named(50009, |_| {}), "popup menu");
        assert_eq!(named(50040, |_| {}), "tool bar");
        assert_eq!(named(0, |_| {}), "unknown");
        assert_eq!(named(60000, |_| {}), "unknown");
    }

    #[test]
    fn a_read_ends_at_its_budget_and_in_time() {
        let buttons = |n: i32| (0..n).map(|i| item(kind::BUTTON, &format!("B{i}"), vec![]));
        let root = item(50032, "App", buttons(10).collect());
        let tree = read(&&Program::patient(), &&root, 4).unwrap();
        assert_eq!(tree.count(), 4);
        let slow = Program {
            answers: Cell::new(4),
            asked: RefCell::default(),
        };
        let tree = read(&&slow, &&root, 100).unwrap();
        assert_eq!(tree.children.len(), 4, "three buttons and why no more");
        assert_eq!(tree.children[3].name, CUT);
    }

    #[test]
    fn a_long_text_is_cut_and_an_empty_one_left_out() {
        let node = Node {
            kind: kind::EDIT,
            ..Node::default()
        };
        let long = element(&node, || Some("é".repeat(1000)));
        assert_eq!(long.text.unwrap().chars().count(), TEXT_LIMIT);
        assert_eq!(element(&node, || Some("  ".into())).text, None);
        assert_eq!(element(&node, || None).bounds, None);
    }
}
