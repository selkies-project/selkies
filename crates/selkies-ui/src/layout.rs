/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Placing a tree: how tall each node is at a width, and where it goes.
//!
//! Nodes go down a column. Neighbors that share a row ([`Width::Share`]) stand beside each other,
//! as many as have room, at one width and one height; cards stand in columns instead, each under
//! the shortest one so far, so that a tall card leaves no hole beside a short one. [`Flow::height`]
//! and [`Flow::place`] are the only code that knows how large anything is; both walk the rows
//! [`Flow::rows`] makes, so what is measured is what is placed. In a language written from the
//! right, [`Scene::mirror`] turns the finished scene over.

use crate::font::{self, Face};
use crate::input::DisplayMetrics;
use crate::look::{Cards, Look, Track};
use crate::tree::{Node, Prose, What, Width};

/// A rectangle: left, top, width, height.
pub type Rect = [f32; 4];

/// A node in its place, without its children, which have places of their own.
#[derive(Clone, Debug)]
pub struct Placed {
    /// The node.
    pub node: Node,
    /// Where it is.
    pub rect: Rect,
    /// What of it shows: the scrolling region it is in.
    pub clip: Option<Rect>,
    /// How deep it is in the tree, which says what is in what.
    pub depth: u8,
}

/// What a part of the interface stands on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ground {
    /// A panel.
    Panel,
    /// A bar along an edge.
    Bar,
    /// The whole window.
    Page,
    /// A dialog, with what is under it dimmed.
    Dialog,
    /// A list or notice over everything.
    Popup,
    /// Nothing of its own.
    Bare,
}

/// A region that scrolls.
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    /// Its name, which its position is kept by.
    pub id: &'static str,
    /// What of it shows.
    pub view: Rect,
    /// How tall all of it is.
    pub height: f32,
}

/// One part of the interface: what it stands on and what is on it.
#[derive(Clone, Debug)]
pub struct Part {
    /// Its name in the program.
    pub id: &'static str,
    /// Where it is.
    pub rect: Rect,
    /// What it stands on.
    pub ground: Ground,
    /// What is on it, a node before what is in it.
    pub items: Vec<Placed>,
    /// Its regions that scroll.
    pub areas: Vec<Area>,
}

impl Part {
    /// An empty part.
    pub const fn new(id: &'static str, rect: Rect, ground: Ground) -> Self {
        Self {
            id,
            rect,
            ground,
            items: Vec::new(),
            areas: Vec::new(),
        }
    }
}

/// Everything there is to see, from the back to the front.
#[derive(Clone, Debug, Default)]
pub struct Scene {
    /// The parts.
    pub parts: Vec<Part>,
    /// How many of the first parts are covered: a dialog or a list over them has the input.
    pub covered: usize,
}

/// Whether a point is in a rectangle.
pub fn contains(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect[0] && y >= rect[1] && x < rect[0] + rect[2] && y < rect[1] + rect[3]
}

/// The overlap of two rectangles, or an empty rectangle when they do not meet.
fn intersect_rect(a: Rect, b: Rect) -> Rect {
    let left = a[0].max(b[0]);
    let top = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    [left, top, (right - left).max(0.0), (bottom - top).max(0.0)]
}

/// Where the words of a notice begin, and its buttons under them, beside the bar at its edge.
pub(crate) const BESIDE_BAR: f32 = 22.0;

/// How far around the handle a press still reaches it, in logical pixels.
const HANDLE_ROOM: f32 = 2.0;

impl Placed {
    /// Whether a point is on it where it shows.
    pub fn is_at(&self, x: f32, y: f32) -> bool {
        let [left, top, w, h] = self.rect;
        // The handle is drawn slim, and what lies beside it is the desktop's.
        let room = if matches!(self.node.what, What::Handle { .. }) {
            HANDLE_ROOM
        } else {
            0.0
        };
        contains(
            [left - room, top - room, w + room * 2.0, h + room * 2.0],
            x,
            y,
        ) && self.clip.is_none_or(|clip| contains(clip, x, y))
    }
}

impl Scene {
    /// Every node in reading order, those under a cover included.
    pub fn items(&self) -> impl Iterator<Item = &Placed> {
        self.parts.iter().flat_map(|part| &part.items)
    }

    /// The nodes that can be reached: those of the parts nothing covers.
    pub fn open(&self) -> impl DoubleEndedIterator<Item = &Placed> {
        self.parts[self.covered..]
            .iter()
            .flat_map(|part| &part.items)
    }

    /// The node with this id, the one in front first.
    pub fn find(&self, id: &str) -> Option<&Placed> {
        self.parts
            .iter()
            .rev()
            .flat_map(|part| &part.items)
            .find(|item| item.node.id == id)
    }

    /// The control a press at a point reaches.
    pub fn control_at(&self, x: f32, y: f32) -> Option<&Placed> {
        self.topmost(x, y, Node::is_control)
    }

    /// The graph at a point, and how far along it the point is, from 0 to 1.
    pub fn graph_at(&self, x: f32, y: f32) -> Option<(String, f32)> {
        let on = self.topmost(x, y, |node| matches!(node.what, What::Graph { .. }))?;
        let share = (x - on.rect[0]) / on.rect[2].max(1.0);
        // By steps no finer than its points, so that not every move draws it anew.
        Some((
            on.node.id.clone(),
            (share.clamp(0.0, 1.0) * 120.0).floor() / 120.0,
        ))
    }

    /// What is on top at a point of what `wanted` holds for.
    fn topmost(&self, x: f32, y: f32, wanted: impl Fn(&Node) -> bool) -> Option<&Placed> {
        for part in self.parts[self.covered..].iter().rev() {
            if let Some(hit) = part
                .items
                .iter()
                .rev()
                .find(|item| wanted(&item.node) && item.is_at(x, y))
            {
                return Some(hit);
            }
            if part.ground != Ground::Bare && contains(part.rect, x, y) {
                return None;
            }
        }
        None
    }

    /// The part a point is on, of those nothing covers.
    pub fn part_at(&self, x: f32, y: f32) -> Option<&Part> {
        self.parts[self.covered..].iter().rev().find(|part| {
            if part.ground == Ground::Bare {
                part.items
                    .iter()
                    .any(|item| item.node.is_control() && item.is_at(x, y))
            } else {
                contains(part.rect, x, y)
            }
        })
    }

    /// The scrolling region a point is in.
    pub fn area_at(&self, x: f32, y: f32) -> Option<&Area> {
        self.part_at(x, y)?
            .areas
            .iter()
            .find(|area| contains(area.view, x, y))
    }

    /// The scrolling region a node is in.
    pub fn area_of(&self, id: &str) -> Option<&Area> {
        let part = self
            .parts
            .iter()
            .rev()
            .find(|part| part.items.iter().any(|item| item.node.id == id))?;
        let clip = part.items.iter().find(|item| item.node.id == id)?.clip?;
        part.areas.iter().find(|area| area.view == clip)
    }

    /// Turns the scene over from left to right within a window of `metrics`.
    pub fn mirror(&mut self, metrics: &DisplayMetrics) {
        let width = metrics.width as f32;
        let turn = |rect: &mut Rect| rect[0] = width - rect[0] - rect[2];
        for part in &mut self.parts {
            turn(&mut part.rect);
            part.areas.iter_mut().for_each(|area| turn(&mut area.view));
            for item in &mut part.items {
                turn(&mut item.rect);
                if let Some(clip) = &mut item.clip {
                    turn(clip);
                }
            }
        }
    }
}

/// Whether what can be done about a notice stands at the end of its line, rather than below it.
const fn is_beside(node: &Node) -> bool {
    matches!(node.width, Width::Own(_))
}

/// How much of a card's width its cover takes at most.
const COVER_MOST: f32 = 0.4;

/// How far in the words of a [`Prose::Quote`] stand, for the line beside them.
pub(crate) const QUOTE_BAR: f32 = 12.0;

/// How many of the nodes are words before the first that is not.
fn words_first(nodes: &[Node]) -> usize {
    let words = |node: &&Node| matches!(node.what, What::Text(_));
    nodes.iter().take_while(words).count()
}

/// The nodes from one to another that stand in one row, and how wide each is.
struct Row {
    from: usize,
    to: usize,
    width: f32,
}

/// The size of a name too long for one line of its button.
pub(crate) const SMALL_NAME: f32 = 11.5;
/// The margin of a button at either side.
pub(crate) const BUTTON_PAD: f32 = 10.0;
/// How far apart the lines of a name of Classic's are.
pub(crate) const LABEL_LINE: f32 = 17.0;
/// The most lines the name of a switch takes. The longest has three in the narrowest panel.
pub(crate) const NAME_LINES: usize = 4;

/// The lines `words` take in `width`, no more than `most`; the last one is cut short to fit. A word
/// longer than a line, as an address is, goes on in the next.
pub fn lines(face: Face, size: f32, words: &str, width: f32, most: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    let fits = |text: &str| font::measure_text(face, size, text).0 <= width;
    // Chinese and Japanese break between any two characters, the others at their spaces.
    for word in words.split_inclusive(|c: char| c == ' ' || ('\u{3000}'..='\u{9fff}').contains(&c))
    {
        if !line.is_empty() && !fits(&format!("{line}{}", word.trim_end())) {
            out.push(std::mem::take(&mut line));
            if out.len() == most {
                let last = format!("{}{word}\u{2026}", out[most - 1]);
                out[most - 1] = font::fit_text(face, size, &last, width);
                return out;
            }
        }
        let mut rest = word;
        while line.is_empty() && out.len() + 1 < most && !fits(rest.trim_end()) {
            let (head, tail) = rest.split_at(font::fitting(face, size, rest, width));
            out.push(head.to_owned());
            rest = tail;
        }
        line.push_str(rest);
    }
    if !line.trim().is_empty() || out.is_empty() {
        out.push(if fits(line.trim_end()) {
            line
        } else {
            font::fit_text(face, size, &line, width)
        });
    }
    out.iter_mut()
        .for_each(|line| line.truncate(line.trim_end().len()));
    out
}

/// The lines of a listing in `width`, broken by the count of their characters: letters of an even
/// width need no measuring, of which thousands of lines have too many. An East Asian one is two wide.
pub(crate) fn listed(text: &str, size: f32, width: f32) -> impl Iterator<Item = &str> {
    let most = (width / font::measure_text(Face::Mono, size, "0").0).max(2.0) as usize;
    text.lines().flat_map(move |line| {
        let mut rest = Some(line);
        std::iter::from_fn(move || {
            let left = rest?;
            let mut taken = 0;
            let end = left.char_indices().find(|(_, c)| {
                taken += if *c < '\u{1100}' { 1 } else { 2 };
                taken > most
            });
            let (head, tail) = left.split_at(end.map_or(left.len(), |(at, _)| at));
            rest = (!tail.is_empty()).then_some(tail);
            Some(head)
        })
    })
}

/// How many lines of what somebody wrote are shown at most: as many as the longest one takes in a
/// narrow window.
pub const MOST_SAID: usize = 40;

/// Places nodes of one look.
pub struct Flow<'a> {
    /// The look they are placed in.
    pub look: &'a Look,
    /// What has been placed.
    pub out: Vec<Placed>,
    /// The scrolling region they are in.
    pub clip: Option<Rect>,
    /// How deep the next node is.
    depth: u8,
}

impl<'a> Flow<'a> {
    /// Places nodes of `look`.
    pub const fn new(look: &'a Look) -> Self {
        Self {
            look,
            out: Vec::new(),
            clip: None,
            depth: 0,
        }
    }

    /// How narrow a node that shares a row may be: a button has its words whole in any language.
    pub(crate) fn least(&self, node: &Node) -> f32 {
        let Width::Share(least) = node.width else {
            return 0.0;
        };
        let words = match &node.what {
            What::Button { sub } | What::Chip { sub, .. } | What::Pick { sub, .. }
                if sub.is_empty() =>
            {
                let (body, room) = (self.look.body(), |room| self.look.px(room));
                if node.icon.is_empty() {
                    self.words(&node.name, body) + room(14.0)
                } else if self.look.control() >= room(44.0) {
                    // A tall button has its mark over the words, which are smaller there.
                    self.words(&node.name, room(11.0)) + 7.0
                } else {
                    self.words(&node.name, body) + room(38.0)
                }
            }
            What::Pick { sub, .. } => {
                let mark = if node.icon.is_empty() { 24.0 } else { 52.0 };
                let name = self.words(&node.name, self.look.body());
                let about = font::measure_text(Face::Regular, self.look.small(), sub).0;
                name.max(about) + self.look.px(mark)
            }
            What::Meter { value, .. } => {
                let small = self.look.small();
                let name = font::measure_text(Face::Regular, small, &node.name).0;
                name + font::measure_text(Face::MonoBold, small, value).0 + self.look.gap()
            }
            What::Figure { .. } => {
                if self.look.shell == crate::contract::UiShellId::Classic {
                    0.0
                } else {
                    let name = self.look.case(&node.name);
                    font::measure_text(Face::Regular, self.look.small(), &name).0
                        + self.look.px(20.0)
                }
            }
            _ => 0.0,
        };
        self.look.px(least).max(words)
    }

    /// How wide a button's words are at their widest.
    fn words(&self, name: &str, size: f32) -> f32 {
        font::measure_text(Face::Bold, size, &self.look.case(name)).0
    }

    /// Splits nodes into the rows they stand in at `width`.
    fn rows(&self, nodes: &[Node], width: f32) -> Vec<Row> {
        let gap = self.look.gap();
        let mut rows = Vec::new();
        let mut from = 0;
        while from < nodes.len() {
            let abreast = nodes[from..]
                .iter()
                .take_while(|node| node.width == Width::Abreast)
                .count();
            if abreast > 0 {
                let n = abreast as f32;
                rows.push(Row {
                    from,
                    to: from + abreast,
                    width: (width - gap * (n - 1.0)) / n,
                });
                from += abreast;
                continue;
            }
            let run = nodes[from..]
                .iter()
                .take_while(|node| matches!(node.width, Width::Share(_)))
                .count();
            if run == 0 {
                rows.push(Row {
                    from,
                    to: from + 1,
                    width,
                });
                from += 1;
                continue;
            }
            let widest = nodes[from..from + run]
                .iter()
                .map(|node| self.least(node))
                .fold(1.0, f32::max);
            let fit = (((width + gap) / (widest + gap)) as usize).max(1);
            if nodes[from..from + run]
                .iter()
                .all(|node| matches!(node.what, What::Face { .. }))
            {
                // A picture is no larger for having its row to itself.
                let wide = (width - gap * (fit as f32 - 1.0)) / fit as f32;
                rows.extend((from..from + run).step_by(fit).map(|start| Row {
                    from: start,
                    to: (start + fit).min(from + run),
                    width: wide,
                }));
                from += run;
                continue;
            }
            let most = fit.min(run);
            let count = run.div_ceil(most);
            let each = run.div_ceil(count);
            for start in (from..from + run).step_by(each) {
                let to = (start + each).min(from + run);
                let n = (to - start) as f32;
                rows.push(Row {
                    from: start,
                    to,
                    width: (width - gap * (n - 1.0)) / n,
                });
            }
            from += run;
        }
        rows
    }

    /// How many columns cards stand in at `width`, or none where the nodes are not all cards.
    fn columns(&self, nodes: &[Node], width: f32) -> Option<usize> {
        let cards = nodes
            .iter()
            .filter(|node| matches!(node.width, Width::Share(_)))
            .count();
        let least = nodes
            .iter()
            .filter_map(|node| match (&node.what, node.width) {
                (What::Card { .. }, Width::Share(least)) => Some(self.look.px(least)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if cards < 2 || least.len() != cards {
            return None;
        }
        let widest = least.into_iter().fold(1.0, f32::max);
        let gap = self.gap_between(nodes);
        let count = (((width + gap) / (widest + gap)) as usize).clamp(1, cards);
        (count > 1).then_some(count)
    }

    /// The gap between two of these nodes that stand under each other.
    fn gap_between(&self, nodes: &[Node]) -> f32 {
        let cards = nodes
            .iter()
            .any(|node| matches!(node.what, What::Card { .. }));
        self.look.gap()
            * if cards && self.look.cards == Cards::Headed {
                2.0
            } else if cards {
                1.4
            } else {
                1.0
            }
    }

    /// How tall nodes are, one under another at `width`.
    pub fn stack_height(&self, nodes: &[Node], width: f32) -> f32 {
        let gap = self.gap_between(nodes);
        if let Some(count) = self.columns(nodes, width) {
            return self.in_columns(nodes, width, count).1;
        }
        let rows = self.rows(nodes, width);
        let heights: f32 = rows.iter().map(|row| self.row_height(nodes, row)).sum();
        heights + gap * rows.len().saturating_sub(1) as f32
    }

    /// The lines Classic writes the name of a button without a mark on where it is too long for one:
    /// none where it is not.
    pub(crate) fn button_lines(look: &Look, node: &Node, width: f32) -> Vec<String> {
        let room = width - look.px(BUTTON_PAD) * 1.2;
        let name = look.case(&node.name);
        // As wide as it is while it is on.
        if font::measure_text(Face::Bold, look.body(), &name).0 <= room {
            return Vec::new();
        }
        lines(Face::Bold, look.px(SMALL_NAME), &name, room, 3)
    }

    /// The lines Classic writes the name of a slider, a list, a shortcut or a section on.
    pub(crate) fn label_lines(look: &Look, node: &Node, width: f32) -> Vec<String> {
        let (face, size, room) = match &node.what {
            What::Slider { value, .. } => {
                // The figure's place is one for all it comes to, so that a drag moves nothing.
                let figure = font::measure_text(Face::MonoBold, look.body(), value).0;
                let room = width - figure.max(look.px(56.0)) - look.gap();
                (Face::Bold, look.body(), room)
            }
            What::Select { .. } => (Face::Bold, look.body(), width),
            What::Disclosure { .. } => {
                let (size, room) = (look.px(12.5), width - look.px(52.0));
                return lines(
                    Face::Bold,
                    size,
                    &node.name.to_uppercase(),
                    room,
                    NAME_LINES,
                );
            }
            _ => (Face::Regular, look.px(13.0), width),
        };
        lines(face, size, &node.name, room.max(1.0), NAME_LINES)
    }

    /// How much taller the lines of Classic's name make what they are of, one line being its own.
    pub(crate) fn label_more(look: &Look, node: &Node, width: f32) -> f32 {
        let more = Self::label_lines(look, node, width).len().saturating_sub(1);
        more as f32 * look.px(LABEL_LINE)
    }

    /// Whether the figure of a meter of Classic's is short enough to stand beside its bar, as a share
    /// is and an amount of memory is not.
    pub(crate) fn is_beside_meter(look: &Look, value: &str) -> bool {
        font::measure_text(Face::Mono, look.px(11.5), value).0 <= look.px(38.0)
    }

    /// How wide each node of a row is: tabs and what stands abreast have the room of their names, and all
    /// else shares alike.
    fn widths(&self, nodes: &[Node], row: &Row) -> Vec<f32> {
        let nodes = &nodes[row.from..row.to];
        if nodes.iter().all(|node| node.width == Width::Abreast) {
            let names = nodes
                .iter()
                .map(|node| self.words(&node.name, self.look.body()) + self.look.px(13.0));
            let names: Vec<f32> = names.collect();
            let (all, room) = (names.iter().sum::<f32>(), row.width * nodes.len() as f32);
            let (less, more) = if all > room {
                (room / all, 0.0)
            } else {
                (1.0, (room - all) / nodes.len() as f32)
            };
            return names.into_iter().map(|name| name * less + more).collect();
        }
        let alike = vec![row.width; nodes.len()];
        if !nodes
            .iter()
            .all(|node| matches!(node.what, What::Tab { .. }))
        {
            return alike;
        }
        let marked = self.look.marked_tabs || row.width < self.look.px(84.0);
        let size = if marked {
            self.look.px(11.0)
        } else {
            self.look.body()
        };
        let names = nodes.iter().map(|node| self.words(&node.name, size) + 8.0);
        let names: Vec<f32> = names.collect();
        let spare =
            (row.width * nodes.len() as f32 - names.iter().sum::<f32>()) / nodes.len() as f32;
        if spare < 0.0 || names.iter().all(|name| *name <= row.width) {
            return alike;
        }
        names.into_iter().map(|name| name + spare).collect()
    }

    /// How wide the name of a row of Classic's figures is, before its value.
    pub(crate) fn stat_label(look: &Look, node: &Node) -> f32 {
        font::measure_text(Face::Regular, look.px(10.5), &node.name.to_uppercase()).0 + look.px(5.0)
    }

    /// The lines of such a row's value and of what explains it. A value that has no room beside its name
    /// begins under it, after an empty line.
    pub(crate) fn stat_lines(look: &Look, node: &Node, width: f32) -> (Vec<String>, Vec<String>) {
        let What::Line { value, .. } = &node.what else {
            return (Vec::new(), Vec::new());
        };
        let room = (width - look.px(20.0)).max(1.0);
        let beside = room - Self::stat_label(look, node);
        let size = look.px(12.5);
        let value = if font::measure_text(Face::Bold, size, value).0 <= beside {
            vec![value.clone()]
        } else {
            let mut all = vec![String::new()];
            all.extend(lines(Face::Bold, size, value, room, 4));
            all
        };
        let detail = if node.hint.is_empty() {
            Vec::new()
        } else {
            lines(Face::Regular, look.px(11.0), &node.hint, room, 6)
        };
        (value, detail)
    }

    /// The lines the name of one of Classic's tiles takes in `width`.
    pub(crate) fn tile_lines(look: &Look, node: &Node, width: f32) -> Vec<String> {
        let room = (width - look.px(14.0)).max(1.0);
        lines(Face::Regular, look.px(11.0), &node.name, room, 3)
    }

    /// Whether a figure has no room on the line of its name.
    pub(crate) fn is_folded(look: &Look, node: &Node, width: f32) -> bool {
        let What::Line { value, good } = &node.what else {
            return false;
        };
        let mark = if good.is_some() { look.px(14.0) } else { 0.0 };
        let name = font::measure_text(Face::Regular, look.body(), &node.name).0;
        let value = font::measure_text(Face::Mono, look.body(), value).0;
        name + value + look.gap() + mark > width
    }

    /// The height of a row: that of its tallest.
    fn row_height(&self, nodes: &[Node], row: &Row) -> f32 {
        nodes[row.from..row.to]
            .iter()
            .map(|node| self.height(node, row.width))
            .fold(0.0, f32::max)
    }

    /// Where each node goes when cards stand in columns, and how tall all of it is. A node that
    /// takes the whole width starts below every column.
    fn in_columns(&self, nodes: &[Node], width: f32, count: usize) -> (Vec<Rect>, f32) {
        let gap = self.gap_between(nodes);
        let each = (width - gap * (count - 1) as f32) / count as f32;
        let mut ends = vec![0.0_f32; count];
        let mut places = Vec::with_capacity(nodes.len());
        for node in nodes {
            if node.width == Width::Full {
                let top = ends.iter().copied().fold(0.0, f32::max);
                let height = self.height(node, width);
                places.push([0.0, top, width, height]);
                ends.fill(top + height + gap);
                continue;
            }
            let height = self.height(node, each);
            let at = (0..count)
                .min_by(|&a, &b| ends[a].total_cmp(&ends[b]))
                .unwrap_or(0);
            places.push([(each + gap) * at as f32, ends[at], each, height]);
            ends[at] += height + gap;
        }
        (
            places,
            (ends.into_iter().fold(0.0, f32::max) - gap).max(0.0),
        )
    }

    /// Places nodes one under another from `(x, y)` down, and returns how tall they are.
    pub fn stack(&mut self, nodes: Vec<Node>, x: f32, y: f32, width: f32) -> f32 {
        if let Some(count) = self.columns(&nodes, width) {
            let (places, height) = self.in_columns(&nodes, width, count);
            for (node, place) in nodes.into_iter().zip(places) {
                self.place(node, [x + place[0], y + place[1], place[2], place[3]]);
            }
            return height;
        }
        let gap = self.gap_between(&nodes);
        let rows = self.rows(&nodes, width);
        let mut top = y;
        let widths: Vec<_> = rows.iter().map(|row| self.widths(&nodes, row)).collect();
        let mut nodes = nodes.into_iter();
        let heights: Vec<f32> = rows
            .iter()
            .map(|row| {
                self.row_height(
                    nodes.as_slice(),
                    &Row {
                        from: row.from,
                        to: row.to,
                        width: row.width,
                    },
                )
            })
            .collect();
        for ((row, height), widths) in rows.iter().zip(heights).zip(widths) {
            let mut left = x;
            for (node, wide) in nodes.by_ref().take(row.to - row.from).zip(widths) {
                self.place(node, [left, top, wide, height]);
                left += wide + self.look.gap();
            }
            top += height + gap;
        }
        (top - gap - y).max(0.0)
    }

    /// How wide each node on one line is.
    fn on_a_line(&self, nodes: &[Node], width: f32) -> Vec<f32> {
        let gap = self.look.gap();
        let own = |node: &Node| match node.width {
            Width::Own(wide) => Some(self.look.px(wide)),
            Width::Words => {
                let mark = if node.icon.is_empty() && !matches!(node.what, What::Prompt(_)) {
                    0.0
                } else {
                    26.0
                };
                Some(self.words(&node.name, self.look.body()) + self.look.px(mark + 22.0))
            }
            _ => None,
        };
        let widths: Vec<Option<f32>> = nodes.iter().map(own).collect();
        let gaps = gap * nodes.len().saturating_sub(1) as f32;
        let fixed: f32 = widths.iter().flatten().sum();
        let sharing_count = widths.iter().filter(|wide| wide.is_none()).count();
        let reserve =
            if sharing_count > 0 && nodes.iter().any(|n| matches!(n.what, What::Field { .. })) {
                self.look.px(110.0).min((width - gaps).max(0.0) * 0.4)
            } else {
                0.0
            };
        let avail_fixed = (width - gaps - reserve).max(0.0);
        let less = if fixed > avail_fixed && fixed > 0.0 {
            avail_fixed / fixed
        } else {
            1.0
        };
        let taken = fixed * less + gaps;
        let rest = ((width - taken) / sharing_count.max(1) as f32).max(0.0);
        widths
            .into_iter()
            .map(|wide| wide.map_or(rest, |wide| wide * less))
            .collect()
    }

    /// The height of the line a card's or a choice's name stands on, with the room under it.
    fn title(&self, name: &str) -> f32 {
        if name.is_empty() {
            0.0
        } else {
            self.look.px(26.0)
        }
    }

    /// The width left of a row's name by the switch or list button at its end.
    fn name_width(&self, node: &Node, width: f32) -> f32 {
        if self.look.shell == crate::contract::UiShellId::Classic
            && matches!(node.what, What::Switch { .. })
        {
            return (width - self.look.px(52.0)).max(20.0);
        }
        let end = match node.what {
            What::Switch { .. } => 62.0,
            _ => 0.0,
        };
        (width - self.look.px(26.0 + end)).max(20.0)
    }

    /// How tall a node is at `width`.
    pub fn height(&self, node: &Node, width: f32) -> f32 {
        let look = self.look;
        let control = look.control();
        match &node.what {
            What::Card { aside } => {
                let title = if aside.is_empty() {
                    self.title(&node.name)
                } else {
                    look.px(26.0)
                };
                // A cover stands beside the first rows and has none of its own.
                let rows = match node.children.as_slice() {
                    [cover, rest @ ..] if matches!(cover.what, What::Cover(..)) => rest,
                    all => all,
                };
                look.pad() * 2.0 + title + self.stack_height(rows, width - look.pad() * 2.0)
            }
            What::Section { open, open_t } => {
                let head = node
                    .children
                    .first()
                    .map_or(control, |head| self.height(head, width));
                let t = open_t.clamp(0.0, 1.0);
                if (!open && t <= 0.01) || node.children.len() <= 1 {
                    head
                } else {
                    let inset = look.px(14.0);
                    let body_nodes = match &node.children[1..] {
                        [cover, rest @ ..] if matches!(cover.what, What::Cover(..)) => rest,
                        all => all,
                    };
                    let body = self.stack_height(body_nodes, (width - inset * 2.0).max(1.0));
                    head + (look.px(4.0) + body + inset) * t
                }
            }
            What::Disclosure { .. } => look.px(if look.touch { 48.0 } else { 42.0 }),
            // Its card places it beside what is there without it, unless it has a width of its own.
            What::Cover(_, [w, h]) => match node.width {
                Width::Own(wide) => look.px(wide) * *h as f32 / (*w).max(1) as f32,
                _ => 0.0,
            },
            What::Group => self.stack_height(&node.children, width),
            What::Bar => {
                let widths = self.on_a_line(&node.children, width);
                node.children
                    .iter()
                    .zip(widths)
                    .map(|(child, wide)| self.height(child, wide))
                    .fold(0.0, f32::max)
            }
            What::Prompt(_) => look.px(26.0),
            What::Handle { .. } => control,
            What::Button { sub } | What::Chip { sub, .. } => {
                if look.shell == crate::contract::UiShellId::Classic
                    && node.id.starts_with("tool:about:")
                {
                    look.px(24.0)
                } else if look.shell == crate::contract::UiShellId::Classic
                    && sub.is_empty()
                    && node.icon.is_empty()
                {
                    let lines = Self::button_lines(look, node, width).len() as f32;
                    control.max(lines * look.px(SMALL_NAME) * 1.25 + look.px(8.0))
                } else if sub.is_empty() {
                    control
                } else {
                    control.max(look.px(46.0))
                }
            }
            What::Pick { sub, .. } => {
                if sub.is_empty() {
                    control
                } else {
                    look.px(58.0)
                }
            }
            // A tab too narrow for its name beside its neighbors has its mark above it.
            What::Tab { .. } => {
                if look.marked_tabs || width < look.px(84.0) {
                    control.max(look.px(48.0))
                } else {
                    control
                }
            }
            What::Choice => {
                let label = if node.name.is_empty() {
                    0.0
                } else {
                    look.px(20.0)
                };
                label + self.stack_height(&node.children, width)
            }
            What::Switch { .. } => {
                let classic = look.shell == crate::contract::UiShellId::Classic;
                let lines = lines(
                    look.faces[0],
                    look.body(),
                    &node.name,
                    self.name_width(node, width),
                    NAME_LINES,
                )
                .len();
                let min_h = if classic && !look.touch {
                    look.px(28.0)
                } else {
                    control
                };
                min_h.max(
                    look.body() * 1.35 * lines as f32 + look.px(if classic { 6.0 } else { 12.0 }),
                )
            }
            What::Slider { .. } => {
                if look.shell == crate::contract::UiShellId::Classic {
                    let own = look.px(if look.touch { 56.0 } else { 44.0 });
                    own + Self::label_more(look, node, width)
                } else {
                    let track = if look.track == Track::Bar { 46.0 } else { 50.0 };
                    look.px(track)
                        .max(if look.touch { look.px(58.0) } else { 0.0 })
                }
            }
            What::Select { .. } => {
                if look.shell == crate::contract::UiShellId::Classic && !node.name.is_empty() {
                    look.px(22.0) + control + Self::label_more(look, node, width)
                } else {
                    control
                }
            }
            What::Text(prose) => {
                let (face, size) = self.prose(*prose);
                let room = match prose {
                    Prose::Quote => width - look.px(QUOTE_BAR),
                    _ => width,
                };
                lines(face, size, &node.name, room, prose.lines()).len() as f32 * size * 1.4
            }
            What::Listing(text) => {
                let size = look.small();
                listed(text, size, width).count() as f32 * size * 1.4
            }
            What::Figure { .. } => {
                if node.id.starts_with("cstrip:") {
                    look.px(28.0)
                } else if look.shell == crate::contract::UiShellId::Classic {
                    let names = Self::tile_lines(look, node, width).len().max(1);
                    look.px(46.0) + (names - 1) as f32 * look.px(14.0)
                } else {
                    look.px(48.0)
                }
            }
            What::Line { .. } if node.id == "classic:strip_marks" => look.px(24.0),
            What::Line { .. }
                if look.shell == crate::contract::UiShellId::Classic
                    && node.id.starts_with("line:sections.shortcuts.") =>
            {
                look.px(52.0) + Self::label_more(look, node, width)
            }
            What::Line { .. }
                if look.shell == crate::contract::UiShellId::Classic
                    && node.id.starts_with("line:sections.stats.") =>
            {
                let (value, detail) = Self::stat_lines(look, node, width);
                let own = value.len().saturating_sub(1) as f32 * look.px(18.0);
                look.px(20.0) + own + detail.len() as f32 * look.px(14.0)
            }
            What::Line { .. } if Self::is_folded(look, node, width) => look.px(46.0),
            What::Line { .. } => look.px(26.0),
            What::Meter { value, .. } => {
                if look.shell == crate::contract::UiShellId::Classic {
                    look.px(if Self::is_beside_meter(look, value) {
                        22.0
                    } else {
                        34.0
                    })
                } else {
                    look.px(38.0)
                }
            }
            What::Graph { .. } => {
                if look.shell == crate::contract::UiShellId::Classic {
                    look.px(66.0)
                } else {
                    look.px(76.0)
                }
            }
            What::Parts(parts) => {
                let each = (width / look.px(110.0)).floor().max(1.0);
                look.px(40.0) + (parts.len() as f32 / each).ceil() * look.px(18.0)
            }
            What::Ring { .. } => look.px(60.0),
            What::Pad(_) => (width * 0.5).clamp(look.px(110.0), look.px(170.0)),
            What::Brand { .. } => look.px(40.0),
            What::Field { lines, .. } => {
                let label = if node.name.is_empty()
                    || matches!(node.width, Width::Share(least) if least < 200.0)
                {
                    0.0
                } else {
                    look.px(20.0)
                };
                label + control.max(f32::from(*lines) * look.body() * 1.4 + look.px(14.0))
            }
            What::Item { tile, .. } => {
                if *tile {
                    let own = if node.children.is_empty() {
                        0.0
                    } else {
                        self.stack_height(&node.children, width - look.px(24.0)) + look.gap()
                    };
                    look.px(84.0) + own
                } else {
                    look.px(if look.touch { 60.0 } else { 48.0 })
                }
            }
            What::Said { from, answers, .. } => self.said(&node.name, from, answers, width),
            What::Face { .. } => width * 0.75,
            What::Status { .. } => {
                let below = node.children.iter().filter(|child| !is_beside(child));
                let below: Vec<Node> = below.cloned().collect();
                let room = self.room_for_words(node, width);
                let least = if below.len() == node.children.len() {
                    0.0
                } else {
                    control + look.px(4.0)
                };
                let max_lines = if node.id == crate::arrange::WHY { 6 } else { 4 };
                let lines = lines(Face::Regular, look.body(), &node.name, room, max_lines).len();
                let own = if below.is_empty() {
                    0.0
                } else {
                    self.stack_height(&below, width - look.px(BESIDE_BAR + 12.0)) + look.gap()
                };
                (lines as f32 * look.body() * 1.4 + look.px(20.0))
                    .max(look.px(40.0))
                    .max(least)
                    + own
            }
            What::Code { .. } => width.min(look.px(240.0)),
        }
    }

    /// How tall a line somebody wrote is: its author, the line it answers, and its words.
    fn said(&self, text: &str, from: &str, answers: &str, width: f32) -> f32 {
        let (look, body, small) = (self.look, self.look.body(), self.look.small());
        if from.is_empty() {
            let own = lines(Face::Regular, small, text, width, 3).len();
            return own as f32 * small * 1.4 + look.px(4.0);
        }
        let inner = width - look.px(20.0);
        let own = lines(Face::Regular, body, text, inner, MOST_SAID).len() as f32 * body * 1.4;
        let over = if answers.is_empty() { 1.0 } else { 2.0 };
        own + over * small * 1.5 + look.px(15.0)
    }

    /// How wide the words of a notice are, beside what stands at the end of its first line.
    fn room_for_words(&self, notice: &Node, width: f32) -> f32 {
        let wide = |node: &Node| match node.width {
            Width::Own(wide) => wide,
            _ => 0.0,
        };
        let beside: f32 = notice.children.iter().map(wide).sum();
        width - self.look.px(48.0) - beside
    }

    /// The face and size of a text.
    pub fn prose(&self, prose: Prose) -> (Face, f32) {
        match prose {
            Prose::Heading => (Face::Bold, self.look.body() + self.look.px(1.0)),
            Prose::Body | Prose::Alarm | Prose::Quote => (Face::Regular, self.look.body()),
            Prose::Console => (Face::Mono, self.look.small()),
        }
    }

    /// How wide a button at the end of a row is.
    fn beside_a_row(&self, button: &Node) -> f32 {
        self.look.px(match button.width {
            Width::Own(wide) => wide,
            _ => 112.0,
        })
    }

    /// How large the cover of a card is whose title takes `title` and whose rows are `width` wide:
    /// as high as the title and the words under it are without it, so that it makes no card taller.
    fn cover_size(&self, children: &[Node], title: f32, width: f32) -> Option<[f32; 2]> {
        let What::Cover(_, [w, h]) = children.first()?.what else {
            return None;
        };
        let words = words_first(&children[1..]);
        let high = title + self.stack_height(&children[1..=words], width);
        let wide = high * w as f32 / h.max(1) as f32;
        Some([wide.min(width * COVER_MOST), high])
    }

    /// Places a node, and what is in it, in `rect`.
    pub fn place(&mut self, mut node: Node, rect: Rect) {
        let look = self.look;
        let [x, y, w, h] = rect;
        // A list's picks are placed where the list opens.
        let keep = matches!(node.what, What::Select { .. })
            || matches!(node.act, crate::tree::Act::List(_));
        if matches!(node.what, What::Status { .. }) {
            // The painter does not see what stands beside the words.
            node.width = Width::Own(self.room_for_words(&node, w));
        }
        if matches!(node.what, What::Item { tile: false, .. }) {
            // Nor how much of a row its buttons take.
            let taken = |child| self.beside_a_row(child) + look.gap();
            node.width = Width::Own(node.children.iter().map(taken).sum());
        }
        let children = if keep {
            Vec::new()
        } else {
            std::mem::take(&mut node.children)
        };
        let title = match &node.what {
            What::Card { aside } if !aside.is_empty() => look.px(26.0),
            What::Card { .. } => self.title(&node.name),
            _ => 0.0,
        };
        let what = node.what.clone();
        let cover = if matches!(what, What::Card { .. }) {
            self.cover_size(&children, title, w - look.pad() * 2.0)
        } else {
            None
        };
        if let Some([wide, _]) = cover {
            // The painter does not see how much of a card's title line its cover takes.
            node.width = Width::Own(wide + look.gap());
        }
        self.out.push(Placed {
            node,
            rect,
            clip: self.clip,
            depth: self.depth,
        });
        self.depth += 1;
        match what {
            What::Section { open, open_t } => {
                let mut iter = children.into_iter();
                if let Some(head) = iter.next() {
                    let head_h = self.height(&head, w).min(h);
                    self.place(head, [x, y, w, head_h]);
                    let t = open_t.clamp(0.0, 1.0);
                    if open || t > 0.01 {
                        let mut body: Vec<Node> = iter.collect();
                        if !body.is_empty() {
                            let prev_clip = self.clip;
                            if t < 0.999 {
                                let reveal = [x, y + head_h, w, (h - head_h).max(0.0)];
                                self.clip = Some(match prev_clip {
                                    Some(c) => intersect_rect(c, reveal),
                                    None => reveal,
                                });
                            }
                            let inset = look.px(14.0);
                            let left = x + inset;
                            let room = (w - inset * 2.0).max(1.0);
                            let mut top = y + head_h + look.px(4.0);
                            if let Some([wide, high]) = self.cover_size(&body, 0.0, room) {
                                let mut rest = body.split_off(1);
                                let below = rest.split_off(words_first(&rest));
                                let at = [left + room - wide, top, wide, high];
                                body.into_iter().for_each(|node| self.place(node, at));
                                for words in rest {
                                    let height = self.height(&words, room);
                                    self.place(
                                        words,
                                        [left, top, (room - wide - look.gap()).max(1.0), height],
                                    );
                                    top += height + look.gap();
                                }
                                body = below;
                            }
                            self.stack(body, left, top, room);
                            self.clip = prev_clip;
                        }
                    }
                }
            }
            What::Card { .. } => {
                let (left, room) = (x + look.pad(), w - look.pad() * 2.0);
                let mut top = y + look.pad() + title;
                let mut children = children;
                if let Some([wide, high]) = cover {
                    let mut rest = children.split_off(1);
                    let below = rest.split_off(words_first(&rest));
                    let at = [left + room - wide, y + look.pad(), wide, high];
                    children.into_iter().for_each(|node| self.place(node, at));
                    for words in rest {
                        // They keep the height they have without it.
                        let height = self.height(&words, room);
                        self.place(words, [left, top, room - wide - look.gap(), height]);
                        top += height + look.gap();
                    }
                    children = below;
                }
                self.stack(children, left, top, room);
            }
            What::Bar => {
                let widths = self.on_a_line(&children, w);
                let mut left = x;
                // Two buttons beside each other are as high as the higher.
                let alike = children.iter().all(|child| {
                    matches!(child.what, What::Button { .. }) && child.width == Width::Full
                });
                for (child, wide) in children.into_iter().zip(widths) {
                    let height = if alike {
                        h
                    } else {
                        self.height(&child, wide).min(h)
                    };
                    self.place(child, [left, y + (h - height) * 0.5, wide, height]);
                    left += wide + look.gap();
                }
            }
            What::Choice => {
                let own = self.stack_height(&children, w);
                self.stack(children, x, y + h - own, w);
            }
            What::Status { .. } if !children.is_empty() => {
                let (beside, below): (Vec<Node>, Vec<Node>) =
                    children.into_iter().partition(is_beside);
                let mut right = x + w - look.px(6.0);
                for child in beside {
                    let Width::Own(wide) = child.width else {
                        continue;
                    };
                    let high = look.control();
                    right -= wide;
                    self.place(child, [right, y + look.px(2.0), wide, high]);
                }
                let (left, inset) = (look.px(BESIDE_BAR), look.px(12.0));
                let room = w - left - inset;
                let own = self.stack_height(&below, room);
                self.stack(below, x + left, y + h - own - inset, room);
            }
            What::Item { tile: true, .. } if !children.is_empty() => {
                let inset = look.px(12.0);
                let own = self.stack_height(&children, w - inset * 2.0);
                self.stack(children, x + inset, y + h - own - inset, w - inset * 2.0);
            }
            What::Item { .. } if !children.is_empty() => {
                let height = look.control().min(h - look.px(8.0));
                let end = x + w - look.px(8.0);
                let wide = |child| self.beside_a_row(child);
                let widths: Vec<f32> = children.iter().map(wide).collect();
                let all: f32 = widths.iter().map(|wide| wide + look.gap()).sum();
                let mut left = end + look.gap() - all;
                for (child, wide) in children.into_iter().zip(widths) {
                    self.place(child, [left, y + (h - height) * 0.5, wide, height]);
                    left += wide + look.gap();
                }
            }
            _ => {
                self.stack(children, x, y, w);
            }
        }
        self.depth -= 1;
    }
}
