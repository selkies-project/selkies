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
        for part in self.parts[self.covered..].iter().rev() {
            if let Some(hit) = part
                .items
                .iter()
                .rev()
                .find(|item| item.node.is_control() && item.is_at(x, y))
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
                part.items.iter().any(|item| item.is_at(x, y))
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
                let name = self.look.case(&node.name);
                font::measure_text(Face::Regular, self.look.small(), &name).0 + self.look.px(20.0)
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
            let most = (((width + gap) / (widest + gap)) as usize).clamp(1, run);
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

    /// How wide each node of a row is: tabs have the room of their names, and all else shares alike.
    fn widths(&self, nodes: &[Node], row: &Row) -> Vec<f32> {
        let nodes = &nodes[row.from..row.to];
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
        let taken: f32 =
            widths.iter().flatten().sum::<f32>() + gap * nodes.len().saturating_sub(1) as f32;
        let sharing = widths.iter().filter(|wide| wide.is_none()).count().max(1) as f32;
        let rest = ((width - taken) / sharing).max(0.0);
        // Where they do not fit, those with a width give way together.
        let less = if taken > width { width / taken } else { 1.0 };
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
            // Its card places it beside what is there without it.
            What::Cover(..) => 0.0,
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
                if sub.is_empty() {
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
                let lines = lines(
                    look.faces[0],
                    look.body(),
                    &node.name,
                    self.name_width(node, width),
                    2,
                )
                .len();
                control.max(look.body() * 1.35 * lines as f32 + look.px(12.0))
            }
            What::Slider { .. } => {
                let track = if look.track == Track::Bar { 46.0 } else { 50.0 };
                look.px(track)
                    .max(if look.touch { look.px(58.0) } else { 0.0 })
            }
            What::Select { .. } => control,
            What::Text(prose) => {
                let (face, size) = self.prose(*prose);
                lines(face, size, &node.name, width, prose.lines()).len() as f32 * size * 1.4
            }
            What::Figure { .. } => look.px(48.0),
            What::Line { .. } if Self::is_folded(look, node, width) => look.px(46.0),
            What::Line { .. } => look.px(26.0),
            What::Meter { .. } => look.px(38.0),
            What::Graph { .. } => look.px(76.0),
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
            What::Status { .. } => {
                let below = node.children.iter().filter(|child| !is_beside(child));
                let below: Vec<Node> = below.cloned().collect();
                let room = self.room_for_words(node, width);
                let least = if below.len() == node.children.len() {
                    0.0
                } else {
                    control + look.px(4.0)
                };
                let lines = lines(Face::Regular, look.body(), &node.name, room, 4).len();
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
            Prose::Body | Prose::Alarm => (Face::Regular, self.look.body()),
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
        let keep = matches!(node.what, What::Select { .. });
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
                for (child, wide) in children.into_iter().zip(widths) {
                    let height = self.height(&child, wide).min(h);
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
