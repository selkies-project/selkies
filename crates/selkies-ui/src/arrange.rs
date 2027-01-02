/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where the parts of the interface go: the only thing the looks truly differ in.
//!
//! [`scene`] puts together what there is to see now, from the back to the front: the hub, or the
//! handle and the open interface in its look's arrangement; the figures over the stream; a dialog;
//! the list of a choice; and the notices. Every arrangement is made of the same three pieces, a
//! head that stays, a body that scrolls, and a foot that stays ([`Stage::panel`]), and falls back
//! to one full column where the window is narrow.

use crate::contract::UiShellId;
use crate::font::{Face, measure_text};
use crate::icons::prompt;
use crate::input::DisplayMetrics;
use crate::layout::{Area, Flow, Ground, Part, Rect, Scene};
use crate::look::Look;
use crate::panels::{self, View, classic, dialogs, hub, quick};
use crate::state::{ActivatorEdge, ActivatorState, StatsOverlayMode, UiState, Unfinished};
use crate::tree::{Act, Node, Prose, Tone, What, Width};

/// Narrower than this, the interface is one column that fills the window.
const NARROW: f32 = 760.0;

/// Narrower than this, a look with two wings has one.
const WINGS: f32 = 1_000.0;

/// Which edge of its room a panel keeps to as its height changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Keep {
    Top,
    Middle,
    Bottom,
}

/// What a panel is made of.
#[derive(Default)]
struct Rows {
    head: Vec<Node>,
    body: Vec<Node>,
    foot: Vec<Node>,
    fill_height: bool,
}

/// The part that says why a control is off, which a screen reader hears from the control.
pub const WHY: &str = "why";

/// What an input method is `writing`, where the session's caret is within `safe`. The caret is often
/// told a key late, so the box starts a little to its right and covers none of the text before it.
pub fn unfinished(writing: &Unfinished, safe: [f32; 4], look: &Look) -> Part {
    let node = Node::text("unfinished", writing.text.clone(), Prose::Body);
    let [x, y, w, h] = safe;
    let mut flow = Flow::new(look);
    let pad = look.px(6.0);
    let (face, size) = flow.prose(Prose::Body);
    let text = measure_text(face, size, &writing.text).0;
    let width = (text + pad * 2.0 + 1.0).min(w);
    let height = flow.height(&node, width - pad * 2.0) + pad;
    let gap = if writing.told {
        writing.line * 0.45
    } else {
        0.0
    };
    let left = (writing.at[0] + gap).clamp(x, (x + w - width).max(x));
    let top = (writing.at[1] - height * 0.5).clamp(y, (y + h - height).max(y));
    flow.place(
        node,
        [left + pad, top + pad * 0.5, width - pad * 2.0, height - pad],
    );
    Part {
        items: flow.out,
        ..Part::new("unfinished", [left, top, width, height], Ground::Popup)
    }
}

/// How far from the window's edge the middle of Classic's bar is, whichever sizes the controls have:
/// as far as the sidebar's own, and further in where a swipe from the edge is the system's.
pub const fn classic_bar_middle(state: &UiState) -> f32 {
    if state.edge_swipe { 17.5 } else { 7.5 }
}

/// What a scene is made for.
struct Stage<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    look: &'a Look,
    scrolled: &'a dyn Fn(&str) -> f32,
    safe: Rect,
}

/// Everything there is to see of `state` on a window of `metrics`. `scrolled` says how far each
/// scrolling region is scrolled.
pub fn scene(
    state: &UiState,
    metrics: &DisplayMetrics,
    look: &Look,
    scrolled: &dyn Fn(&str) -> f32,
) -> Scene {
    let safe = metrics.safe_rect();
    let mut out = Scene::default();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return out;
    }
    let stage = Stage {
        state,
        metrics,
        look,
        scrolled,
        safe,
    };
    if state.is_in_hub() {
        out.parts.push(stage.hub());
    } else {
        let open = state.motion.open_spring.current.clamp(0.0, 1.0);
        // A page's gaming mode has the pointer locked in the stream, where the handle would only cover the game.
        let handle =
            state.renderable().chrome && !(state.device.browser && state.on("gaming_mode"));
        if state.dashboard_open || open > 0.01 {
            let mut parts = stage.shell();
            if open < 0.999 {
                parts
                    .iter_mut()
                    .for_each(|part| stage.slide(part, 1.0 - open));
            }
            out.parts.extend(parts);
            // In Classic mode on desktop, the slim left-edge toggle handle stays over the drawer's
            // left margin throughout the slide so clicking it folds the sidebar back without blinking.
            if state.active_shell == UiShellId::Classic && handle && !look.touch {
                out.parts.push(stage.handle());
            }
        } else if handle {
            out.parts.push(stage.handle());
        }
        out.parts.extend(stage.overlay());
        out.parts
            .extend(stage.faces().filter(|_| !state.dashboard_open));
    }
    if let Some(open) = dialogs::dialog(state) {
        out.covered = out.parts.len();
        out.parts.push(stage.dialog(open));
    }
    if let Some(list) = stage.list(&out) {
        out.covered = out.parts.len();
        out.parts.push(list);
    }
    out.parts.extend(stage.why(&out));
    let handle = out.parts.iter().find(|part| part.id == "handle");
    let handle = handle.map(|part| part.rect);
    out.parts.extend(stage.notices(handle));
    if state.locale.is_rtl() {
        out.mirror(metrics);
    }
    // The session's text stands where it is in every language.
    let writing = state.unfinished.as_ref();
    out.parts
        .extend(writing.map(|writing| unfinished(writing, safe, look)));
    out
}

impl Stage<'_> {
    /// A length of the design at the look's size.
    fn px(&self, length: f32) -> f32 {
        self.look.px(length)
    }

    /// Whether the window has room for one column alone.
    fn is_narrow(&self) -> bool {
        self.safe[2] < self.px(NARROW)
    }

    /// Places a head, a body that scrolls, and a foot on a panel within `room`, shrinking to fit
    /// unless `rows.fill_height` is set or `ground` is [`Ground::Page`].
    fn panel(
        &self,
        id: &'static str,
        area: &'static str,
        ground: Ground,
        room: Rect,
        keep: Keep,
        rows: Rows,
    ) -> Part {
        let mut flow = Flow::new(self.look);
        let pad = self.px(if self.is_narrow() { 10.0 } else { 14.0 });
        let gap = self.look.gap() * 1.25;
        let width = room[2] - pad * 2.0;
        let head = flow.stack_height(&rows.head, width);
        let foot = flow.stack_height(&rows.foot, width);
        let around = pad * 2.0
            + head
            + foot
            + if head > 0.0 { gap } else { 0.0 }
            + if foot > 0.0 { gap } else { 0.0 };
        let body = flow.stack_height(&rows.body, width);
        let height = if ground == Ground::Page || rows.fill_height {
            room[3]
        } else {
            (around + body).min(room[3])
        };
        let view_height = (height - around).max(0.0);
        let top = match keep {
            Keep::Top => room[1],
            Keep::Middle => room[1] + (room[3] - height) * 0.5,
            Keep::Bottom => room[1] + room[3] - height,
        };
        let mut part = Part::new(id, [room[0], top, room[2], height], ground);
        let left = room[0] + pad;
        let mut y = top + pad;
        if head > 0.0 {
            flow.stack(rows.head, left, y, width);
            y += head + gap;
        }
        // The clip leaves room for the ring around a control at the edge, and for the bar in the margin
        // beside the body, which keeps its width whether it scrolls or not.
        let view = [left - 4.0, y - 4.0, width + 4.0 + pad, view_height + 8.0];
        let scrolls = body > view_height + 1.0;
        flow.clip = Some(view);
        flow.stack(
            rows.body,
            left,
            y - if scrolls { (self.scrolled)(area) } else { 0.0 },
            width,
        );
        flow.clip = None;
        part.areas.push(Area {
            id: area,
            view,
            height: if scrolls { body + 8.0 } else { view[3] },
        });
        if foot > 0.0 {
            flow.stack(rows.foot, left, top + height - pad - foot, width);
        }
        part.items = flow.out;
        part
    }

    /// The interface's name with what the stream is.
    fn brand(&self) -> Node {
        let state = self.state;
        let sub = format!(
            "{} \u{b7} {}",
            quick::transport(state),
            quick::summary(state)
        );
        Node::new(
            "brand",
            crate::tree::clean(state.app_title()),
            What::Brand {
                sub,
                good: !state.poor_connection,
            },
        )
    }

    /// The bar with the name and the interface's own buttons, `more` before them.
    fn header(&self, more: Vec<Node>) -> Node {
        let mut row = vec![self.brand()];
        row.extend(more);
        let bare = self.is_narrow();
        row.extend(quick::chrome(self.state).into_iter().map(|node| {
            let own = if bare || node.id == "close_dashboard" {
                Width::Own(if self.look.touch { 48.0 } else { 38.0 })
            } else {
                Width::Words
            };
            node.wide(own)
        }));
        Node::bar("header", row)
    }

    /// The tabs in one row.
    fn tabs(&self) -> Node {
        Node::group("tabs", panels::tabs(self.state))
    }

    /// The streams' buttons as a card.
    fn streams(&self) -> Option<Node> {
        let streams = quick::streams(self.state);
        (!streams.is_empty()).then(|| {
            Node::card(
                "card:streams",
                self.state.translator().t("client.streams"),
                streams,
            )
            .wide(Width::Full)
        })
    }

    /// The view that shows, under the streams where the look keeps them nowhere else.
    fn view(&self, streams: bool) -> Vec<Node> {
        let view = View::current(self.state);
        let mut out: Vec<Node> = Vec::new();
        if streams && matches!(view, View::Video | View::Audio) {
            out.extend(self.streams());
        }
        out.extend(view.cards(self.state));
        out
    }

    /// The open interface in its look's arrangement.
    fn shell(&self) -> Vec<Part> {
        let [x, y, w, h] = self.safe;
        let state = self.state;
        let edge = self.px(if self.is_narrow() { 4.0 } else { 12.0 });
        let full = [x + edge, y + edge, w - edge * 2.0, h - edge * 2.0];
        let tools = || Node::group("tools", quick::tools(state));
        let centered = |most: f32, tallest: f32| {
            let width = self.px(most).min(full[2]);
            let height = if self.is_narrow() {
                full[3]
            } else {
                (h * tallest).min(full[3])
            };
            [x + (w - width) * 0.5, y + (h - height) * 0.5, width, height]
        };
        match state.active_shell {
            UiShellId::Tactile => {
                let mut room = centered(940.0, 0.9);
                room[1] = full[1] + full[3] - room[3];
                let small = quick::tools(state)
                    .into_iter()
                    .map(|node| {
                        if self.is_narrow() {
                            node.sharing(62.0)
                        } else {
                            node
                        }
                    })
                    .collect();
                let rows = Rows {
                    head: vec![self.header(Vec::new()), Node::group("tools", small)],
                    body: self
                        .soft_keys()
                        .into_iter()
                        .chain(self.view(true))
                        .collect(),
                    foot: vec![self.tabs()],
                    ..Rows::default()
                };
                vec![self.panel("sheet", "body", Ground::Panel, room, Keep::Bottom, rows)]
            }
            UiShellId::Aura => {
                let tuned = state.drawer_open;
                let t = state.translator();
                let name = if tuned {
                    "client.overview"
                } else {
                    "client.tune"
                };
                let tune = Node::button("drawer:toggle", t.t(name), Act::named("drawer:toggle"))
                    .with_icon(crate::icons::ui::SLIDERS)
                    .with_tone(if tuned { Tone::Plain } else { Tone::Primary })
                    .wide(if self.is_narrow() {
                        Width::Own(48.0)
                    } else {
                        Width::Words
                    });
                let mut rows = Rows {
                    head: vec![self.header(vec![tune])],
                    ..Rows::default()
                };
                if tuned {
                    rows.head.push(self.tabs());
                    rows.body = self.view(true);
                } else {
                    rows.body = quick::overview(state);
                    rows.body.push(Node::group(
                        "tools",
                        quick::tools(state)
                            .into_iter()
                            .chain(panels::leaving(state))
                            .collect(),
                    ));
                }
                vec![self.panel(
                    "card",
                    "body",
                    Ground::Panel,
                    centered(880.0, 0.92),
                    Keep::Middle,
                    rows,
                )]
            }
            UiShellId::Vector01 | UiShellId::Pulse if w < self.px(WINGS) => {
                let mut body = vec![tools()];
                body.extend(self.soft_keys());
                body.extend(
                    self.streams()
                        .filter(|_| View::current(state) != View::Stats),
                );
                body.extend(self.view(false));
                let rows = Rows {
                    head: vec![self.header(Vec::new()), self.tabs()],
                    body,
                    ..Rows::default()
                };
                vec![self.panel("column", "body", Ground::Panel, full, Keep::Top, rows)]
            }
            UiShellId::Vector01 => self.rails(full),
            UiShellId::Pulse => self.wings(full),
            UiShellId::Classic => self.classic_sidebar(),
        }
    }

    /// Classic: the 280 px left-edge full-height drawer with header menu, stream toggle tiles,
    /// display switcher, touch soft keys, collapsible sections, and footer.
    fn classic_sidebar(&self) -> Vec<Part> {
        let [x, y, w, h] = self.safe;
        let state = self.state;
        let touch = self.look.touch;
        let drawer_w = self.px(if touch { 312.0 } else { 280.0 }).min(w);
        let head = vec![classic::header(state, touch, touch)];
        let mut body = Vec::new();
        body.extend(classic::streams(state));
        body.extend(classic::displays(state));
        body.extend(classic::soft_keys(state));
        body.extend(classic::sections(state));
        body.extend(classic::footer(state));
        // Reserve 18 px on the left margin on desktop so the edge toggle handle never
        // overlaps controls inside the drawer.
        let mut part = self.classic_drawer([x, y, drawer_w, h], head, body);
        part.ground = Ground::Panel;
        vec![part]
    }

    /// Places the classic drawer with exact left/right margins and full safe-area height.
    fn classic_drawer(&self, room: Rect, head: Vec<Node>, body: Vec<Node>) -> Part {
        let mut flow = Flow::new(self.look);
        let left_pad = self.px(18.0);
        let right_pad = self.px(14.0);
        let v_pad = self.px(16.0);
        let gap = self.look.gap() * 1.5;
        let width = (room[2] - left_pad - right_pad).max(1.0);
        let head_h = flow.stack_height(&head, width);
        let around = v_pad * 2.0 + head_h + if head_h > 0.0 { gap } else { 0.0 };
        let body_h = flow.stack_height(&body, width);
        let view_h = (room[3] - around).max(0.0);
        let mut part = Part::new("left", room, Ground::Panel);
        let left = room[0] + left_pad;
        let mut y = room[1] + v_pad;
        if head_h > 0.0 {
            flow.stack(head, left, y, width);
            y += head_h + gap;
        }
        // The bar of what scrolls is in the margin, so that nothing changes its width for it.
        let view = [left - 4.0, y - 4.0, width + 4.0 + right_pad, view_h + 8.0];
        let scrolls = body_h > view_h + 1.0;
        flow.clip = Some(view);
        flow.stack(
            body,
            left,
            y - if scrolls {
                (self.scrolled)("body")
            } else {
                0.0
            },
            width,
        );
        flow.clip = None;
        part.areas.push(Area {
            id: "body",
            view,
            height: if scrolls { body_h + 8.0 } else { view[3] },
        });
        part.items = flow.out;
        part
    }

    /// A bar along the top or the foot of `full`.
    fn bar(&self, id: &'static str, full: Rect, keep: Keep, row: Node) -> Part {
        let height = self.look.control() + self.px(20.0);
        let top = if keep == Keep::Bottom {
            full[1] + full[3] - height
        } else {
            full[1]
        };
        let mut flow = Flow::new(self.look);
        let mut part = Part::new(id, [full[0], top, full[2], height], Ground::Bar);
        flow.place(
            row,
            [
                full[0] + self.px(14.0),
                top + self.px(10.0),
                full[2] - self.px(28.0),
                height - self.px(20.0),
            ],
        );
        part.items = flow.out;
        part
    }

    /// Vector-01: the streams in a bar along the top, the panels at the left, the figures at the
    /// right, and the modes in a dock at the foot.
    fn rails(&self, full: Rect) -> Vec<Part> {
        let state = self.state;
        let own = |node: Node| {
            // One without a mark is known by its words alone.
            let wide = if node.icon.is_empty() {
                Width::Words
            } else {
                Width::Own(if self.look.touch { 48.0 } else { 40.0 })
            };
            node.wide(wide)
        };
        let mut more: Vec<Node> = quick::streams(state).into_iter().map(own).collect();
        let (open, modes): (Vec<Node>, Vec<Node>) = quick::tools(state)
            .into_iter()
            .partition(|node| node.id.ends_with(":open"));
        more.extend(open.into_iter().map(|node| node.wide(Width::Words)));
        let top = self.bar("top", full, Keep::Top, self.header(more));
        let gap = self.look.gap();
        let dock_row: Vec<Node> = modes.into_iter().chain(panels::leaving(state)).collect();
        // Nothing is on the screen twice: the view leaves out what the dock has, the figures what
        // the view has.
        let shown: Vec<Node> = self
            .view(false)
            .into_iter()
            .filter_map(|card| card.beside(&dock_row))
            .collect();
        // The dock is one line, so it is as wide as the widest of its words asks for.
        let flow = Flow::new(self.look);
        let each = dock_row.iter().map(|node| flow.least(node));
        let each = each.fold(self.px(136.0), f32::max);
        let buttons = dock_row.len() as f32;
        let dock_width = buttons * (each + gap) - gap + self.px(28.0);
        let dock_width = dock_width.min(full[2]);
        let dock = [
            full[0] + (full[2] - dock_width) * 0.5,
            full[1],
            dock_width,
            full[3],
        ];
        let foot = self.bar("dock", dock, Keep::Bottom, Node::bar("modes", dock_row));
        let y = top.rect[1] + top.rect[3] + gap;
        let height = foot.rect[1] - gap - y;
        let side = View::Stats
            .cards(state)
            .into_iter()
            .filter_map(|card| card.beside(&shown))
            .collect();
        let left = Rows {
            head: vec![self.tabs()],
            body: shown,
            ..Rows::default()
        };
        let mut parts = vec![
            top,
            self.panel(
                "left",
                "body",
                Ground::Panel,
                [full[0], y, self.px(380.0), height],
                Keep::Top,
                left,
            ),
        ];
        if state.renderable().stats && View::current(state) != View::Stats {
            let wide = self.px(360.0);
            let right = Rows {
                body: side,
                ..Rows::default()
            };
            let room = [full[0] + full[2] - wide, y, wide, height];
            parts.push(self.panel("right", "side", Ground::Panel, room, Keep::Top, right));
        }
        parts.push(foot);
        parts
    }

    /// Pulse: what is in reach at the left, the panels at the right, and while a gamepad moves
    /// through them its buttons along the foot.
    fn wings(&self, full: Rect) -> Vec<Part> {
        let state = self.state;
        let gap = self.look.gap();
        let top = self.bar("top", full, Keep::Top, self.header(Vec::new()));
        let foot = (self.state.moved_by_pad)
            .then(|| self.bar("prompts", full, Keep::Bottom, self.prompts()));
        let y = top.rect[1] + top.rect[3] + gap;
        let end = foot.as_ref().map(|foot| foot.rect[1] - gap);
        let height = end.unwrap_or(full[1] + full[3]) - y;
        let quick = self
            .streams()
            .into_iter()
            .chain([Node::group("tools", quick::tools(state))])
            .chain(quick::soft_keys(state))
            .chain(quick::reach(state));
        // Nothing is on the screen twice.
        let leave = [Node::group("leave", panels::leaving(state))];
        let shown: Vec<Node> = self
            .view(false)
            .into_iter()
            .filter_map(|card| card.beside(&leave))
            .collect();
        let quick = quick
            .filter_map(|node| node.beside(&shown))
            .chain(leave)
            .collect();
        let left = [full[0], y, self.px(330.0), height];
        let wide = self.px(600.0).min(full[2] - left[2] - gap);
        let right = [full[0] + full[2] - wide, y, wide, height];
        let views = Rows {
            head: vec![self.tabs()],
            body: shown,
            ..Rows::default()
        };
        let mut parts = vec![
            top,
            self.panel(
                "left",
                "side",
                Ground::Panel,
                left,
                Keep::Top,
                Rows {
                    body: quick,
                    ..Rows::default()
                },
            ),
            self.panel("right", "body", Ground::Panel, right, Keep::Top, views),
        ];
        parts.extend(foot);
        parts
    }

    /// The keys a phone lacks, over the picture's view and the one the interface opens with, which is
    /// another for a room and for who is given the keyboard of somebody else's session. They would be in
    /// the way of the others.
    fn soft_keys(&self) -> Option<Node> {
        let now = View::current(self.state);
        let first = View::available(self.state).first().map(|(_, view)| *view);
        let opens = now == View::Video || first == Some(now);
        quick::soft_keys(self.state).filter(|_| opens)
    }

    /// The buttons of a gamepad that move through the interface, while one does.
    fn prompts(&self) -> Node {
        let t = self.state.translator();
        let says = [
            (prompt::DPAD, "client.move"),
            (prompt::A, "client.select"),
            (prompt::LB, "client.previousView"),
            (prompt::RB, "client.nextView"),
            (prompt::B, "files.goBack"),
        ];
        let row = says
            .into_iter()
            .map(|(glyph, name)| {
                Node::new(format!("prompt:{name}"), t.t(name), What::Prompt(glyph))
                    .wide(Width::Words)
            })
            .chain([Node::group("prompts:rest", Vec::new())])
            .collect();
        Node::bar("prompts", row)
    }

    /// The hub over the whole window.
    fn hub(&self) -> Part {
        let state = self.state;
        let t = state.translator();
        let mut row = vec![Node::new(
            "brand",
            t.t("hub.title"),
            What::Brand {
                sub: crate::tree::clean(state.app_title()),
                good: true,
            },
        )];
        row.extend(hub::tools(state).into_iter().map(|node| {
            let words = node.tone == Tone::Primary && !self.is_narrow();
            node.wide(if words {
                Width::Words
            } else {
                Width::Own(if self.look.touch { 48.0 } else { 40.0 })
            })
        }));
        let mut head = vec![
            Node::bar("hub_header", row),
            Node::group("hub_tabs", hub::tabs(state)),
        ];
        head.extend(hub::microphone(state));
        let rows = Rows {
            head,
            body: hub::body(state),
            foot: if self.state.moved_by_pad {
                vec![self.prompts()]
            } else {
                Vec::new()
            },
            ..Rows::default()
        };
        self.panel("hub", "body", Ground::Page, self.safe, Keep::Top, rows)
    }

    /// Moves a part toward the edge it comes from by `away` of its way.
    fn slide(&self, part: &mut Part, away: f32) {
        let [x, y, w, h] = part.rect;
        let (dx, dy) = match part.id {
            "left" => (-(x + w) * away, 0.0),
            "right" => ((self.metrics.width as f32 - x) * away, 0.0),
            "top" => (0.0, -(y + h) * away),
            _ => (0.0, (self.metrics.height as f32 - y) * away),
        };
        let shift = |rect: &mut Rect| {
            rect[0] += dx;
            rect[1] += dy;
        };
        shift(&mut part.rect);
        part.areas.iter_mut().for_each(|area| shift(&mut area.view));
        for item in &mut part.items {
            shift(&mut item.rect);
            if let Some(clip) = &mut item.clip {
                shift(clip);
            }
        }
    }

    /// What opens the interface.
    fn handle(&self) -> Part {
        let state = self.state;
        let [x, y, _w, h] = self.safe;
        if state.active_shell == UiShellId::Classic {
            let (_, fy, _) = state.activator.effective_position(UiShellId::Classic);
            // A finger's target reaches further than the bar that is drawn in it.
            let wide = if self.look.touch {
                48.0
            } else {
                classic_bar_middle(state) + self.px(2.25)
            };
            let high = self.px(60.0).min(h);
            let top = (y + fy.clamp(0.0, 1.0) * h - high * 0.5).clamp(y, (y + h - high).max(y));
            let seen = if state.activator.auto_hide
                && !state.activator.dragging
                && !state.dashboard_open
            {
                state.activator.visibility
            } else {
                1.0
            };
            let label = state.translator().t(if state.dashboard_open {
                "topMenu.hideToolbar"
            } else {
                "topMenu.showToolbar"
            });
            let node = Node::new(
                "activator",
                label,
                What::Handle {
                    figure: String::new(),
                    out: 0.0,
                    seen,
                    open: state.dashboard_open,
                },
            )
            .with_hint(state.translator().t("sections.shortcuts.openMenu"))
            .acting(Act::named("activator"));
            let rect = [x, top, wide, high];
            let mut flow = Flow::new(self.look);
            flow.place(node, rect);
            return Part {
                items: flow.out,
                ..Part::new("handle", rect, Ground::Bare)
            };
        }
        let (fx, fy, edge) = state.activator.effective_position(state.active_shell);
        let along = !ActivatorState::is_vertical_edge(edge);
        let telling = state.activator.telling_ms > 0 && !state.activator.dragging;
        let out = if telling {
            1.0
        } else if self.look.touch || state.activator.dragging {
            0.0
        } else {
            state.motion.activator_hover.current.clamp(0.0, 1.0)
        };
        let rest = match (self.look.touch, along) {
            (true, true) => [60.0, 48.0],
            (true, false) => [48.0, 60.0],
            (false, true) => [56.0, 8.0],
            (false, false) => [8.0, 56.0],
        };
        let [x, y, w, h] = self.safe;
        let latest = state.telemetry.latest().copied().unwrap_or_default();
        let (name, figure) = if telling {
            let chord = !state.device.touch && state.on("keyboard_shortcuts");
            let chord = if chord { panels::session::OPENS } else { "" };
            let name = state.translator().t("client.controlsHere").to_owned();
            (name, chord.to_owned())
        } else if state.recording.active {
            let clock = panels::session::clock(state.recording.elapsed_secs as f32);
            (crate::tree::clean(state.app_title()), clock)
        } else {
            let figure = format!("{:.0} fps", latest.fps);
            (crate::tree::clean(state.app_title()), figure)
        };
        let open = if telling {
            let small = self.look.small();
            let words = measure_text(Face::Bold, small, &self.look.case(&name)).0;
            let chord = measure_text(Face::MonoBold, small, &figure).0;
            let high = self.px(if self.look.touch { 48.0 } else { 34.0 });
            [words + chord + high + self.px(32.0), high]
        } else {
            [self.px(168.0), self.px(34.0)]
        };
        let wide = (rest[0] + (open[0] - rest[0]) * out).min(w);
        let high = (rest[1] + (open[1] - rest[1]) * out).min(h);
        let within = |from: f32, room: f32, size: f32, at: f32| {
            (from + at.clamp(0.0, 1.0) * room - size * 0.5)
                .clamp(from, (from + room - size).max(from))
        };
        let at = match edge {
            ActivatorEdge::Top => [within(x, w, wide, fx), y],
            ActivatorEdge::Bottom => [within(x, w, wide, fx), y + h - high],
            ActivatorEdge::Left => [x, within(y, h, high, fy)],
            ActivatorEdge::Right => [x + w - wide, within(y, h, high, fy)],
            ActivatorEdge::Free => [within(x, w, wide, fx), within(y, h, high, fy)],
        };
        let seen = if state.activator.auto_hide && !state.activator.dragging {
            state.activator.visibility
        } else {
            1.0
        };
        let handle = What::Handle {
            figure,
            out,
            seen,
            open: state.dashboard_open,
        };
        let node = Node::new("activator", name, handle)
            .with_hint(state.translator().t("sections.shortcuts.openMenu"))
            .acting(Act::named("activator"));
        let rect = [at[0], at[1], wide, high];
        let mut flow = Flow::new(self.look);
        flow.place(node, rect);
        Part {
            items: flow.out,
            ..Part::new("handle", rect, Ground::Bare)
        }
    }

    /// The figures over the stream.
    fn overlay(&self) -> Option<Part> {
        let state = self.state;
        let held = &state.stats_overlay;
        let [x, y, w, h] = self.safe;
        if state.active_shell == UiShellId::Classic && held.mode == StatsOverlayMode::CompactStrip {
            let (items, total_w) = classic::stream_strip(state);
            let width = self.px(total_w).min((w - self.px(16.0)).max(80.0));
            let height = self.px(36.0);
            let left = x + (w - width) * 0.5;
            let top = y + self.px(8.0);
            let pad_x = self.px(8.0);
            let pad_y = self.px(4.0);
            let mut flow = Flow::new(self.look);
            flow.place(
                Node::bar("classic:strip", items),
                [
                    left + pad_x,
                    top + pad_y,
                    (width - pad_x * 2.0).max(1.0),
                    (height - pad_y * 2.0).max(1.0),
                ],
            );
            return Some(Part {
                items: flow.out,
                ..Part::new("stats_overlay", [left, top, width, height], Ground::Bare)
            });
        }
        let (width, rows) = match held.mode {
            StatsOverlayMode::Off => return None,
            StatsOverlayMode::CompactStrip => (
                self.px(400.0),
                Rows {
                    body: vec![Node::bar("strip", quick::strip(state))],
                    ..Rows::default()
                },
            ),
            StatsOverlayMode::FullPanel => {
                let t = state.translator();
                let title = Node::text(
                    "stats_overlay:title",
                    t.t("sections.stats.title"),
                    crate::tree::Prose::Heading,
                );
                let head = Node::bar(
                    "stats_overlay:head",
                    vec![
                        title,
                        quick::overlay_button(state, "stats_overlay:expand"),
                        quick::overlay_button(state, "stats_overlay:close"),
                    ],
                );
                (
                    self.px(340.0),
                    Rows {
                        head: vec![head],
                        body: View::Stats
                            .cards(state)
                            .into_iter()
                            .filter(|card| card.id != "card:overlay")
                            .collect(),
                        ..Rows::default()
                    },
                )
            }
        };
        let width = width.min(w);
        let room = [x, y, width, h];
        let mut part = self.panel(
            "stats_overlay",
            "overlay",
            Ground::Panel,
            room,
            Keep::Top,
            rows,
        );
        let to = [
            (x + held.x_frac.clamp(0.0, 1.0) * w)
                .min(x + w - width)
                .max(x),
            (y + held.y_frac.clamp(0.0, 1.0) * h)
                .min(y + h - part.rect[3])
                .max(y),
        ];
        let (dx, dy) = (to[0] - part.rect[0], to[1] - part.rect[1]);
        let shift = |rect: &mut Rect| {
            rect[0] += dx;
            rect[1] += dy;
        };
        shift(&mut part.rect);
        part.areas.iter_mut().for_each(|area| shift(&mut area.view));
        for item in &mut part.items {
            shift(&mut item.rect);
            if let Some(clip) = &mut item.clip {
                shift(clip);
            }
        }
        Some(part)
    }

    /// The cameras of a room down the far side of the stream, as many as have room there.
    fn faces(&self) -> Option<Part> {
        let [x, y, w, h] = self.safe;
        let (edge, gap) = (self.px(12.0), self.look.gap());
        let wide = self.px(if self.is_narrow() { 96.0 } else { 148.0 });
        let high = wide * 0.75;
        // The window's own badges of an open camera and microphone stand over them.
        let badges = panels::room::is_open(self.state);
        let from = if badges { self.px(36.0) } else { edge };
        let fit = ((h - from - edge + gap) / (high + gap)).floor().max(0.0) as usize;
        let mut faces = panels::room::faces(self.state);
        faces.truncate(fit);
        if faces.is_empty() || w < wide * 2.0 {
            return None;
        }
        let left = x + w - edge - wide;
        let mut flow = Flow::new(self.look);
        let mut top = y + from;
        for face in faces {
            flow.place(face, [left, top, wide, high]);
            top += high + gap;
        }
        Some(Part {
            items: flow.out,
            ..Part::new(
                "faces",
                [left, y + from, wide, top - gap - y - from],
                Ground::Bare,
            )
        })
    }

    /// A dialog in the middle of the window, or over all of a narrow one.
    fn dialog(&self, open: dialogs::Dialog) -> Part {
        let [x, y, w, h] = self.safe;
        let edge = self.px(if self.is_narrow() { 4.0 } else { 16.0 });
        let max_w = (w - edge * 2.0).max(1.0);
        let max_h = (h - edge * 2.0).max(1.0);
        let target_w = self.px(open.size[0]).min(max_w);
        let target_h = self.px(open.size[1]).min(max_h);
        let motion = &self.state.motion;
        let (width, height) = if motion.gpu_animated && motion.dialog_w.current > 1.0 {
            (
                motion.dialog_w.current.max(120.0).min(max_w),
                motion.dialog_h.current.max(120.0).min(max_h),
            )
        } else {
            (target_w, target_h)
        };
        let t = self.state.translator();
        let close = Node::button(
            "modal:close",
            t.t("common.close"),
            Act::named("modal:close"),
        )
        .with_icon(crate::icons::ui::CLOSE)
        .wide(Width::Own(if self.look.touch { 48.0 } else { 38.0 }));
        let title = Node::text("dialog:title", open.title, crate::tree::Prose::Heading);
        let mut head = vec![Node::bar("dialog:head", vec![title, close])];
        head.extend(open.head);
        let foot = if open.foot.is_empty() {
            Vec::new()
        } else {
            vec![Node::group("dialog:foot", open.foot)]
        };
        let slide_y = if motion.gpu_animated {
            (1.0 - motion.dialog_open.current.clamp(0.0, 1.0)) * self.px(18.0)
        } else {
            0.0
        };
        let room = [
            x + (w - width) * 0.5,
            y + (h - height) * 0.5 + slide_y,
            width,
            height,
        ];
        self.panel(
            "dialog",
            "dialog",
            Ground::Dialog,
            room,
            Keep::Middle,
            Rows {
                head,
                body: open.body,
                foot,
                fill_height: open.fill_height,
            },
        )
    }

    /// The list of the choice that is open, under it or above it, whichever has the room.
    fn list(&self, scene: &Scene) -> Option<Part> {
        if self.state.open_list.is_empty() {
            return None;
        }
        let from = scene
            .open()
            .find(|item| item.node.id == self.state.open_list)?;
        let [x, y, w, h] = self.safe;
        let picks = from.node.children.clone();
        let pad = self.px(if self.is_narrow() { 10.0 } else { 14.0 });
        let width = from.rect[2].max(self.px(220.0)).min(w);
        let wanted = Flow::new(self.look).stack_height(&picks, width - pad * 2.0) + pad * 2.0;
        let below = y + h - (from.rect[1] + from.rect[3]) - self.px(8.0);
        let above = from.rect[1] - y - self.px(8.0);
        let left = from.rect[0].min(x + w - width).max(x);
        let pop_away = if self.state.motion.gpu_animated {
            1.0 - self.state.motion.popup_open.current.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (room, keep) = if wanted <= below || below >= above {
            (
                [
                    left,
                    from.rect[1] + from.rect[3] + self.px(4.0) - pop_away * self.px(8.0),
                    width,
                    wanted.min(below),
                ],
                Keep::Top,
            )
        } else {
            let height = wanted.min(above);
            (
                [
                    left,
                    from.rect[1] - self.px(4.0) - height + pop_away * self.px(8.0),
                    width,
                    height,
                ],
                Keep::Bottom,
            )
        };
        Some(self.panel(
            "list",
            "list",
            Ground::Popup,
            room,
            keep,
            Rows {
                body: picks,
                ..Rows::default()
            },
        ))
    }

    /// Tooltip explaining why a control is off or what it does, placed below or above it.
    fn why(&self, scene: &Scene) -> Option<Part> {
        let asked = self.state.asked_why.as_ref()?;
        let from = scene
            .open()
            .find(|item| item.node.id == *asked && !item.node.hint.is_empty())?;
        let node = Node::notice(WHY, from.node.hint.clone(), None);
        let [x, y, w, h] = self.safe;
        let mut flow = Flow::new(self.look);
        let measured =
            measure_text(Face::Regular, self.look.body(), &from.node.hint).0 + self.px(54.0);
        let width = measured.clamp(self.px(120.0), self.px(280.0)).min(w);
        let height = flow.height(&node, width);
        let left = (from.rect[0] + (from.rect[2] - width) * 0.5).clamp(x, (x + w - width).max(x));
        let gap = self.px(4.0);
        let under = from.rect[1] + from.rect[3] + gap;
        let top = if under + height <= y + h {
            under
        } else {
            (from.rect[1] - gap - height).max(y)
        };
        let rect = [left, top, width, height];
        flow.place(node, rect);
        Some(Part {
            items: flow.out,
            ..Part::new(WHY, rect, Ground::Bare)
        })
    }

    /// The notices, the newest at the top.
    fn notices(&self, handle: Option<Rect>) -> Vec<Part> {
        let [x, y, w, _] = self.safe;
        let width = self.px(380.0).min(w - self.px(16.0));
        let mut top = y + self.px(10.0);
        let mut out = Vec::new();
        for (id, node) in quick::notices(self.state).into_iter().rev() {
            let mut flow = Flow::new(self.look);
            let mut rect = [x + (w - width) * 0.5, top, width, flow.height(&node, width)];
            if let Some(handle) = handle.filter(|handle| meet(rect, *handle)) {
                rect = self.beside(rect, handle);
                rect[3] = flow.height(&node, rect[2]);
            }
            flow.place(node, rect);
            out.push(Part {
                items: flow.out,
                ..Part::new(id, rect, Ground::Popup)
            });
            top = rect[1] + rect[3] + self.look.gap();
        }
        out
    }

    /// A notice's place where nothing of it lies under the handle: beside it, or below one that takes
    /// too much of the line.
    fn beside(&self, notice: Rect, handle: Rect) -> Rect {
        let [x, _, w, _] = self.safe;
        let gap = self.look.gap();
        let left = handle[0] + handle[2] + gap;
        let (from, to) = if handle[0] + handle[2] * 0.5 < x + w * 0.5 {
            (left.max(notice[0]), notice[0] + notice[2])
        } else {
            (notice[0], (handle[0] - gap).min(notice[0] + notice[2]))
        };
        if to - from >= notice[2] * 0.7 {
            [from, notice[1], to - from, notice[3]]
        } else {
            [notice[0], handle[1] + handle[3] + gap, notice[2], notice[3]]
        }
    }
}

/// Whether two rectangles have a part in common.
fn meet(a: Rect, b: Rect) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}
