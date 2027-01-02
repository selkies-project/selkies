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
use crate::layout::{
    BESIDE_BAR, BUTTON_PAD, Flow, Ground, NAME_LINES, Part, Placed, Rect, SMALL_NAME, Scene, lines,
};
use crate::look::{Cards, Look, Picked, Track};
use crate::state::{Editing, UiMotion, UiState};
use crate::theme::Color;
use crate::tree::{Node, Picture, Prose, Tone, Trace, What, Width};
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
        What::Card { .. }
        | What::Section { .. }
        | What::Group
        | What::Bar
        | What::Status { .. } => ElementRole::Card,
        What::Handle { .. } => ElementRole::Beacon,
        What::Button { .. } | What::Disclosure { .. } => ElementRole::Button,
        What::Chip { .. } | What::Pick { .. } => ElementRole::Chip,
        What::Switch { .. } => ElementRole::Toggle,
        What::Slider { .. } => ElementRole::Slider,
        What::Choice
        | What::Select { .. }
        | What::Item { .. }
        | What::Said { .. }
        | What::Face { .. } => ElementRole::ListItem,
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
        | What::Listing(_)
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

    /// A figure over time: its name, its lines on one axis, and what each is where it is read.
    fn graph(&mut self, item: &Placed, lines: &[Trace], top: &(f32, String), at: Option<usize>) {
        let (look, rect) = (self.look, item.rect);
        let p = &look.palette;
        let classic = look.shell == crate::contract::UiShellId::Classic;
        let inks = if classic {
            [
                p.accent,
                Color::hex(if look.dark { 0x9085e9 } else { 0x5b4ba3 }),
            ]
        } else {
            [look.gradient[0], look.on_panel(look.figure)]
        };
        let (head, plot) = if classic {
            let below = look.px(21.0);
            let head = [rect[0], rect[1], rect[2], look.px(18.0)];
            self.write(
                head,
                look.px(11.0),
                Face::Regular,
                p.text_muted,
                TextAlign::Left,
                &item.node.name.to_uppercase(),
            );
            let plot = [
                rect[0],
                rect[1] + below,
                rect[2],
                (rect[3] - below).max(12.0),
            ];
            (head, plot)
        } else {
            self.fill(rect, look.corners[2], p.surface_2);
            self.edge(rect, look.corners[2], 1.0, p.border_subtle);
            let inner = self.cut(rect, look.px(9.0), rect[2] - look.px(18.0));
            let head = [inner[0], rect[1] + look.px(5.0), inner[2], look.px(18.0)];
            self.write(
                head,
                look.px(12.0),
                Face::Regular,
                p.text_secondary,
                TextAlign::Left,
                &look.case(&item.node.name),
            );
            let plot = [
                inner[0],
                rect[1] + look.px(26.0),
                inner[2],
                rect[3] - look.px(34.0),
            ];
            (head, plot)
        };
        // From the end of the line, the last first.
        let size = look.px(if classic && lines.len() < 2 {
            13.0
        } else {
            12.0
        });
        let mut room = head[2];
        for (line, ink) in lines.iter().zip(inks).rev() {
            let ink = match (lines.len(), classic) {
                (1, true) => p.text_primary,
                (1, false) => look.on_panel(look.figure),
                _ => look.on_panel(ink),
            };
            let place = self.cut(head, 0.0, room);
            self.write(
                place,
                size,
                Face::MonoBold,
                ink,
                TextAlign::Right,
                &line.value,
            );
            let wide = font::measure_text(Face::MonoBold, size, &line.value).0;
            room = (room - wide - look.px(8.0)).max(0.0);
        }
        let inset = if look.dark { p.bg_canvas } else { Color::WHITE };
        if classic {
            self.canvas.rounded_rect(plot, look.px(6.0), inset);
            let middle = plot[1] + plot[3] * 0.5;
            self.canvas
                .hairline_h(plot[0], middle, plot[2], p.border_subtle);
        }
        for (i, (line, ink)) in lines.iter().zip(inks).enumerate() {
            let shade = if i > 0 {
                0
            } else if classic {
                38
            } else {
                70
            };
            self.canvas
                .area_sparkline(plot, &line.samples, top.0, ink, ink.with_alpha(shade));
        }
        if let (Some(at), Some(line)) = (at, lines.first()) {
            let along = (at as f32 + 0.5) / line.samples.len().max(1) as f32;
            let x = plot[0] + plot[2] * along - 0.5;
            self.canvas
                .rounded_rect([x, plot[1], 1.0, plot[3]], 0.0, p.text_muted);
        }
        let small = look.px(10.0);
        let wide = font::measure_text(Face::Mono, small, &top.1).0 + look.px(6.0);
        let wide = wide.min((plot[2] - look.px(4.0)).max(1.0));
        let left = (plot[0] + plot[2] - wide - look.px(3.0)).max(plot[0] + look.px(2.0));
        let mark = [left, plot[1] + look.px(2.0), wide, look.px(13.0)];
        let ground = if classic { inset } else { p.surface_2 };
        self.canvas
            .rounded_rect(mark, look.px(3.0), ground.with_alpha(220));
        self.write(
            mark,
            small,
            Face::Mono,
            p.text_muted,
            TextAlign::Center,
            &top.1,
        );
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
                | What::Said { .. }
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
        let whole = words;
        let words = font::fit_text(face, size, words, rect[2]);
        if words != whole {
            self.canvas.note_cut(rect, ink);
        }
        let _ = self
            .canvas
            .text_clipped_face(rect, size, face, ink, align, &words);
    }

    /// The name of a control of Classic's in `rect`, on as many lines as [`Flow::label_lines`] has.
    fn label(&mut self, item: &Placed, rect: Rect, size: f32, face: Face, align: TextAlign) {
        let p = self.look.palette;
        let ink = if item.node.disabled {
            p.text_muted
        } else {
            p.text_primary
        };
        let names = Flow::label_lines(self.look, &item.node, item.rect[2]);
        self.note_short(item.rect, &names, &item.node.name);
        let high = rect[3] / names.len().max(1) as f32;
        for (at, text) in names.iter().enumerate() {
            let line = [rect[0], rect[1] + at as f32 * high, rect[2], high];
            self.write(line, size, face, ink, align, text);
        }
    }

    /// Tells the inspector where `lines` have less than all `words`.
    fn note_short(&mut self, rect: Rect, lines: &[String], words: &str) {
        let short = |text: &str| text.trim_end().ends_with('\u{2026}');
        if lines.last().is_some_and(|last| short(last)) && !short(words) {
            self.canvas.note_cut(rect, self.look.palette.text_primary);
        }
    }

    /// The lines `words` take in `width`, for the inspector to know where they are cut at `rect`.
    fn wrapped(
        &mut self,
        rect: Rect,
        face: Face,
        size: f32,
        words: &str,
        width: f32,
        most: usize,
    ) -> Vec<String> {
        let out = lines(face, size, words, width, most);
        self.note_short(rect, &out, words);
        out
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
        let base_corner =
            if look.corners[0] == 0.0 && matches!(part.ground, Ground::Dialog | Ground::Popup) {
                look.corners[1]
            } else {
                look.corners[0]
            };
        let corner = base_corner.min(part.rect[3] * 0.5);
        if part.id == crate::arrange::WHY {
            let corner = look.px(6.0);
            self.canvas.shadow(
                part.rect,
                corner,
                12.0,
                4.0,
                Color::rgba(0, 0, 0, if look.dark { 150 } else { 48 }),
            );
            self.canvas
                .rounded_rect(part.rect, corner, p.surface_1.with_alpha(252));
            self.canvas.outline(part.rect, corner, 1.0, p.border_strong);
            return;
        }
        if look.shell == crate::contract::UiShellId::Classic && part.id == "stats_overlay" {
            let alpha = match crate::look::grade_of(self.state.translucency) {
                crate::theme::Translucency::Airy => 115,
                crate::theme::Translucency::Balanced => 132,
                _ => 150,
            };
            self.canvas
                .rounded_rect(part.rect, look.px(6.0), Color::rgba(0, 0, 0, alpha));
            return;
        }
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
        if look.shell == crate::contract::UiShellId::Classic && part.id == "left" {
            self.canvas.shadow(
                part.rect,
                0.0,
                24.0,
                6.0,
                Color::rgba(0, 0, 0, if look.dark { 140 } else { 32 }),
            );
            self.canvas.fill_rect(part.rect, p.surface_1);
            let edge_x = if self.is_rtl() {
                part.rect[0]
            } else {
                part.rect[0] + part.rect[2] - 1.0
            };
            self.canvas
                .hairline_v(edge_x, part.rect[1], part.rect[3], p.border_subtle);
            return;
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
        if look.shell == crate::contract::UiShellId::Classic {
            if node.id == "classic:menu" {
                let open = self.state.open_list == "classic:menu";
                let show = if open { 1.0 } else { warm };
                let under = self.under();
                let ground = if show > 0.01 {
                    let g = p.surface_2.lerp(p.surface_3, show).blend_over(under);
                    self.fill(rect, corner, g);
                    self.edge(rect, corner, 1.0, p.border_subtle);
                    g
                } else {
                    under
                };
                self.ring(node, rect, corner);
                let ink = if open {
                    look.legible(p.accent, ground)
                } else {
                    p.text_primary
                };
                return if node.disabled {
                    ink.lerp(ground, 0.5)
                } else {
                    ink
                };
            }
            if node.id == "stats:copy" {
                let ground = p.bg_canvas.lerp(p.surface_3, warm * 0.6);
                let edge = if warm > 0.01 {
                    p.border_subtle.lerp(p.accent, warm)
                } else {
                    p.border_subtle
                };
                self.fill(rect, look.px(6.0), ground);
                self.edge(rect, look.px(6.0), 1.0, edge);
                self.ring(node, rect, look.px(6.0));
                return if warm > 0.2 {
                    look.legible(p.accent, ground)
                } else {
                    p.text_secondary
                };
            }
            let is_stream_tile = node.id.starts_with("stream:") || node.id == "tool:stream:midi";
            if is_stream_tile {
                let base = p.surface_2.blend_over(self.under());
                let ground = if on > 0.5 {
                    base.lerp(p.accent, 0.22 + warm * 0.08)
                } else {
                    base.lerp(p.surface_3, warm)
                };
                let edge = if on > 0.5 {
                    p.accent
                } else {
                    p.border_strong.lerp(p.accent, warm)
                };
                self.fill(rect, corner, ground);
                self.edge(rect, corner, if on > 0.5 { 1.5 } else { 1.0 }, edge);
                self.ring(node, rect, corner);
                let wanted = if on > 0.5 {
                    p.accent
                } else if warm > 0.2 {
                    p.text_primary
                } else {
                    p.text_secondary
                };
                let ink = look.legible(wanted, ground);
                return if node.disabled {
                    ink.lerp(ground, 0.5)
                } else {
                    ink
                };
            }
            let primary = node.tone == Tone::Primary;
            let (ground, edge, ink) = if primary {
                let hover_fill = if look.dark {
                    Color::hex(0xf9a8d4)
                } else {
                    Color::hex(0x8f2359)
                };
                let g = p.accent.lerp(hover_fill, warm);
                (g, g, look.ink_on(g))
            } else if node.tone == Tone::Danger {
                let g = p.bg_canvas.lerp(p.danger, 0.20 + warm * 0.12);
                (g, p.danger, look.legible(p.danger, g))
            } else if on > 0.5 {
                let base = p.surface_2.blend_over(self.under());
                let g = base.lerp(p.accent, 0.22 + warm * 0.08);
                (g, p.accent, look.legible(p.accent, g))
            } else {
                let inset = if look.dark { p.bg_canvas } else { Color::WHITE };
                let g = inset.lerp(p.surface_3, warm * 0.65);
                let e = p.border_strong.lerp(p.accent, warm);
                (g, e, look.legible(p.text_primary, g))
            };
            self.fill(rect, corner, ground);
            self.edge(
                rect,
                corner,
                if on > 0.5 && !primary { 1.5 } else { 1.0 },
                edge,
            );
            self.ring(node, rect, corner);
            return if node.disabled {
                ink.lerp(ground, 0.5)
            } else {
                ink
            };
        }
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
                self.canvas
                    .prompt_glyph(at, look.px(17.0), glyph, look.on_panel(p.focus_halo));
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
            What::Handle {
                figure, out, seen, ..
            } => self.handle(item, figure, *out, *seen),
            What::Card { aside } => self.card(item, aside),
            What::Section { .. } => {
                self.fill(rect, look.corners[1], p.surface_2);
                self.edge(rect, look.corners[1], 1.0, p.border_subtle);
            }
            What::Disclosure { open } => {
                let warm = self.warmth(node);
                if warm > 0.01 {
                    let hover_bg = p.surface_2.lerp(p.surface_3, warm);
                    self.fill(rect, look.corners[1], hover_bg);
                }
                self.ring(node, rect, look.corners[1]);
                let pad = look.px(14.0);
                let mark_w = look.px(18.0);
                let words = self.cut(rect, pad, rect[2] - pad * 2.0 - mark_w - look.px(6.0));
                let ink = if *open == Some(true) {
                    look.legible(p.accent, p.surface_2.blend_over(self.under()))
                } else {
                    p.text_primary
                };
                let names = Flow::label_lines(look, node, rect[2]);
                self.note_short(rect, &names, &node.name);
                self.paragraph(words, look.px(12.5), Face::Bold, ink, &names);
                let mark_rect = self.cut(rect, rect[2] - pad - mark_w, mark_w);
                let mark_color = if warm > 0.2 {
                    p.text_primary
                } else {
                    p.text_muted
                };
                match open {
                    Some(true) => draw_chevron(self.canvas, mark_rect, true, mark_color),
                    Some(false) => draw_chevron(self.canvas, mark_rect, false, mark_color),
                    None => draw_arrow_up_right(self.canvas, mark_rect, mark_color),
                }
            }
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
                if look.shell == crate::contract::UiShellId::Classic {
                    let warm = self.warmth(node);
                    let (w, h) = (look.px(40.0), look.px(22.0));
                    let at = self.cut(rect, rect[2] - w, w);
                    let track = [at[0], rect[1] + (rect[3] - h) * 0.5, w, h];
                    let off_bg = if look.dark { p.bg_canvas } else { Color::WHITE };
                    let track_bg = off_bg.lerp(p.accent, slid);
                    let track_edge = p.border_strong.lerp(p.accent, slid.max(warm));
                    self.canvas.rounded_rect(track, h * 0.5, track_bg);
                    self.canvas.outline(track, h * 0.5, 1.0, track_edge);
                    let thumb_d = look.px(16.0);
                    let travel = (w - thumb_d - look.px(6.0)).max(0.0);
                    let shown = if self.is_rtl() { 1.0 - slid } else { slid };
                    let cx = track[0] + look.px(3.0) + thumb_d * 0.5 + travel * shown;
                    let cy = track[1] + h * 0.5;
                    let thumb_color = p.text_muted.lerp(Color::WHITE, slid);
                    self.canvas.circle([cx, cy], thumb_d * 0.5, thumb_color);
                    self.ring(node, rect, look.corners[2]);
                    let ink = if node.disabled {
                        p.text_muted
                    } else {
                        p.text_primary
                    };
                    let room = self.cut(rect, 0.0, rect[2] - w - look.px(10.0));
                    let words =
                        self.wrapped(rect, look.faces[0], body, &node.name, room[2], NAME_LINES);
                    self.paragraph(room, body, look.faces[0], ink, &words);
                    return;
                }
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
                let words =
                    self.wrapped(rect, look.faces[0], body, &node.name, room[2], NAME_LINES);
                self.paragraph(room, body, look.faces[0], ink, &words);
            }
            What::Slider { at, value, .. } => self.slider(item, *at, value),
            What::Select { value } => {
                if look.shell == crate::contract::UiShellId::Classic {
                    let warm = self.warmth(node);
                    let has_label = !node.name.is_empty();
                    let box_rect = if has_label {
                        let more = Flow::label_more(look, node, rect[2]);
                        let label_rect = [rect[0], rect[1], rect[2], look.px(18.0) + more];
                        self.label(item, label_rect, body, Face::Bold, TextAlign::Left);
                        let above = look.px(22.0) + more;
                        [
                            rect[0],
                            rect[1] + above,
                            rect[2],
                            (rect[3] - above).max(1.0),
                        ]
                    } else {
                        rect
                    };
                    let inset = if look.dark { p.bg_canvas } else { Color::WHITE };
                    let ground = inset.lerp(p.surface_3, warm * 0.4);
                    let edge = p.border_strong.lerp(p.accent, warm);
                    self.fill(box_rect, look.corners[2], ground);
                    self.edge(box_rect, look.corners[2], 1.0, edge);
                    self.ring(node, box_rect, look.corners[2]);
                    let ink = if node.disabled {
                        p.text_muted
                    } else {
                        p.text_primary
                    };
                    let mut left = look.px(10.0);
                    if !node.icon.is_empty() {
                        let icon_rect = self.cut(box_rect, left, look.px(16.0));
                        self.canvas
                            .icon(icon_rect, look.px(15.0), node.icon, p.text_secondary);
                        left += look.px(22.0);
                    }
                    let val_rect = self.cut(box_rect, left, box_rect[2] - left - look.px(28.0));
                    self.write(val_rect, body, Face::Regular, ink, TextAlign::Left, value);
                    let chev_rect = self.cut(box_rect, box_rect[2] - look.px(24.0), look.px(14.0));
                    draw_chevron(self.canvas, chev_rect, false, p.text_muted);
                    return;
                }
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
                    Prose::Heading | Prose::Quote => p.text_primary,
                    Prose::Body | Prose::Console => p.text_secondary,
                    Prose::Alarm => look.on_panel(p.danger),
                };
                let rect = if *prose == Prose::Quote {
                    let bar = self.cut(rect, 0.0, look.px(3.0));
                    self.canvas.rounded_rect(bar, 1.5, p.text_secondary);
                    let inset = look.px(crate::layout::QUOTE_BAR);
                    self.cut(rect, inset, rect[2] - inset)
                } else {
                    rect
                };
                // Beside a cover there may be room for fewer.
                let room = (rect[3] / (size * 1.4)).round().max(1.0) as usize;
                let words = self.wrapped(
                    rect,
                    face,
                    size,
                    &node.name,
                    rect[2],
                    prose.lines().min(room),
                );
                self.paragraph(rect, size, face, ink, &words);
            }
            What::Listing(text) => {
                let (size, high) = (look.small(), look.small() * 1.4);
                let [_, top, _, tall] = item.clip.unwrap_or(rect);
                let before = ((top - rect[1]) / high).floor().max(0.0) as usize;
                let shown = (tall / high) as usize + 2;
                let lines = crate::layout::listed(text, size, rect[2]).enumerate();
                for (at, line) in lines.skip(before).take(shown) {
                    let row = [rect[0], rect[1] + at as f32 * high, rect[2], high];
                    // It is a program's, whose lines begin at the left in every language.
                    let (face, left) = (Face::Mono, TextAlign::Left);
                    self.canvas
                        .text_clipped_face(row, size, face, p.text_secondary, left, line);
                }
            }
            What::Cover(texture, size) => {
                self.picture(rect, &Picture::Texture(*texture, *size), "");
            }
            What::Figure { value, bad } => {
                if node.id.starts_with("cstrip:") {
                    let top = [rect[0], rect[1], rect[2], look.px(16.0)];
                    let foot = [rect[0], rect[1] + look.px(15.0), rect[2], look.px(13.0)];
                    let val_ink = if *bad {
                        Color::hex(0xf5b942)
                    } else {
                        Color::WHITE
                    };
                    self.write(
                        top,
                        look.px(12.5),
                        Face::MonoBold,
                        val_ink,
                        TextAlign::Center,
                        value,
                    );
                    self.write(
                        foot,
                        look.px(9.5),
                        Face::Regular,
                        Color::rgba(255, 255, 255, 195),
                        TextAlign::Center,
                        &node.name,
                    );
                    return;
                }
                if look.shell == crate::contract::UiShellId::Classic {
                    let ground = if look.dark { p.bg_canvas } else { Color::WHITE };
                    let edge = if *bad { p.warning } else { p.border_subtle };
                    self.fill(rect, look.px(6.0), ground);
                    self.edge(rect, look.px(6.0), 1.0, edge);
                    let inner = self.cut(rect, look.px(7.0), rect[2] - look.px(14.0));
                    let top = [inner[0], rect[1] + look.px(5.0), inner[2], look.px(18.0)];
                    let mut val_rect = top;
                    if *bad {
                        let mark = self.cut(top, 0.0, look.px(12.0));
                        draw_status_mark(
                            self.canvas,
                            [mark[0] + mark[2] * 0.5, mark[1] + mark[3] * 0.5],
                            look.px(5.0),
                            Some(false),
                            &p,
                        );
                        val_rect = self.cut(top, look.px(14.0), (top[2] - look.px(14.0)).max(1.0));
                    }
                    let ink = if *bad {
                        look.legible(p.warning, ground)
                    } else {
                        p.text_primary
                    };
                    self.write(
                        val_rect,
                        look.px(13.0),
                        Face::MonoBold,
                        ink,
                        TextAlign::Left,
                        value,
                    );
                    let mut under = rect[1] + look.px(24.0);
                    for text in Flow::tile_lines(look, node, rect[2]) {
                        let foot = [inner[0], under, inner[2], look.px(15.0)];
                        let size = look.px(11.0);
                        self.write(
                            foot,
                            size,
                            Face::Regular,
                            p.text_muted,
                            TextAlign::Left,
                            &text,
                        );
                        under += look.px(14.0);
                    }
                    return;
                }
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
                if node.id == "classic:strip_marks" {
                    let count = value.chars().count().max(1);
                    let step = look.px(15.0);
                    let total = count as f32 * step;
                    let mut cx = rect[0] + (rect[2] - total) * 0.5 + step * 0.5;
                    let cy = rect[1] + rect[3] * 0.5;
                    for ch in value.chars() {
                        let st = match ch {
                            'g' => Some(true),
                            'w' => Some(false),
                            _ => None,
                        };
                        draw_status_mark(self.canvas, [cx, cy], look.px(5.0), st, &p);
                        cx += step;
                    }
                    return;
                }
                if look.shell == crate::contract::UiShellId::Classic
                    && node.id.starts_with("line:sections.shortcuts.")
                {
                    let tokens: Vec<&str> = value.split(" + ").collect();
                    let mut kbd_size = look.px(11.0);
                    let mut pad_x = look.px(6.0);
                    let measure_row = |sz: f32, px: f32| {
                        let plus = font::measure_text(Face::Regular, sz, "+").0 + px;
                        let ws: Vec<f32> = tokens
                            .iter()
                            .map(|tok| font::measure_text(Face::Mono, sz, tok).0 + px * 2.0)
                            .collect();
                        let sum: f32 =
                            ws.iter().sum::<f32>() + plus * tokens.len().saturating_sub(1) as f32;
                        (plus, ws, sum)
                    };
                    let (mut plus_w, mut widths, mut total_w) = measure_row(kbd_size, pad_x);
                    if total_w > rect[2] && rect[2] > 1.0 {
                        let ratio = (rect[2] / total_w).clamp(0.75, 1.0);
                        kbd_size = (kbd_size * ratio).max(look.px(9.0));
                        pad_x = (pad_x * ratio).max(look.px(3.0));
                        (plus_w, widths, total_w) = measure_row(kbd_size, pad_x);
                    }
                    let kbd_h = look.px(20.0);
                    let mut x = rect[0] + ((rect[2] - total_w) * 0.5).max(0.0);
                    let top_y = rect[1] + look.px(4.0);
                    let kbd_bg = if look.dark { p.bg_canvas } else { Color::WHITE };
                    let right_edge = rect[0] + rect[2];
                    for (idx, (tok, w)) in tokens.iter().zip(widths).enumerate() {
                        if idx > 0 {
                            self.write(
                                [x, top_y, plus_w.min((right_edge - x).max(0.0)), kbd_h],
                                kbd_size,
                                Face::Regular,
                                p.text_muted,
                                TextAlign::Center,
                                "+",
                            );
                            x += plus_w;
                        }
                        let avail = (right_edge - x).max(1.0);
                        let pill = [x, top_y, w.min(avail), kbd_h];
                        self.canvas.rounded_rect(pill, look.px(4.0), kbd_bg);
                        self.canvas
                            .outline(pill, look.px(4.0), 1.0, p.border_subtle);
                        self.write(
                            pill,
                            kbd_size,
                            Face::Mono,
                            p.text_primary,
                            TextAlign::Center,
                            tok,
                        );
                        x += w;
                    }
                    let more = Flow::label_more(look, node, rect[2]);
                    let names = [
                        rect[0],
                        rect[1] + look.px(28.0),
                        rect[2],
                        look.px(20.0) + more,
                    ];
                    self.label(item, names, look.px(13.0), Face::Regular, TextAlign::Center);
                    return;
                }
                if look.shell == crate::contract::UiShellId::Classic
                    && node.id.starts_with("line:sections.stats.")
                {
                    let mark_w = look.px(16.0);
                    let line_h = look.px(18.0);
                    let mark_rect = self.cut(rect, 0.0, mark_w);
                    draw_status_mark(
                        self.canvas,
                        [mark_rect[0] + mark_w * 0.45, rect[1] + line_h * 0.5],
                        look.px(5.0),
                        *good,
                        &p,
                    );
                    let body_rect =
                        self.cut(rect, mark_w + look.px(4.0), rect[2] - mark_w - look.px(4.0));
                    let label_up = node.name.to_uppercase();
                    let (value, detail) = Flow::stat_lines(look, node, rect[2]);
                    let label_w = Flow::stat_label(look, node).min(body_rect[2]);
                    let l_rect =
                        self.cut([body_rect[0], rect[1], body_rect[2], line_h], 0.0, label_w);
                    self.write(
                        l_rect,
                        look.px(10.5),
                        Face::Regular,
                        p.text_muted,
                        TextAlign::Left,
                        &label_up,
                    );
                    let v_rect = self.cut(
                        [body_rect[0], rect[1], body_rect[2], line_h],
                        l_rect[2],
                        (body_rect[2] - l_rect[2]).max(1.0),
                    );
                    let mut top = rect[1];
                    for (at, text) in value.iter().enumerate() {
                        let whole = [body_rect[0], top, body_rect[2], line_h];
                        let ink = p.text_primary;
                        let place = if at == 0 { v_rect } else { whole };
                        self.write(place, look.px(12.5), Face::Bold, ink, TextAlign::Left, text);
                        top += line_h;
                    }
                    for text in &detail {
                        let place = [body_rect[0], top, body_rect[2], look.px(14.0)];
                        let ink = p.text_muted;
                        let size = look.px(11.0);
                        self.write(place, size, Face::Regular, ink, TextAlign::Left, text);
                        top += look.px(14.0);
                    }
                    return;
                }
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
                if look.shell == crate::contract::UiShellId::Classic {
                    let beside = Flow::is_beside_meter(look, value);
                    let label_w = look.px(44.0);
                    let val_w = if beside {
                        look.px(38.0)
                    } else {
                        rect[2] - label_w
                    };
                    let gap = look.px(6.0);
                    let words = if beside {
                        rect
                    } else {
                        [rect[0], rect[1], rect[2], look.px(20.0)]
                    };
                    let left = self.cut(words, 0.0, label_w);
                    let right = self.cut(words, rect[2] - val_w, val_w);
                    let mid = if beside {
                        let room = rect[2] - label_w - val_w - gap * 2.0;
                        self.cut(rect, label_w + gap, room.max(12.0))
                    } else {
                        [rect[0], rect[1] + look.px(20.0), rect[2], look.px(10.0)]
                    };
                    self.write(
                        left,
                        look.px(11.0),
                        Face::Regular,
                        p.text_muted,
                        TextAlign::Left,
                        &node.name.to_uppercase(),
                    );
                    let bar_h = look.px(6.0);
                    let track = [mid[0], mid[1] + (mid[3] - bar_h) * 0.5, mid[2], bar_h];
                    let inset = if look.dark { p.bg_canvas } else { Color::WHITE };
                    self.canvas.rounded_rect(track, bar_h * 0.5, inset);
                    self.canvas
                        .outline(track, bar_h * 0.5, 1.0, p.border_subtle);
                    let filled = self.cut(track, 0.0, track[2] * at.clamp(0.0, 1.0));
                    if filled[2] > 1.0 {
                        self.canvas.rounded_rect(filled, bar_h * 0.5, p.accent);
                    }
                    self.write(
                        right,
                        look.px(11.5),
                        Face::Mono,
                        p.text_muted,
                        TextAlign::Right,
                        value,
                    );
                    return;
                }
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
                    look.on_panel(look.figure),
                    TextAlign::Right,
                    value,
                );
                let bar = [rect[0], rect[1] + look.px(24.0), rect[2], look.px(6.0)];
                self.bar(bar, *at);
            }
            What::Graph { lines, top, at } => self.graph(item, lines, top, *at),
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
                if look.shell == crate::contract::UiShellId::Classic && sub.is_empty() {
                    let show_logo = self.state.show_logo();
                    let side = rect[3].min(look.px(30.0));
                    let left = if show_logo {
                        let mark = self.cut(rect, 0.0, side);
                        let mark = [mark[0], rect[1] + (rect[3] - side) * 0.5, side, side];
                        let [from, to] = if look.dark {
                            [Color::hex(0xf4a6cf), Color::hex(0xc3b1f7)]
                        } else {
                            [Color::hex(0xb93a82), Color::hex(0x7b52b0)]
                        };
                        ui_kit::draw_selkies_mark(self.canvas, mark, from, to, look.ink_on(from));
                        side + look.px(8.0)
                    } else {
                        0.0
                    };
                    let words = self.cut(rect, left, rect[2] - left);
                    let ink = if look.dark {
                        Color::hex(0xf4a6cf)
                    } else {
                        Color::hex(0xa82a69)
                    };
                    self.write(
                        words,
                        look.px(18.0),
                        Face::Bold,
                        look.on_panel(ink),
                        TextAlign::Left,
                        &node.name,
                    );
                    return;
                }
                let shows_mark = self.state.show_logo();
                let left = if shows_mark {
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
                    side + look.px(10.0)
                } else {
                    0.0
                };
                let words = self.cut(rect, left, rect[2] - left);
                // Two letters of a name say nothing: beside many buttons the mark stands alone.
                if shows_mark && words[2] < look.px(72.0) {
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
                    look.on_panel(p.warning)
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
            What::Said { from, answers, own } => self.said(item, from, answers, *own),
            What::Face {
                picture,
                marks,
                speaks,
            } => self.face(item, picture, marks, *speaks),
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
                let max_lines = if node.id == crate::arrange::WHY { 6 } else { 4 };
                let words = self.wrapped(rect, Face::Regular, body, &node.name, room[2], max_lines);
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
        if look.shell == crate::contract::UiShellId::Classic {
            let rect = item.rect;
            let warm = self
                .warmth(&item.node)
                .max(self.state.motion.activator_hover.current.clamp(0.0, 1.0));
            let bar_w = look.px(4.0 + warm * 2.5).min(rect[2]);
            let bar_h = (rect[3] - look.px(16.0 - warm * 6.0)).max(look.px(24.0));
            let middle = crate::arrange::classic_bar_middle(self.state);
            let middle = if self.state.locale.is_rtl() {
                rect[0] + rect[2] - middle
            } else {
                rect[0] + middle
            };
            let bar = [
                middle - bar_w * 0.5,
                rect[1] + (rect[3] - bar_h) * 0.5,
                bar_w,
                bar_h,
            ];
            let alpha = ((0.72 + warm * 0.28) * seen * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            let base = if self.state.recording.active {
                p.danger
            } else {
                let bright = if look.dark {
                    Color::hex(0xf9a8d4)
                } else {
                    Color::hex(0x8f2359)
                };
                p.accent.lerp(bright, warm)
            };
            if warm > 0.05 {
                let glow_alpha = (warm * seen * 110.0).round().clamp(0.0, 255.0) as u8;
                self.canvas
                    .focus_glow(bar, bar_w * 0.5, look.px(5.0), base.with_alpha(glow_alpha));
            }
            self.canvas
                .rounded_rect(bar, bar_w * 0.5, base.with_alpha(alpha));
            self.ring(&item.node, rect, look.px(4.0));
            return;
        }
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
            look.on_panel(look.figure),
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
            (look.small(), look.on_panel(p.accent))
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
        let (node, rect) = (&item.node, item.rect);
        if look.shell == crate::contract::UiShellId::Classic && node.id == "theme:toggle" {
            let p = look.palette;
            let warm = self.warmth(node);
            let w = look.px(40.0).min(rect[2]);
            let h = look.px(22.0).min(rect[3]);
            let track = [
                rect[0] + (rect[2] - w) * 0.5,
                rect[1] + (rect[3] - h) * 0.5,
                w,
                h,
            ];
            let inset = if look.dark { p.bg_canvas } else { Color::WHITE };
            let edge = p.border_strong.lerp(p.accent, warm);
            self.canvas.rounded_rect(track, h * 0.5, inset);
            self.canvas.outline(track, h * 0.5, 1.0, edge);
            let thumb_d = (h - look.px(6.0)).max(2.0);
            let travel = (w - thumb_d - look.px(6.0)).max(0.0);
            let shown = if self.is_rtl() { 1.0 - on } else { on };
            let cx = track[0] + look.px(3.0) + thumb_d * 0.5 + travel * shown;
            let cy = track[1] + h * 0.5;
            self.canvas.circle(
                [cx, cy],
                thumb_d * 0.5,
                if look.dark {
                    Color::hex(0x283244)
                } else {
                    Color::hex(0xfff3d1)
                },
            );
            let glyph_rect = [cx - thumb_d * 0.5, cy - thumb_d * 0.5, thumb_d, thumb_d];
            let icon_color = if look.dark {
                Color::hex(0xf1c40f)
            } else {
                Color::hex(0xd97706)
            };
            self.canvas
                .icon(glyph_rect, look.px(12.0), node.icon, icon_color);
            self.ring(node, track, h * 0.5);
            return;
        }
        if look.shell == crate::contract::UiShellId::Classic && node.id.starts_with("tool:about:") {
            let p = look.palette;
            let warm = self.warmth(node);
            let link_color = if look.dark {
                Color::hex(0xc4b5fd)
            } else {
                Color::hex(0x6d28d9)
            };
            let ink = look.on_panel(if warm > 0.1 { p.accent } else { link_color });
            self.write(
                rect,
                look.px(12.0),
                Face::Bold,
                ink,
                TextAlign::Center,
                &node.name,
            );
            let tw = font::measure_text(Face::Bold, look.px(12.0), &node.name)
                .0
                .min(rect[2]);
            let ux = rect[0] + (rect[2] - tw) * 0.5;
            let uy = rect[1] + rect[3] * 0.5 + look.px(7.0);
            self.canvas.hairline_h(ux, uy, tw, ink.with_alpha(180));
            self.ring(node, rect, look.px(4.0));
            return;
        }
        let ink = self.shape(item, on);
        let name = look.case(&node.name);
        let face = if on > 0.5 || node.tone == Tone::Primary {
            Face::Bold
        } else {
            look.faces[0]
        };
        let size = look.body();
        let mark = look.px(16.0);
        let pad = look.px(BUTTON_PAD);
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
            let wrapped = if look.shell == crate::contract::UiShellId::Classic {
                Flow::button_lines(look, node, rect[2])
            } else {
                Vec::new()
            };
            if !wrapped.is_empty() {
                let small_size = look.px(SMALL_NAME);
                self.note_short(rect, &wrapped, &name);
                let line_h = small_size * 1.25;
                let mut top = rect[1] + ((rect[3] - line_h * wrapped.len() as f32) * 0.5).max(0.0);
                for text in &wrapped {
                    self.write(
                        [inner[0], top, inner[2], line_h],
                        small_size,
                        face,
                        ink,
                        TextAlign::Center,
                        text,
                    );
                    top += line_h;
                }
                return;
            }
            self.write(inner, size, face, ink, TextAlign::Center, &name);
            return;
        }
        let icon_only = look.shell == crate::contract::UiShellId::Classic
            && (node.id.starts_with("stream:")
                || node.id == "tool:stream:midi"
                || matches!(
                    node.id.as_str(),
                    "classic:menu"
                        | "classic:exit"
                        | "classic:translucency"
                        | "theme:toggle"
                        | "stats:copy"
                ));
        if icon_only {
            self.canvas.icon(rect, look.px(18.0), node.icon, ink);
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
        if look.shell == crate::contract::UiShellId::Classic {
            let warm = self.warmth(node);
            self.ring(node, rect, look.corners[2]);
            let line = [rect[0], rect[1] + look.px(2.0), rect[2], look.px(18.0)];
            let more = Flow::label_more(look, node, rect[2]);
            let names = [line[0], line[1], line[2], line[3] + more];
            self.label(item, names, look.body(), Face::Bold, TextAlign::Left);
            self.write(
                line,
                look.body(),
                Face::MonoBold,
                if node.disabled {
                    p.text_muted
                } else {
                    p.text_primary
                },
                TextAlign::Right,
                value,
            );
            let track = track_of(look, rect);
            let shown = if self.is_rtl() { 1.0 - at } else { at };
            let high = look.px(6.0);
            let y = track[1] + track[3] * 0.5;
            let groove = [track[0], y - high * 0.5, track[2], high];
            self.canvas
                .rounded_rect(groove, high * 0.5, p.border_strong);
            let filled = self.cut(groove, 0.0, groove[2] * at.clamp(0.0, 1.0));
            if filled[2] > 1.0 {
                self.canvas.rounded_rect(filled, high * 0.5, p.accent);
            }
            let x = track[0] + track[2] * shown;
            let r = look.px(if look.touch { 10.0 } else { 7.5 });
            if warm > 0.05 && !node.disabled {
                let halo_a = (warm * 65.0).round().clamp(0.0, 255.0) as u8;
                self.canvas
                    .circle([x, y], r + look.px(4.0), p.accent.with_alpha(halo_a));
            }
            let thumb_color = if node.disabled {
                p.text_muted
            } else {
                p.accent
            };
            self.canvas.circle([x, y], r, thumb_color);
            self.canvas
                .outline([x - r, y - r, r * 2.0, r * 2.0], r, 2.0, p.surface_2);
            return;
        }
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
            look.on_panel(look.figure),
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
                (x - w * 0.5).clamp(track[0], (track[0] + track[2] - w).max(track[0])),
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

    /// A line somebody wrote: its author, the line it answers, and the words, which are set out by
    /// [`Flow::said`].
    fn said(&mut self, item: &Placed, from: &str, answers: &str, own: bool) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let corner = look.corners[2];
        let (body, small) = (look.body(), look.small());
        if from.is_empty() {
            let words = self.wrapped(rect, Face::Regular, small, &node.name, rect[2], 3);
            let mut y = rect[1] + look.px(2.0);
            for words in words {
                let row = [rect[0], y, rect[2], small * 1.4];
                self.write(
                    row,
                    small,
                    Face::Regular,
                    p.text_muted,
                    TextAlign::Center,
                    &words,
                );
                y += small * 1.4;
            }
            return;
        }
        let ground = if own { p.surface_3 } else { p.surface_2 };
        let ground = ground.lerp(p.surface_3, self.warmth(node));
        self.fill(rect, corner, ground);
        self.ring(node, rect, corner);
        let pad = look.px(10.0);
        let inner = [rect[0] + pad, rect[1], rect[2] - pad * 2.0, rect[3]];
        let mut y = rect[1] + look.px(7.0);
        let ink = look.legible(p.accent, ground.blend_over(self.under()));
        let row = |y: f32, high: f32| [inner[0], y, inner[2], high];
        self.write(
            row(y, small * 1.4),
            small,
            Face::Bold,
            ink,
            TextAlign::Left,
            from,
        );
        y += small * 1.5;
        if !answers.is_empty() {
            let bar = self.cut([inner[0], y, inner[2], small * 1.4], 0.0, look.px(2.0));
            self.fill(bar, 0.0, p.border_subtle);
            let quote = self.cut(row(y, small * 1.4), look.px(8.0), inner[2] - look.px(8.0));
            self.write(
                quote,
                small,
                Face::Regular,
                p.text_muted,
                TextAlign::Left,
                answers,
            );
            y += small * 1.5;
        }
        let words = self.wrapped(
            inner,
            Face::Regular,
            body,
            &node.name,
            inner[2],
            crate::layout::MOST_SAID,
        );
        for words in words {
            self.write(
                row(y, body * 1.4),
                body,
                Face::Regular,
                p.text_primary,
                TextAlign::Left,
                &words,
            );
            y += body * 1.4;
        }
    }

    /// Somebody's camera, or their letter, with their name along its foot.
    fn face(&mut self, item: &Placed, picture: &Picture, marks: &[&'static str], speaks: bool) {
        let look = self.look;
        let p = look.palette;
        let (node, rect) = (&item.node, item.rect);
        let corner = look.corners[2];
        self.fill(rect, corner, p.surface_2);
        match picture {
            Picture::Texture(..) => self.picture(rect, picture, &node.name),
            _ => {
                let side = (rect[3] * 0.44).min(rect[2] * 0.5);
                let at = [
                    rect[0] + (rect[2] - side) * 0.5,
                    rect[1] + (rect[3] - side) * 0.38,
                    side,
                    side,
                ];
                self.picture(at, &Picture::Letter, &node.name);
            }
        }
        let high = look.px(22.0);
        let strip = [rect[0], rect[1] + rect[3] - high, rect[2], high];
        // On a picture of any colors.
        self.fill(strip, 0.0, Color::BLACK.with_alpha(150));
        let wide = look.px(16.0);
        let mut end = look.px(6.0);
        for mark in marks {
            let at = self.cut(strip, strip[2] - end - wide, wide);
            self.canvas.icon(at, look.px(12.0), mark, Color::WHITE);
            end += wide;
        }
        let name = self.cut(
            strip,
            look.px(7.0),
            (strip[2] - end - look.px(9.0)).max(1.0),
        );
        self.write(
            name,
            look.small(),
            Face::Bold,
            Color::WHITE,
            TextAlign::Left,
            &node.name,
        );
        let edge = if speaks { p.success } else { p.border_subtle };
        self.edge(rect, corner, if speaks { look.px(2.5) } else { 1.0 }, edge);
        self.ring(node, rect, corner);
    }

    /// The picture of a thing called `name`.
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
    if look.shell == crate::contract::UiShellId::Classic {
        let inset = look.px(8.0);
        let high = look.px(18.0);
        return [
            rect[0] + inset,
            rect[1] + rect[3] - high - look.px(2.0),
            (rect[2] - inset * 2.0).max(1.0),
            high,
        ];
    }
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

/// Draws a geometric chevron pointing up (`up = true`) or down (`up = false`) centered in `rect`.
fn draw_chevron(canvas: &mut Canvas, rect: Rect, up: bool, color: Color) {
    let cx = rect[0] + rect[2] * 0.5;
    let cy = rect[1] + rect[3] * 0.5;
    let dx = (rect[2].min(rect[3]) * 0.24).clamp(3.0, 5.5);
    let dy = dx * 0.62;
    let (y_edge, y_tip) = if up {
        (cy + dy * 0.6, cy - dy * 0.6)
    } else {
        (cy - dy * 0.6, cy + dy * 0.6)
    };
    canvas.stroke_segment([cx - dx, y_edge], [cx, y_tip], 1.75, color);
    canvas.stroke_segment([cx, y_tip], [cx + dx, y_edge], 1.75, color);
}

/// Draws a diagonal up-right arrow (`↗`) centered in `rect` for Classic dialog link rows.
fn draw_arrow_up_right(canvas: &mut Canvas, rect: Rect, color: Color) {
    let cx = rect[0] + rect[2] * 0.5;
    let cy = rect[1] + rect[3] * 0.5;
    let r = (rect[2].min(rect[3]) * 0.26).clamp(3.5, 5.5);
    let bl = [cx - r, cy + r];
    let tr = [cx + r, cy - r];
    canvas.stroke_segment(bl, tr, 1.75, color);
    canvas.stroke_segment([tr[0] - r * 1.15, tr[1]], tr, 1.75, color);
    canvas.stroke_segment(tr, [tr[0], tr[1] + r * 1.15], 1.75, color);
}

/// Draws a compact geometric pipeline status icon: green checkmark, amber warning triangle, or
/// muted dot.
fn draw_status_mark(
    canvas: &mut Canvas,
    center: [f32; 2],
    radius: f32,
    good: Option<bool>,
    palette: &crate::theme::ShellPalette,
) {
    let [cx, cy] = center;
    match good {
        Some(true) => {
            let color = palette.success;
            let p1 = [cx - radius * 0.85, cy + radius * 0.05];
            let p2 = [cx - radius * 0.15, cy + radius * 0.72];
            let p3 = [cx + radius * 0.95, cy - radius * 0.68];
            canvas.stroke_segment(p1, p2, 1.8, color);
            canvas.stroke_segment(p2, p3, 1.8, color);
        }
        Some(false) => {
            let color = palette.warning;
            let top = [cx, cy - radius * 0.85];
            let bl = [cx - radius * 0.9, cy + radius * 0.75];
            let br = [cx + radius * 0.9, cy + radius * 0.75];
            canvas.stroke_segment(top, bl, 1.5, color);
            canvas.stroke_segment(bl, br, 1.5, color);
            canvas.stroke_segment(br, top, 1.5, color);
            canvas.circle([cx, cy + radius * 0.25], 1.2, color);
        }
        None => {
            canvas.circle([cx, cy], radius * 0.48, palette.text_muted);
        }
    }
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
