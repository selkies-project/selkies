/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Drawing a scene: one painter for every node, told apart by its look's data alone.
//!
//! Every node is reported to the canvas's inspector as it is drawn, from the scene, so what the
//! agent audits is what is on the screen. A position inside a node is given from the side its
//! language starts from ([`Painter::cut`]).

use std::collections::HashMap;

use crate::draw::{Canvas, TextAlign};
use crate::font::{self, Face};
use crate::icons::ui as icon;
use crate::inspect::{ElementRole, RegionKind};
use crate::layout::{BESIDE_BAR, Flow, Ground, Part, Placed, Rect, Scene, lines};
use crate::look::{Cards, Look, Picked, Track};
use crate::state::{Editing, UiMotion, UiState};
use crate::theme::Color;
use crate::tree::{Node, Picture, Prose, Tone, What, Width};
use crate::ui_kit;

/// Paints the scenes of one look.
pub struct Painter<'a> {
    /// The canvas painted on.
    pub canvas: &'a mut Canvas,
    /// The look painted in.
    pub look: &'a Look,
    /// What the pictures and the motion are read from.
    pub state: &'a UiState,
    /// Where each region that scrolls stands: its name, its position, and how far it is pulled.
    pub scrolled: &'a dyn Fn(&str) -> (f32, f32),
    /// The control that has the focus, where the focus is to be seen.
    pub focus: Option<&'a str>,
}

/// The color a thing's name gives it, the same one every time.
fn own_color(name: &str) -> Color {
    const COLORS: [u32; 6] = [0x2563eb, 0x047857, 0x9333ea, 0xb45309, 0xbe185d, 0x0e7490];
    let sum = name.bytes().fold(7_usize, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(usize::from(byte))
    });
    Color::hex(COLORS[sum % COLORS.len()])
}

/// The role a node is reported with.
const fn role(what: &What) -> ElementRole {
    match what {
        What::Card { .. } | What::Group | What::Bar | What::Status { .. } => ElementRole::Card,
        What::Handle { .. } => ElementRole::Beacon,
        What::Button { .. } => ElementRole::Button,
        What::Chip { .. } | What::Pick { .. } => ElementRole::Chip,
        What::Switch { .. } => ElementRole::Toggle,
        What::Slider { .. } => ElementRole::Slider,
        What::Choice | What::Select { .. } | What::Item { .. } => ElementRole::ListItem,
        What::Tab { .. } => ElementRole::Tab,
        What::Field { .. } => ElementRole::Input,
        What::Graph { .. }
        | What::Parts(_)
        | What::Ring { .. }
        | What::Meter { .. }
        | What::Pad(_) => ElementRole::Chart,
        What::Text(_)
        | What::Cover(..)
        | What::Figure { .. }
        | What::Line { .. }
        | What::Brand { .. }
        | What::Code { .. }
        | What::Prompt(_) => ElementRole::Label,
    }
}

impl Painter<'_> {
    /// Paints a scene from the back to the front.
    pub fn scene(&mut self, scene: &Scene) {
        for part in &scene.parts {
            self.part(part);
        }
    }

    /// Paints what a part stands on, then what is on it.
    fn part(&mut self, part: &Part) {
        let kind = match part.ground {
            Ground::Dialog | Ground::Popup => RegionKind::Modal,
            Ground::Bar => RegionKind::Chrome,
            Ground::Panel | Ground::Page => RegionKind::Content,
            Ground::Bare => RegionKind::Osd,
        };
        self.canvas.begin_region(kind, part.id, part.rect);
        self.ground(part);
        let mut clip = None;
        for item in &part.items {
            if item.clip != clip {
                if clip.is_some() {
                    self.canvas.pop_clip();
                }
                if let Some(next) = item.clip {
                    self.canvas.push_clip(next);
                }
                clip = item.clip;
            }
            if item
                .clip
                .is_none_or(|c| item.rect[1] < c[1] + c[3] && item.rect[1] + item.rect[3] > c[1])
            {
                self.node(item);
            }
            // After it is painted, for its contrast with what it stands on, and also where it is
            // scrolled out of sight, so that it can be reached.
            self.report(item);
        }
        if clip.is_some() {
            self.canvas.pop_clip();
        }
        for area in &part.areas {
            self.canvas
                .register_scroll_area(area.id, area.view, area.height);
            let (at, pulled) = (self.scrolled)(area.id);
            let p = &self.look.palette;
            ui_kit::draw_scrollbar(
                self.canvas,
                area.view,
                self.state.locale.is_rtl(),
                at,
                pulled,
                area.height,
                p.text_muted.with_alpha(150),
            );
        }
        self.canvas.end_region();
    }

    /// Tells the inspector of a node.
    fn report(&mut self, item: &Placed) {
        let node = &item.node;
        let control = node.is_control();
        let shows = matches!(
            node.what,
            What::Graph { .. }
                | What::Figure { .. }
                | What::Line { .. }
                | What::Text(_)
                | What::Cover(..)
        );
        if control || shows {
            let _ = self.canvas.tag_element(
                &node.id,
                role(&node.what),
                &node.name,
                item.rect,
                control && self.focus == Some(node.id.as_str()),
                control && !node.disabled,
                None,
                None,
            );
        }
    }

    /// The part of `rect` that starts `from` its near side and is `width` wide.
    fn cut(&self, rect: Rect, from: f32, width: f32) -> Rect {
        let left = if self.is_rtl() {
            rect[0] + rect[2] - from - width
        } else {
            rect[0] + from
        };
        [left, rect[1], width.max(0.0), rect[3]]
    }

    /// Whether the language is written from the right.
    const fn is_rtl(&self) -> bool {
        self.state.locale.is_rtl()
    }

    /// Writes one line in `rect`, cut short to fit.
    fn write(
        &mut self,
        rect: Rect,
        size: f32,
        face: Face,
        ink: Color,
        align: TextAlign,
        words: &str,
    ) {
        let align = match (align, self.is_rtl()) {
            (TextAlign::Left, true) => TextAlign::Right,
            (TextAlign::Right, true) => TextAlign::Left,
            (other, _) => other,
        };
        let words = font::fit_text(face, size, words, rect[2]);
        let _ = self
            .canvas
            .text_clipped_face(rect, size, face, ink, align, &words);
    }

    /// Fills a shape with this look's corners.
    fn fill(&mut self, rect: Rect, corner: f32, color: Color) {
        if self.look.cut {
            self.canvas.chamfer_rect(rect, corner, color);
        } else {
            self.canvas.rounded_rect(rect, corner, color);
        }
    }

    /// Draws the edge of a shape with this look's corners.
    fn edge(&mut self, rect: Rect, corner: f32, width: f32, color: Color) {
        if self.look.cut {
            self.canvas.chamfer_outline(rect, corner, width, color);
        } else {
            self.canvas.outline(rect, corner, width, color);
        }
    }

    /// Paints what a part stands on.
    fn ground(&mut self, part: &Part) {
        let look = self.look;
        let p = &look.palette;
        let corner = look.corners[0].min(part.rect[3] * 0.5);
        match part.ground {
            Ground::Bare => return,
            Ground::Page => {
                self.canvas.fill_rect(part.rect, p.bg_canvas);
                return;
            }
            Ground::Dialog => {
                let all = self.canvas.metrics().viewport_rect();
                self.canvas
                    .fill_rect(all, Color::rgba(0, 0, 0, if look.dark { 150 } else { 96 }));
            }
            _ => {}
        }
        let solid = matches!(part.ground, Ground::Dialog | Ground::Popup);
        let surface = if solid {
            p.surface_1.with_alpha(255)
        } else {
            p.surface_1
        };
        self.canvas.shadow(
            part.rect,
            corner,
            22.0,
            8.0,
            Color::rgba(0, 0, 0, if look.dark { 150 } else { 60 }),
        );
        self.fill(part.rect, corner, surface);
        self.edge(part.rect, corner, 1.0, p.border_strong);
        if look.ribbon
            && matches!(part.ground, Ground::Panel | Ground::Dialog)
            && part.rect[2] > corner * 2.0
        {
            let line = [
                part.rect[0] + corner,
                part.rect[1],
                part.rect[2] - corner * 2.0,
                look.px(2.0),
            ];
            self.canvas
                .grad_h(line, 0.0, look.gradient[0], look.gradient[1]);
        }
    }

    /// How far a pointer's presence on a control shows, from 0 to 1.
    fn warmth(&self, node: &Node) -> f32 {
        if node.disabled || self.look.touch {
            return 0.0;
        }
        if self.canvas.is_gpu() {
            self.state.motion.hover_value(&node.id)
        } else {
            f32::from(u8::from(
                self.state.hovered_id.as_deref() == Some(node.id.as_str()),
            ))
        }
    }

    /// The surface under what stands on a panel, as opaque as it looks.
    fn under(&self) -> Color {
        self.look
            .palette
            .surface_1
            .blend_over(self.look.palette.bg_canvas)
    }

    /// Paints a control's shape in the state it is in, and returns the ink for its words.
    fn shape(&mut self, item: &Placed, on: f32) -> Color {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let corner = look.corners[2];
        let warm = self.warmth(node);
        let primary = node.tone == Tone::Primary;
        let filled = primary || (on > 0.5 && look.picked == Picked::Filled);
        let mut ground = p.surface_2.lerp(p.surface_3, warm).blend_over(self.under());
        let mut edge = p.border_subtle;
        let ink;
        if filled {
            let [from, to] = look.gradient;
            if look.cut {
                self.fill(rect, corner, from);
            } else {
                self.canvas.grad_h(rect, corner, from, to);
            }
            ground = from.lerp(to, 0.5);
            edge = from.with_alpha(200);
            ink = look.ink_on(ground);
        } else {
            let tint = match node.tone {
                Tone::Danger => Some(p.danger),
                Tone::Accent => Some(look.gradient[1]),
                _ => None,
            };
            if let Some(tint) = tint {
                ground = ground.lerp(tint, 0.16 + warm * 0.08);
                edge = tint.with_alpha(150);
            }
            if on > 0.0 {
                ground = ground.lerp(p.accent, 0.22 * on);
                edge = if on > 0.5 { p.accent } else { edge };
            }
            self.fill(rect, corner, ground);
            let wanted = if node.tone == Tone::Danger {
                p.danger
            } else if on > 0.5 {
                p.accent
            } else {
                p.text_primary
            };
            ink = look.legible(wanted, ground);
        }
        self.edge(
            rect,
            corner,
            if on > 0.5 && !filled { 1.5 } else { 1.0 },
            edge,
        );
        self.ring(node, rect, corner);
        if node.disabled {
            ink.lerp(ground, 0.5)
        } else {
            ink
        }
    }

    /// Paints the ring of the focus around a control that has it.
    fn ring(&mut self, node: &Node, rect: Rect, corner: f32) {
        if self.focus == Some(node.id.as_str()) {
            let out = [rect[0] - 2.0, rect[1] - 2.0, rect[2] + 4.0, rect[3] + 4.0];
            let halo = self.look.palette.focus_halo;
            let halo = if halo.contrast_ratio(self.under()) >= 3.0 {
                halo
            } else {
                self.look.palette.text_primary
            };
            self.edge(out, corner + 2.0, 2.0, halo);
        }
    }

    /// How far a node that is on or off has slid to where it is, from 0 to 1.
    fn slid(&self, node: &Node, on: bool) -> f32 {
        if self.canvas.is_gpu() {
            self.state.motion.toggle_value(&node.id, on)
        } else {
            f32::from(u8::from(on))
        }
    }

    /// Paints one node.
    fn node(&mut self, item: &Placed) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let (body, small) = (look.body(), look.small());
        match &node.what {
            What::Group | What::Bar => {}
            What::Prompt(glyph) => {
                let at = self.cut(rect, 0.0, look.px(22.0));
                self.canvas.prompt_glyph(
                    at,
                    look.px(17.0),
                    glyph,
                    look.legible(p.focus_halo, self.under()),
                );
                let words = self.cut(rect, look.px(26.0), rect[2] - look.px(26.0));
                self.write(
                    words,
                    small,
                    Face::Regular,
                    p.text_secondary,
                    TextAlign::Left,
                    &node.name,
                );
            }
            What::Handle { figure, out, seen } => self.handle(item, figure, *out, *seen),
            What::Card { aside } => self.card(item, aside),
            What::Choice => {
                if !node.name.is_empty() {
                    let line = [rect[0], rect[1], rect[2], look.px(16.0)];
                    self.write(
                        line,
                        small,
                        Face::Regular,
                        p.text_secondary,
                        TextAlign::Left,
                        &node.name,
                    );
                }
            }
            What::Button { sub } => self.button(item, 0.0, sub),
            What::Chip { on, sub } | What::Pick { on, sub } => {
                let on = self.slid(node, *on);
                self.button(item, on, sub);
            }
            What::Tab { on } => self.tab(item, *on),
            What::Switch { on } => {
                let slid = self.slid(node, *on);
                self.row(item, p.accent, *on);
                let (w, h) = (look.px(38.0), look.px(20.0));
                let at = self.cut(rect, rect[2] - w - look.px(12.0), w);
                let knob = [at[0], rect[1] + (rect[3] - h) * 0.5, w, h];
                let lit = if self.is_rtl() {
                    [look.gradient[1], look.gradient[0]]
                } else {
                    look.gradient
                };
                let shown = if self.is_rtl() { 1.0 - slid } else { slid };
                let off = if look.dark {
                    Color::hex(0x05070b)
                } else {
                    p.text_muted
                };
                if self.is_rtl() {
                    // The knob starts from the other side, so the track is lit the other way round.
                    ui_kit::toggle_switch_animated(
                        self.canvas,
                        knob,
                        shown,
                        off,
                        off,
                        if *on { lit[0] } else { off },
                        false,
                        false,
                    );
                } else {
                    ui_kit::toggle_switch_animated(
                        self.canvas,
                        knob,
                        shown,
                        lit[0],
                        lit[1],
                        off,
                        false,
                        false,
                    );
                }
                let ink = if node.disabled {
                    p.text_muted
                } else {
                    p.text_primary
                };
                let room = self.cut(rect, look.px(12.0), rect[2] - w - look.px(36.0));
                let words = lines(look.faces[0], body, &node.name, room[2], 2);
                self.paragraph(room, body, look.faces[0], ink, &words);
            }
            What::Slider { at, value, .. } => self.slider(item, *at, value),
            What::Select { value } => {
                let _ = self.shape(item, 0.0);
                let ink = if node.disabled {
                    p.text_muted
                } else {
                    p.text_primary
                };
                let inner = self.cut(rect, look.px(12.0), rect[2] - look.px(40.0));
                let name = font::measure_text(look.faces[0], body, &node.name)
                    .0
                    .min(inner[2] * 0.6);
                let left = self.cut(inner, 0.0, name);
                self.write(
                    left,
                    body,
                    look.faces[0],
                    if node.disabled {
                        p.text_muted
                    } else {
                        p.text_secondary
                    },
                    TextAlign::Left,
                    &node.name,
                );
                let right = self.cut(inner, name + look.gap(), inner[2] - name - look.gap());
                self.write(right, body, Face::Bold, ink, TextAlign::Right, value);
                let mark = self.cut(rect, rect[2] - look.px(26.0), look.px(16.0));
                self.canvas
                    .icon(mark, look.px(13.0), icon::CHEVRON_DOWN, p.text_secondary);
            }
            What::Text(prose) => {
                let (face, size) = Flow::new(look).prose(*prose);
                let ink = match prose {
                    Prose::Heading => p.text_primary,
                    Prose::Body | Prose::Console => p.text_secondary,
                    Prose::Alarm => look.legible(p.danger, self.under()),
                };
                // Beside a cover there may be room for fewer.
                let room = (rect[3] / (size * 1.4)).round().max(1.0) as usize;
                let words = lines(face, size, &node.name, rect[2], prose.lines().min(room));
                self.paragraph(rect, size, face, ink, &words);
            }
            What::Cover(texture, size) => {
                self.picture(rect, &Picture::Texture(*texture, *size), "");
            }
            What::Figure { value, bad } => {
                self.fill(rect, look.corners[2], p.surface_2);
                self.edge(rect, look.corners[2], 1.0, p.border_subtle);
                let inner = self.cut(rect, look.px(9.0), rect[2] - look.px(18.0));
                let top = [inner[0], rect[1] + look.px(6.0), inner[2], look.px(16.0)];
                let foot = [inner[0], rect[1] + look.px(24.0), inner[2], look.px(18.0)];
                self.write(
                    top,
                    small,
                    Face::Regular,
                    p.text_muted,
                    TextAlign::Left,
                    &look.case(&node.name),
                );
                let ink = if *bad { p.warning } else { p.text_primary };
                self.write(foot, body, Face::MonoBold, ink, TextAlign::Left, value);
            }
            What::Line { value, good } => {
                let folded = Flow::is_folded(look, node, rect[2]);
                let whole = rect;
                let half = [rect[0], rect[1], rect[2], rect[3] * 0.5];
                let rect = if folded { half } else { rect };
                let name = if folded {
                    rect[2]
                } else {
                    font::measure_text(Face::Regular, body, &node.name).0
                };
                let left = self.cut(rect, 0.0, name);
                self.write(
                    left,
                    body,
                    Face::Regular,
                    p.text_secondary,
                    TextAlign::Left,
                    &node.name,
                );
                let mark = if good.is_some() { look.px(14.0) } else { 0.0 };
                let (rect, name) = if folded {
                    let below = [whole[0], whole[1] + half[3], whole[2], half[3]];
                    (below, -look.gap())
                } else {
                    (rect, name)
                };
                let right = self.cut(rect, name + look.gap(), rect[2] - name - look.gap() - mark);
                self.write(
                    right,
                    body,
                    Face::Mono,
                    p.text_primary,
                    TextAlign::Right,
                    value,
                );
                if let Some(good) = good {
                    let at = self.cut(rect, rect[2] - look.px(8.0), look.px(8.0));
                    let color = if *good { p.success } else { p.warning };
                    self.canvas.circle(
                        [at[0] + at[2] * 0.5, rect[1] + rect[3] * 0.5],
                        look.px(3.5),
                        color,
                    );
                }
            }
            What::Meter { at, value } => {
                let top = [rect[0], rect[1], rect[2], look.px(20.0)];
                self.write(
                    top,
                    small,
                    Face::Regular,
                    p.text_secondary,
                    TextAlign::Left,
                    &node.name,
                );
                self.write(
                    top,
                    small,
                    Face::MonoBold,
                    look.legible(look.figure, self.under()),
                    TextAlign::Right,
                    value,
                );
                let bar = [rect[0], rect[1] + look.px(24.0), rect[2], look.px(6.0)];
                self.bar(bar, *at);
            }
            What::Graph { series, value } => {
                self.fill(rect, look.corners[2], p.surface_2);
                self.edge(rect, look.corners[2], 1.0, p.border_subtle);
                let inner = self.cut(rect, look.px(9.0), rect[2] - look.px(18.0));
                let top = [inner[0], rect[1] + look.px(5.0), inner[2], look.px(18.0)];
                self.write(
                    top,
                    small,
                    Face::Regular,
                    p.text_secondary,
                    TextAlign::Left,
                    &look.case(&node.name),
                );
                self.write(
                    top,
                    small,
                    Face::MonoBold,
                    look.legible(look.figure, self.under()),
                    TextAlign::Right,
                    value,
                );
                let plot = [
                    inner[0],
                    rect[1] + look.px(26.0),
                    inner[2],
                    rect[3] - look.px(34.0),
                ];
                let most = series.iter().copied().fold(1.0, f32::max) * 1.15;
                let line = look.gradient[0];
                self.canvas
                    .area_sparkline(plot, series, most, line, line.with_alpha(70));
            }
            What::Parts(parts) => self.parts(item, parts),
            What::Ring { at, value, sub } => {
                let side = rect[3].min(look.px(54.0));
                let place = self.cut(rect, 0.0, side);
                let center = [place[0] + side * 0.5, rect[1] + rect[3] * 0.5];
                let radius = side * 0.5 - look.px(3.0);
                self.canvas.arc_ring(
                    center,
                    radius,
                    look.px(4.0),
                    *at,
                    p.surface_3,
                    look.gradient[1],
                    look.gradient[0],
                );
                self.write(
                    [place[0], center[1] - look.px(10.0), side, look.px(20.0)],
                    look.px(14.0),
                    Face::MonoBold,
                    p.text_primary,
                    TextAlign::Center,
                    value,
                );
                let words = self.cut(rect, side + look.px(12.0), rect[2] - side - look.px(12.0));
                self.write(
                    [words[0], center[1] - look.px(21.0), words[2], look.px(20.0)],
                    look.px(15.0),
                    Face::Bold,
                    p.text_primary,
                    TextAlign::Left,
                    &node.name,
                );
                self.write(
                    [words[0], center[1] + look.px(2.0), words[2], look.px(18.0)],
                    small,
                    Face::Mono,
                    p.text_secondary,
                    TextAlign::Left,
                    sub,
                );
            }
            What::Pad(pad) => ui_kit::live_gamepad_visualizer(self.canvas, rect, pad, &p),
            What::Brand { sub, good } => {
                let side = rect[3].min(look.px(34.0));
                let mark = self.cut(rect, 0.0, side);
                let mark = [mark[0], rect[1] + (rect[3] - side) * 0.5, side, side];
                let ink = look.ink_on(look.gradient[0]);
                ui_kit::draw_selkies_mark(
                    self.canvas,
                    mark,
                    look.gradient[0],
                    look.gradient[1],
                    ink,
                );
                let words = self.cut(rect, side + look.px(10.0), rect[2] - side - look.px(10.0));
                // Two letters of a name say nothing: beside many buttons the mark stands alone.
                if words[2] < look.px(72.0) {
                    return;
                }
                let middle = rect[1] + rect[3] * 0.5;
                self.write(
                    [words[0], middle - look.px(20.0), words[2], look.px(20.0)],
                    look.px(15.0),
                    look.faces[1],
                    p.text_primary,
                    TextAlign::Left,
                    &look.case(&node.name),
                );
                let ink = if *good {
                    p.text_secondary
                } else {
                    look.legible(p.warning, self.under())
                };
                self.write(
                    [words[0], middle + look.px(1.0), words[2], look.px(17.0)],
                    small,
                    Face::Mono,
                    ink,
                    TextAlign::Left,
                    whole_parts(sub, small, words[2]),
                );
            }
            What::Field {
                text,
                empty,
                secret,
                lines,
            } => self.field(item, text, empty, *secret, *lines),
            What::Item {
                sub,
                badges,
                picture,
                tile,
            } => self.item(item, sub, badges, picture, *tile),
            What::Status { good, .. } => {
                let tint = match good {
                    Some(true) => p.success,
                    Some(false) => p.danger,
                    None => p.accent,
                };
                let bar = self.cut(rect, look.px(8.0), look.px(3.0));
                self.canvas.rounded_rect(
                    [
                        bar[0],
                        rect[1] + look.px(9.0),
                        bar[2],
                        rect[3] - look.px(18.0),
                    ],
                    1.5,
                    tint,
                );
                let wide = match node.width {
                    Width::Own(wide) => wide,
                    _ => rect[2] - look.px(48.0),
                };
                let room = self.cut(rect, look.px(BESIDE_BAR), wide);
                let words = lines(Face::Regular, body, &node.name, room[2], 4);
                let high = words.len() as f32 * body * 1.4;
                self.paragraph(
                    [room[0], rect[1] + look.px(10.0), room[2], high],
                    body,
                    Face::Regular,
                    p.text_primary,
                    &words,
                );
            }
            What::Code { side, dark } => {
                let size = rect[2].min(rect[3]);
                let left = rect[0] + (rect[2] - size) * 0.5;
                self.canvas
                    .fill_rect([left, rect[1], size, size], Color::WHITE);
                // Four light modules all round, which a reader needs.
                let each = size / (*side + 8) as f32;
                for (at, _) in dark.iter().enumerate().filter(|(_, dark)| **dark) {
                    let (column, row) = ((at % side + 4) as f32, (at / side + 4) as f32);
                    self.canvas.fill_rect(
                        [
                            left + column * each,
                            rect[1] + row * each,
                            each + 0.3,
                            each + 0.3,
                        ],
                        Color::BLACK,
                    );
                }
            }
        }
    }

    /// What opens the interface: a small bar at rest, the mark and a figure once it is out.
    fn handle(&mut self, item: &Placed, figure: &str, out: f32, seen: f32) {
        let look = self.look;
        let p = look.palette;
        if seen <= 0.01 {
            return;
        }
        let fade = |color: Color| color.with_alpha((f32::from(color.a) * seen) as u8);
        let mut rect = item.rect;
        if look.touch && out < 0.25 {
            // A finger's target is larger than what is drawn of it.
            let (w, h) = if rect[2] >= rect[3] {
                (40.0, 24.0)
            } else {
                (24.0, 40.0)
            };
            rect = [
                rect[0] + (rect[2] - w) * 0.5,
                rect[1] + (rect[3] - h) * 0.5,
                w,
                h,
            ];
        }
        let corner = if look.cut {
            look.corners[1]
        } else {
            rect[2].min(rect[3]) * 0.5
        };
        self.canvas
            .shadow(rect, corner, 6.0, 2.0, fade(Color::rgba(0, 0, 0, 120)));
        self.fill(
            rect,
            corner,
            fade(p.surface_1.with_alpha(if out > 0.3 { 245 } else { 205 })),
        );
        let recording = self.state.recording.active;
        self.edge(
            rect,
            corner,
            1.0,
            fade(if recording { p.danger } else { p.border_strong }),
        );
        self.ring(&item.node, rect, corner);
        if out < 0.6 {
            let along = rect[2] >= rect[3];
            let (w, h) = if along {
                ((rect[2] - 14.0).max(6.0), 4.0)
            } else {
                (4.0, (rect[3] - 14.0).max(6.0))
            };
            let bar = [
                rect[0] + (rect[2] - w) * 0.5,
                rect[1] + (rect[3] - h) * 0.5,
                w,
                h,
            ];
            let [from, to] = if recording {
                [p.danger; 2]
            } else {
                look.gradient
            };
            self.canvas.grad_h(bar, 2.0, fade(from), fade(to));
            return;
        }
        let side = (rect[3] - 10.0).max(8.0);
        let mark = self.cut(rect, 6.0, side);
        let ink = look.ink_on(look.gradient[0]);
        ui_kit::draw_selkies_mark(
            self.canvas,
            [mark[0], rect[1] + 5.0, side, side],
            look.gradient[0],
            look.gradient[1],
            ink,
        );
        let words = self.cut(rect, side + 14.0, rect[2] - side - 24.0);
        self.write(
            words,
            look.small(),
            Face::Bold,
            p.text_primary,
            TextAlign::Left,
            &look.case(&item.node.name),
        );
        self.write(
            words,
            look.small(),
            Face::MonoBold,
            look.legible(look.figure, self.under()),
            TextAlign::Right,
            figure,
        );
    }

    /// Writes lines under each other, in the middle of `rect` from top to bottom.
    fn paragraph(&mut self, rect: Rect, size: f32, face: Face, ink: Color, words: &[String]) {
        let line = size * 1.4;
        let mut top = rect[1] + ((rect[3] - line * words.len() as f32) * 0.5).max(0.0);
        for text in words {
            self.write(
                [rect[0], top, rect[2], line],
                size,
                face,
                ink,
                TextAlign::Left,
                text,
            );
            top += line;
        }
    }

    /// A card, or its title alone.
    fn card(&mut self, item: &Placed, aside: &str) {
        let look = self.look;
        let p = look.palette;
        let rect = item.rect;
        let framed = look.cards == Cards::Framed;
        if framed {
            self.fill(rect, look.corners[1], p.surface_2.lerp(p.surface_1, 0.5));
            self.edge(rect, look.corners[1], 1.0, p.border_subtle);
        }
        let pad = look.pad();
        let cover = match item.node.width {
            Width::Own(taken) => taken,
            _ => 0.0,
        };
        let line = self.cut(rect, pad, rect[2] - pad * 2.0 - cover);
        let line = [line[0], rect[1] + pad, line[2], look.px(20.0)];
        let (size, ink) = if framed {
            (look.body(), p.text_primary)
        } else {
            (look.small(), look.legible(p.accent, self.under()))
        };
        if !item.node.name.is_empty() {
            self.write(
                line,
                size,
                look.faces[1],
                ink,
                TextAlign::Left,
                &look.case(&item.node.name),
            );
        }
        if !aside.is_empty() {
            self.write(
                line,
                look.small(),
                Face::Mono,
                p.text_secondary,
                TextAlign::Right,
                aside,
            );
        }
    }

    /// A button, a chip, or a pick, `on` from 0 to 1.
    fn button(&mut self, item: &Placed, on: f32, sub: &str) {
        let look = self.look;
        let ink = self.shape(item, on);
        let (node, rect) = (&item.node, item.rect);
        let name = look.case(&node.name);
        let face = if on > 0.5 || node.tone == Tone::Primary {
            Face::Bold
        } else {
            look.faces[0]
        };
        let size = look.body();
        let mark = look.px(16.0);
        let pad = look.px(10.0);
        if !sub.is_empty() {
            let left = if node.icon.is_empty() {
                pad
            } else {
                pad + mark + look.px(8.0)
            };
            if !node.icon.is_empty() {
                let at = self.cut(rect, pad, mark);
                self.canvas.icon(at, mark, node.icon, ink);
            }
            let words = self.cut(rect, left, rect[2] - left - pad);
            let middle = rect[1] + rect[3] * 0.5;
            self.write(
                [words[0], middle - look.px(19.0), words[2], look.px(19.0)],
                size,
                face,
                ink,
                TextAlign::Left,
                &name,
            );
            self.write(
                [words[0], middle + look.px(1.0), words[2], look.px(17.0)],
                look.small(),
                Face::Regular,
                ink.with_alpha(225),
                TextAlign::Left,
                sub,
            );
            return;
        }
        if node.icon.is_empty() {
            let inner = self.cut(rect, pad * 0.6, rect[2] - pad * 1.2);
            self.write(inner, size, face, ink, TextAlign::Center, &name);
            return;
        }
        let wide = font::measure_text(face, size, &name).0;
        let room = rect[2] - pad * 1.4;
        if mark + look.px(7.0) + wide <= room {
            let from = (rect[2] - mark - look.px(7.0) - wide) * 0.5;
            let at = self.cut(rect, from, mark);
            self.canvas.icon(at, mark, node.icon, ink);
            let words = self.cut(rect, from + mark + look.px(7.0), wide + 1.0);
            self.write(words, size, face, ink, TextAlign::Left, &name);
        } else if rect[3] >= look.px(44.0) && rect[2] >= look.px(50.0) {
            self.canvas.icon(
                [rect[0], rect[1] + look.px(6.0), rect[2], look.px(18.0)],
                mark,
                node.icon,
                ink,
            );
            let words = [
                rect[0] + 3.0,
                rect[1] + look.px(26.0),
                rect[2] - 6.0,
                look.px(16.0),
            ];
            self.write(words, look.px(11.0), face, ink, TextAlign::Center, &name);
        } else if rect[2] >= look.px(76.0) {
            let at = self.cut(rect, pad * 0.7, mark);
            self.canvas.icon(at, mark, node.icon, ink);
            let words = self.cut(
                rect,
                pad * 0.7 + mark + look.px(6.0),
                rect[2] - pad * 1.4 - mark - look.px(6.0),
            );
            self.write(words, size, face, ink, TextAlign::Left, &name);
        } else {
            self.canvas.icon(rect, mark, node.icon, ink);
        }
    }

    /// The tab of a view.
    fn tab(&mut self, item: &Placed, on: bool) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let ink = if on {
            self.shape(item, 1.0)
        } else {
            let warm = self.warmth(node);
            if warm > 0.0 {
                self.fill(
                    rect,
                    look.corners[2],
                    p.surface_3
                        .with_alpha((f32::from(p.surface_3.a) * warm) as u8),
                );
            }
            self.ring(node, rect, look.corners[2]);
            p.text_secondary
        };
        let name = look.case(&node.name);
        let face = if on { Face::Bold } else { look.faces[0] };
        if !node.icon.is_empty() && rect[3] >= look.px(44.0) {
            self.canvas.icon(
                [rect[0], rect[1] + look.px(6.0), rect[2], look.px(18.0)],
                look.px(17.0),
                node.icon,
                ink,
            );
            self.write(
                [
                    rect[0] + 2.0,
                    rect[1] + look.px(27.0),
                    rect[2] - 4.0,
                    look.px(16.0),
                ],
                look.px(11.0),
                face,
                ink,
                TextAlign::Center,
                &name,
            );
        } else {
            self.write(
                [rect[0] + 4.0, rect[1], rect[2] - 8.0, rect[3]],
                look.body(),
                face,
                ink,
                TextAlign::Center,
                &name,
            );
        }
    }

    /// The frame of a row that has a name and something at its end.
    fn row(&mut self, item: &Placed, tint: Color, on: bool) {
        let look = self.look;
        let p = look.palette;
        let rect = item.rect;
        let ground = p.surface_2.lerp(p.surface_3, self.warmth(&item.node));
        self.fill(rect, look.corners[2], ground);
        self.edge(rect, look.corners[2], 1.0, p.border_subtle);
        if look.cards == Cards::Headed {
            let bar = self.cut(rect, 0.0, look.px(3.0));
            self.canvas.fill_rect(
                [bar[0], rect[1] + 2.0, bar[2], rect[3] - 4.0],
                if on { tint } else { p.border_strong },
            );
        }
        self.ring(&item.node, rect, look.corners[2]);
    }

    /// A bar filled to `at` with the look's gradient.
    fn bar(&mut self, rect: Rect, at: f32) {
        let look = self.look;
        self.canvas
            .rounded_rect(rect, rect[3] * 0.5, look.palette.surface_3);
        let filled = self.cut(rect, 0.0, rect[2] * at.clamp(0.0, 1.0));
        if filled[2] > 1.0 {
            self.canvas
                .grad_h(filled, rect[3] * 0.5, look.gradient[0], look.gradient[1]);
        }
    }

    /// A slider: its name, its value, and its track.
    fn slider(&mut self, item: &Placed, at: f32, value: &str) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let framed = look.track == Track::Line;
        if framed {
            self.row(item, p.accent, true);
        } else {
            self.ring(node, rect, look.corners[2]);
        }
        let inset = if framed { look.px(12.0) } else { 0.0 };
        let inner = self.cut(rect, inset, rect[2] - inset * 2.0);
        let line = [inner[0], rect[1] + look.px(5.0), inner[2], look.px(20.0)];
        let figure = font::measure_text(Face::MonoBold, look.body(), value).0;
        let left = self.cut(line, 0.0, line[2] - figure - look.gap());
        self.write(
            left,
            look.body(),
            look.faces[0],
            if node.disabled {
                p.text_muted
            } else {
                p.text_primary
            },
            TextAlign::Left,
            &node.name,
        );
        self.write(
            line,
            look.body(),
            Face::MonoBold,
            look.legible(look.figure, self.under()),
            TextAlign::Right,
            value,
        );
        let track = track_of(look, rect);
        let shown = if self.is_rtl() { 1.0 - at } else { at };
        let high = look.px(if framed { 5.0 } else { 9.0 });
        let y = track[1] + track[3] * 0.5;
        let groove = [track[0], y - high * 0.5, track[2], high];
        let off = if look.dark {
            Color::hex(0x07090d)
        } else {
            p.surface_3.with_alpha(255)
        };
        self.canvas.rounded_rect(groove, high * 0.5, off);
        self.canvas
            .outline(groove, high * 0.5, 1.0, p.border_subtle);
        let filled = self.cut(groove, 0.0, groove[2] * at);
        if filled[2] > 1.0 {
            let [from, to] = if framed {
                look.gradient
            } else {
                [look.gradient[0], p.warning]
            };
            self.canvas.grad_h(filled, high * 0.5, from, to);
        }
        let x = track[0] + track[2] * shown;
        if framed {
            let r = look.px(if look.touch { 9.0 } else { 7.0 });
            self.canvas.circle([x, y], r, Color::WHITE);
            self.canvas
                .outline([x - r, y - r, r * 2.0, r * 2.0], r, 1.5, look.gradient[0]);
        } else {
            let (w, h) = (look.px(4.0), high + look.px(8.0));
            let thumb = [
                (x - w * 0.5).clamp(track[0], track[0] + track[2] - w),
                y - h * 0.5,
                w,
                h,
            ];
            self.canvas.rounded_rect(
                thumb,
                2.0,
                if look.dark {
                    Color::WHITE
                } else {
                    p.text_primary
                },
            );
        }
    }

    /// The parts of a whole along one bar, with their names under it.
    fn parts(&mut self, item: &Placed, parts: &[(String, f32)]) {
        let look = self.look;
        let p = look.palette;
        let rect = item.rect;
        let colors = [
            look.gradient[0],
            p.success,
            look.gradient[1],
            p.warning,
            p.focus_halo,
        ];
        let line = [rect[0], rect[1], rect[2], look.px(18.0)];
        self.write(
            line,
            look.small(),
            Face::MonoBold,
            p.text_primary,
            TextAlign::Right,
            &item.node.name,
        );
        let bar = [rect[0], rect[1] + look.px(20.0), rect[2], look.px(12.0)];
        let segments: Vec<(f32, Color)> = parts
            .iter()
            .zip(colors)
            .map(|((_, share), color)| (*share, color))
            .collect();
        if segments.iter().any(|(share, _)| *share > 0.0) {
            ui_kit::stacked_waterfall_bar(self.canvas, bar, &segments, look.px(3.0));
        } else {
            self.canvas.rounded_rect(bar, look.px(3.0), p.surface_3);
        }
        let each = (rect[2] / look.px(110.0)).floor().max(1.0) as usize;
        let wide = rect[2] / each as f32;
        for (at, ((name, share), color)) in parts.iter().zip(colors).enumerate() {
            let cell = self.cut(rect, (at % each) as f32 * wide, wide - look.px(6.0));
            let top = rect[1] + look.px(38.0) + (at / each) as f32 * look.px(18.0);
            let dot = self.cut(cell, 0.0, look.px(8.0));
            self.canvas.circle(
                [dot[0] + dot[2] * 0.5, top + look.px(8.0)],
                look.px(3.0),
                color,
            );
            let words = self.cut(cell, look.px(12.0), cell[2] - look.px(12.0));
            self.write(
                [words[0], top, words[2], look.px(16.0)],
                look.small(),
                Face::Regular,
                p.text_secondary,
                TextAlign::Left,
                &format!("{name} {share:.1}"),
            );
        }
    }

    /// A line that takes text, with its caret while it is written in.
    fn field(&mut self, item: &Placed, text: &str, empty: &str, secret: bool, count: u8) {
        let look = self.look;
        let p = look.palette;
        let node = &item.node;
        let rect = field_box(look, node, item.rect);
        if rect[1] > item.rect[1] {
            let label = [item.rect[0], item.rect[1], item.rect[2], look.px(17.0)];
            self.write(
                label,
                look.small(),
                Face::Regular,
                p.text_secondary,
                TextAlign::Left,
                &node.name,
            );
        }
        let ground = if look.dark { p.bg_canvas } else { Color::WHITE };
        self.fill(rect, look.corners[2], ground);
        let editing = self.state.editing.as_ref().filter(|e| e.id == node.id);
        self.edge(
            rect,
            look.corners[2],
            if editing.is_some() { 2.0 } else { 1.0 },
            if editing.is_some() {
                p.focus_halo
            } else {
                p.border_strong
            },
        );
        if editing.is_none() {
            self.ring(node, rect, look.corners[2]);
        }
        let mut inner = self.cut(rect, look.px(10.0), rect[2] - look.px(20.0));
        let size = look.body();
        if count > 1 {
            // Its text starts at the top, where the page's own box has it while it is written in.
            if !(self.state.device.browser && editing.is_some()) {
                inner[1] += look.px(7.0);
                let (words, ink) = if text.is_empty() {
                    (empty, p.text_muted)
                } else {
                    (text, p.text_primary)
                };
                let most = usize::from(count);
                let shown: Vec<String> = words
                    .split('\n')
                    .flat_map(|line| lines(Face::Regular, size, line, inner[2], most))
                    .take(most)
                    .collect();
                inner[3] = size * 1.4 * shown.len() as f32;
                self.paragraph(inner, size, Face::Regular, ink, &shown);
            }
            return;
        }
        if text.is_empty() && editing.is_none_or(|e| e.composing.is_empty()) {
            self.write(
                inner,
                size,
                Face::Regular,
                p.text_muted,
                TextAlign::Left,
                empty,
            );
        }
        let covered = |words: &str| {
            if secret {
                "\u{2022}".repeat(words.chars().count())
            } else {
                words.to_owned()
            }
        };
        // The page's own input shows its text and its caret over the field while it is written in.
        if self.state.device.browser && editing.is_some() {
            return;
        }
        let Some(Editing {
            caret,
            anchor,
            composing,
            ..
        }) = editing
        else {
            self.write(
                inner,
                size,
                Face::Regular,
                p.text_primary,
                TextAlign::Left,
                &covered(text),
            );
            return;
        };
        let (before, after) = text.split_at((*caret).min(text.len()));
        let shown = covered(&format!("{before}{composing}{after}"));
        let to = |end: usize| {
            font::measure_text(Face::Regular, size, &covered(&text[..end.min(text.len())])).0
        };
        let all = font::measure_text(Face::Regular, size, &shown).0;
        let from_right = font::reads_from_right(&shown);
        // Where a place in the text is seen, by the width of what is read before it.
        let along = |read: f32| if from_right { all - read } else { read };
        let read = to(*caret) + font::measure_text(Face::Regular, size, composing).0;
        let x = along(read);
        // Where the interface is read from the right its text is too, as long as it fits. A text longer
        // than its field is moved so that the caret shows.
        let shift = if self.is_rtl() && all + 2.0 <= inner[2] {
            all + 2.0 - inner[2]
        } else {
            (x - inner[2] + 2.0).max(0.0)
        };
        self.canvas.push_clip(inner);
        if caret != anchor {
            let ends = [caret, anchor].map(|end| along(to(*end)));
            let (a, b) = (ends[0].min(ends[1]), ends[0].max(ends[1]));
            self.canvas.fill_rect(
                [
                    inner[0] + a - shift,
                    inner[1] + look.px(6.0),
                    b - a,
                    inner[3] - look.px(12.0),
                ],
                p.accent.with_alpha(110),
            );
        }
        let high = font::measure_text(Face::Regular, size, "Ag").1;
        let y = inner[1] + (inner[3] - high) * 0.5;
        self.canvas.text_face(
            [inner[0] - shift, y],
            size,
            Face::Regular,
            p.text_primary,
            &shown,
        );
        if !composing.is_empty() {
            let from = along(to(*caret)).min(x);
            let wide = read - to(*caret);
            self.canvas
                .hairline_h(inner[0] + from - shift, y + high, wide, p.accent);
        }
        self.canvas
            .fill_rect([inner[0] + x - shift, y, 1.5, high], p.accent);
        self.canvas.pop_clip();
    }

    /// How wide a badge with these words is, and the gap beside it.
    fn badge_width(&self, words: &str) -> f32 {
        let size = self.look.px(10.0);
        font::measure_text(Face::MonoBold, size, words).0 + self.look.px(16.0)
    }

    /// One thing of a list, as a row or as a card.
    fn item(
        &mut self,
        item: &Placed,
        sub: &str,
        badges: &[(String, bool)],
        picture: &Picture,
        tile: bool,
    ) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let corner = look.corners[if tile { 1 } else { 2 }];
        let ground = p.surface_2.lerp(p.surface_3, self.warmth(node));
        if tile || node.is_control() {
            self.fill(rect, corner, ground);
            self.edge(rect, corner, 1.0, p.border_subtle);
        }
        self.ring(node, rect, corner);
        let side = look.px(if tile { 44.0 } else { 30.0 });
        let head = if tile { look.px(68.0) } else { rect[3] };
        let mut left = look.px(12.0);
        if *picture != Picture::None {
            let at = self.cut(rect, left, side);
            self.picture(
                [at[0], rect[1] + (head - side) * 0.5, side, side],
                picture,
                &node.name,
            );
            left += side + look.px(10.0);
        }
        let right = if tile {
            look.px(12.0)
        } else {
            let buttons = match node.width {
                Width::Own(taken) => taken,
                _ => 0.0,
            };
            look.px(12.0) + buttons
        };
        let words = self.cut(rect, left, rect[2] - left - right);
        let middle = rect[1] + head * 0.5;
        let both = !sub.is_empty();
        let up = if both { look.px(20.0) } else { look.px(10.0) };
        // The badges stand in the corner over it.
        let badged: f32 = badges
            .iter()
            .map(|(words, _)| self.badge_width(words))
            .sum();
        let name = self.cut(rect, left, words[2] - badged);
        self.write(
            [name[0], middle - up, name[2], look.px(20.0)],
            look.body(),
            Face::Bold,
            p.text_primary,
            TextAlign::Left,
            &node.name,
        );
        if both {
            self.write(
                [words[0], middle + look.px(1.0), words[2], look.px(18.0)],
                look.small(),
                Face::Regular,
                p.text_secondary,
                TextAlign::Left,
                sub,
            );
        }
        let mut from = look.px(8.0);
        for (words, good) in badges {
            let size = look.px(10.0);
            let wide = self.badge_width(words) - look.px(4.0);
            let at = self.cut(rect, rect[2] - from - wide, wide);
            let pill = [at[0], rect[1] + look.px(7.0), wide, look.px(16.0)];
            let tint = if *good { p.success } else { p.text_muted };
            let under = ground.blend_over(self.under()).lerp(tint, 0.18);
            self.canvas.rounded_rect(pill, look.px(8.0), under);
            self.write(
                pill,
                size,
                Face::MonoBold,
                look.legible(tint, under),
                TextAlign::Center,
                words,
            );
            from += wide + look.px(4.0);
        }
    }

    /// The picture of a thing.
    fn picture(&mut self, rect: Rect, picture: &Picture, name: &str) {
        let look = self.look;
        let p = look.palette;
        let corner = look.corners[2] * 0.8;
        match picture {
            Picture::None => {}
            Picture::Mark(mark) => {
                self.fill(rect, corner, p.surface_3);
                self.canvas.icon(
                    rect,
                    rect[3] * 0.5,
                    mark,
                    look.legible(p.accent, p.surface_3.blend_over(self.under())),
                );
            }
            Picture::Texture(id, size) => {
                let held = self
                    .state
                    .icon_textures
                    .textures
                    .get(id)
                    .or_else(|| self.state.hub_images.textures.get(id));
                let pixels = held.map(|image| (size[0], size[1], image.rgba.as_slice()));
                self.canvas
                    .image_rgba(rect, *id, corner, 0.0, Color::WHITE, pixels, true);
            }
            Picture::Letter => {
                let color = own_color(name);
                self.fill(rect, corner, color);
                let letter: String = name
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .into_iter()
                    .flat_map(char::to_uppercase)
                    .collect();
                self.write(
                    rect,
                    rect[3] * 0.5,
                    Face::Bold,
                    look.ink_on(color),
                    TextAlign::Center,
                    &letter,
                );
            }
        }
    }
}

/// As many of a line's parts, from its first, as have room in `width`.
pub fn whole_parts(line: &str, size: f32, width: f32) -> &str {
    let mut shown = line;
    while font::measure_text(Face::Mono, size, shown).0 > width {
        let Some((before, _)) = shown.rsplit_once(" \u{b7} ") else {
            break;
        };
        shown = before;
    }
    shown
}

/// The track of a slider that is `rect`: where a pointer's place is read against.
pub fn track_of(look: &Look, rect: Rect) -> Rect {
    let framed = look.track == Track::Line;
    let inset = look.px(if framed { 18.0 } else { 0.0 });
    let high = look.px(16.0);
    [
        rect[0] + inset,
        rect[1] + rect[3] - high - look.px(3.0),
        rect[2] - inset * 2.0,
        high,
    ]
}

/// The box of a field without the name over it.
pub fn field_box(look: &Look, node: &Node, rect: Rect) -> Rect {
    let bare = node.name.is_empty()
        || matches!(node.width, crate::tree::Width::Share(least) if least < 200.0);
    let label = if bare { 0.0 } else { look.px(20.0) };
    [rect[0], rect[1] + label, rect[2], rect[3] - label]
}

/// Starts the slide of every node that was turned on or off between two scenes.
pub fn note_turns(before: &Scene, after: &Scene, motion: &mut UiMotion) {
    let on = |node: &Node| match node.what {
        What::Switch { on } | What::Chip { on, .. } | What::Pick { on, .. } => Some(on),
        _ => None,
    };
    let was: HashMap<&str, bool> = before
        .items()
        .filter_map(|item| Some((item.node.id.as_str(), on(&item.node)?)))
        .collect();
    for item in after.items() {
        let Some(now) = on(&item.node) else { continue };
        if was
            .get(item.node.id.as_str())
            .is_some_and(|was| *was != now)
        {
            motion.set_toggle_target(&item.node.id, now);
        }
    }
}
