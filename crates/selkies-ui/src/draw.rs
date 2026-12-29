/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Unified immediate-mode 2D drawing canvas targeting GPU display lists, CPU software surfaces,
//! and headless semantic inspection trees from one shell `draw()` pass.
//!
//! Shells draw with [`Canvas`] using logical pixels. In [`CanvasTarget::Gpu`] mode, primitives
//! lower into six-kind [`UiFrame`] commands (`KIND_RECT`, `KIND_GLOW`, `KIND_SHADOW`,
//! `KIND_DOT_GRID`, `KIND_IMAGE`, and `KIND_GLYPH`) backed by a persistent `1024x1024` `Alpha8`
//! TrueType glyph atlas in [`crate::font`]. In [`CanvasTarget::Cpu`] mode, primitives rasterize
//! directly onto a straight-RGBA8 [`CpuSurface`] with antialiased rounded/chamfered signed
//! distance fields and antialiased `swash` glyphs while skipping GPU-only blur/glow passes. In
//! [`CanvasTarget::Inspect`] mode, zero pixel work runs while [`InspectCollector`] records
//! regions, elements, clipping, and interior fill colors without pollution from borders, shadows,
//! glows, hairlines, or decorative dot grids.

use serde::{Deserialize, Serialize};

use crate::batch::{UiFrame, UiGrad, UiTextureId};
use crate::font::{self, COLOR_ATLAS_TEX_ID, Face, GLYPH_ATLAS_TEX_ID};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, ElementSpec, InspectCollector, InspectTree, RegionKind};
use crate::theme::Color;
use std::ops::Range;

/// Reserved texture handle for the shared `1024x1024` `Alpha8` TrueType glyph atlas.
pub const BUILTIN_FONT_ATLAS_ID: UiTextureId = GLYPH_ATLAS_TEX_ID;

/// Horizontal alignment used by [`Canvas::text_clipped`] and [`Canvas::text_clipped_face`].
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    /// Align text to the left edge of the clipping rectangle.
    #[default]
    Left,
    /// Center text horizontally within the clipping rectangle.
    Center,
    /// Align text to the right edge of the clipping rectangle.
    Right,
}

/// Straight-alpha RGBA8 software framebuffer used by CPU rendering and headless PNG snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CpuSurface {
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Tightly packed RGBA8 pixel data (`width * height * 4` bytes).
    pub pixels: Vec<u8>,
}

/// `part` of `whole`, both of 255.
const fn share(whole: u8, part: u8) -> u8 {
    ((whole as u32 * part as u32 + 127) / 255) as u8
}

impl CpuSurface {
    /// Allocates a transparent RGBA8 surface of size `width x height`.
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        Self {
            width,
            height,
            pixels: vec![0; len],
        }
    }

    /// Fills the entire surface with `color`.
    pub fn clear(&mut self, color: Color) {
        let rgba = [color.r, color.g, color.b, color.a];
        let (chunks, _) = self.pixels.as_chunks_mut::<4>();
        for chunk in chunks {
            *chunk = rgba;
        }
    }

    /// Reads the pixel color at `(x, y)` if inside bounds.
    pub fn pixel(&self, x: u32, y: u32) -> Option<Color> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some(Color::rgba(
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ))
    }

    /// Composites a single pixel `color` at `(x, y)` respecting optional scissor `clip`.
    pub fn set_pixel_blended(&mut self, x: i32, y: i32, color: Color, clip: Option<[f32; 4]>) {
        if color.a == 0 || x < 0 || y < 0 {
            return;
        }
        let Ok(ux) = u32::try_from(x) else {
            return;
        };
        let Ok(uy) = u32::try_from(y) else {
            return;
        };
        if ux >= self.width || uy >= self.height {
            return;
        }
        if let Some(c) = clip {
            let fx = ux as f32 + 0.5;
            let fy = uy as f32 + 0.5;
            if fx < c[0] || fy < c[1] || fx > c[0] + c[2] || fy > c[1] + c[3] {
                return;
            }
        }
        self.blend_pixel_unchecked(ux, uy, color);
    }

    /// Composites `color` directly onto `(x, y)` without re-checking bounds.
    fn blend_pixel_unchecked(&mut self, x: u32, y: u32, color: Color) {
        if color.a == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if color.a == 255 {
            self.pixels[idx] = color.r;
            self.pixels[idx + 1] = color.g;
            self.pixels[idx + 2] = color.b;
            self.pixels[idx + 3] = 255;
            return;
        }
        let dst = Color::rgba(
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        );
        let out = color.blend_over(dst);
        self.pixels[idx] = out.r;
        self.pixels[idx + 1] = out.g;
        self.pixels[idx + 2] = out.b;
        self.pixels[idx + 3] = out.a;
    }

    /// Computes clamped integer pixel bounds `[x0, y0, x1, y1]` for `rect` intersected with `clip`.
    fn clipped_bounds(
        &self,
        rect: [f32; 4],
        clip: Option<[f32; 4]>,
    ) -> Option<(u32, u32, u32, u32)> {
        if rect[2] <= 0.0 || rect[3] <= 0.0 || self.width == 0 || self.height == 0 {
            return None;
        }
        let mut x0 = rect[0];
        let mut y0 = rect[1];
        let mut x1 = rect[0] + rect[2];
        let mut y1 = rect[1] + rect[3];
        if let Some(c) = clip {
            x0 = x0.max(c[0]);
            y0 = y0.max(c[1]);
            x1 = x1.min(c[0] + c[2]);
            y1 = y1.min(c[1] + c[3]);
        }
        let ix0 = x0.floor().clamp(0.0, self.width as f32) as u32;
        let iy0 = y0.floor().clamp(0.0, self.height as f32) as u32;
        let ix1 = x1.ceil().clamp(0.0, self.width as f32) as u32;
        let iy1 = y1.ceil().clamp(0.0, self.height as f32) as u32;
        if ix0 >= ix1 || iy0 >= iy1 {
            None
        } else {
            Some((ix0, iy0, ix1, iy1))
        }
    }

    /// Fills an axis-aligned rectangle using an opaque span fast path when `color.a == 255`.
    pub fn fill_rect(&mut self, rect: [f32; 4], color: Color, clip: Option<[f32; 4]>) {
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        for y in y0..y1 {
            self.blend_span(y, x0..x1, color);
        }
    }

    /// Lays one color over a part of a row. What is under it is mostly of few colors, so a result
    /// is kept for as long as it is asked for again.
    fn blend_span(&mut self, y: u32, across: Range<u32>, color: Color) {
        if color.a == 0 || across.is_empty() {
            return;
        }
        let row = y as usize * self.width as usize;
        let cells = (row + across.start as usize) * 4..(row + across.end as usize) * 4;
        let (cells, _) = self.pixels[cells].as_chunks_mut::<4>();
        if color.a == 255 {
            cells.fill([color.r, color.g, color.b, 255]);
            return;
        }
        let mut known: Option<([u8; 4], [u8; 4])> = None;
        for cell in cells {
            let over = match known {
                Some((under, over)) if under == *cell => over,
                _ => {
                    let [r, g, b, a] = *cell;
                    rgba_bytes(color.blend_over(Color::rgba(r, g, b, a)))
                }
            };
            known = Some((*cell, over));
            *cell = over;
        }
    }

    /// Fills a shape whose corners are within `corner` of its box, or the `ring` along its edge,
    /// from the distance a point has to that edge. Between the corners a row has one coverage, so
    /// only what is near the left and the right edge is worked out point by point.
    fn fill_shape(
        &mut self,
        shape: Shape,
        distance: impl Fn(f32, f32) -> f32,
        clip: Option<[f32; 4]>,
        ink: impl Fn(u32, u32) -> Color,
    ) {
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(shape.rect, clip) else {
            return;
        };
        let deep = shape.ring.unwrap_or(0.0) + 0.5;
        let margin = shape.corner + deep * 1.5 + 1.0;
        let [left, _, width, _] = shape.rect;
        let from = ((left + margin).ceil().max(0.0) as u32).clamp(x0, x1);
        let to = ((left + width - margin).floor().max(0.0) as u32).clamp(from, x1);
        let cover = |x: f32, y: u32| {
            let outer = distance(x, y as f32 + 0.5);
            let edge = shape.ring.map_or(outer, |ring| outer.max(-(outer + ring)));
            (0.5 - edge).clamp(0.0, 1.0)
        };
        for y in y0..y1 {
            for x in (x0..from).chain(to..x1) {
                let cover = cover(x as f32 + 0.5, y);
                if cover > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(ink(x, y), cover));
                }
            }
            if from == to {
                continue;
            }
            let cover = cover(left + width * 0.5, y);
            if cover <= 0.0 {
                continue;
            }
            if shape.across {
                for x in from..to {
                    self.blend_pixel_unchecked(x, y, scale_alpha(ink(x, y), cover));
                }
            } else {
                self.blend_span(y, from..to, scale_alpha(ink(from, y), cover));
            }
        }
    }

    /// Rasterizes a solid rounded rectangle using an anti-aliased signed distance field.
    pub fn rounded_rect(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if radius <= 0.5 {
            self.fill_rect(rect, color, clip);
            return;
        }
        let corner = radius.min(rect[2] * 0.5).min(rect[3] * 0.5);
        let shape = Shape::of(rect, corner);
        let edge = |x: f32, y: f32| sdf_rounded_box(x, y, rect, corner);
        self.fill_shape(shape, edge, clip, |_, _| color);
    }

    /// Rasterizes an octagonally chamfered rectangle with 45-degree beveled corners.
    pub fn chamfer_rect(
        &mut self,
        rect: [f32; 4],
        chamfer: f32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if chamfer <= 0.5 {
            self.fill_rect(rect, color, clip);
            return;
        }
        let corner = chamfer.min(rect[2] * 0.5).min(rect[3] * 0.5);
        let edge = |x: f32, y: f32| sdf_chamfer_box(x, y, rect, corner);
        self.fill_shape(Shape::of(rect, corner), edge, clip, |_, _| color);
    }

    /// Rasterizes an inner chamfered-rectangle border stroke of thickness `width`.
    pub fn chamfer_outline(
        &mut self,
        rect: [f32; 4],
        chamfer: f32,
        width: f32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if width <= 0.0 || color.a == 0 {
            return;
        }
        let corner = chamfer.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let shape = Shape {
            ring: Some(width),
            ..Shape::of(rect, corner)
        };
        let edge = |x: f32, y: f32| sdf_chamfer_box(x, y, rect, corner);
        self.fill_shape(shape, edge, clip, |_, _| color);
    }

    /// Rasterizes a smooth anti-aliased solid circle centered at `center`.
    pub fn circle(&mut self, center: [f32; 2], radius: f32, color: Color, clip: Option<[f32; 4]>) {
        if radius <= 0.0 || color.a == 0 {
            return;
        }
        let bbox = [
            center[0] - radius - 1.0,
            center[1] - radius - 1.0,
            (radius + 1.0) * 2.0,
            (radius + 1.0) * 2.0,
        ];
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(bbox, clip) else {
            return;
        };
        for y in y0..y1 {
            let dy = (y as f32 + 0.5) - center[1];
            for x in x0..x1 {
                let dx = (x as f32 + 0.5) - center[0];
                let d = (dx * dx + dy * dy).sqrt() - radius;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(color, cov));
                }
            }
        }
    }

    /// Rasterizes a crisp regular grid of dots, each `dot` pixels wide, across `rect` at `spacing`
    /// pixel intervals.
    pub fn dot_grid(
        &mut self,
        rect: [f32; 4],
        spacing: f32,
        dot: u32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if color.a == 0 || rect[2] <= 0.0 || rect[3] <= 0.0 {
            return;
        }
        let step = spacing.max(4.0);
        let mut y = rect[1] + step * 0.5;
        let y_end = rect[1] + rect[3];
        let x_end = rect[0] + rect[2];
        while y < y_end {
            let iy = y.floor() as i32;
            let mut x = rect[0] + step * 0.5;
            while x < x_end {
                let ix = x.floor() as i32;
                for at in 0..dot * dot {
                    let (across, down) = ((at % dot) as i32, (at / dot) as i32);
                    self.set_pixel_blended(ix + across, iy + down, color, clip);
                }
                x += step;
            }
            y += step;
        }
    }

    /// Rasterizes a rounded rectangle filled with a vertical linear gradient from `top` to `bottom`.
    pub fn grad_v(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        top: Color,
        bottom: Color,
        clip: Option<[f32; 4]>,
    ) {
        if top.a == 0 && bottom.a == 0 {
            return;
        }
        let corner = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let high = rect[3].max(1.0);
        let ink = |_: u32, y: u32| {
            let at = (y as f32 + 0.5 - rect[1]) / high;
            top.lerp(bottom, at.clamp(0.0, 1.0))
        };
        self.fill_shape(
            Shape::of(rect, corner),
            gradient_edge(rect, corner),
            clip,
            ink,
        );
    }

    /// Rasterizes a rounded rectangle filled with a horizontal linear gradient from `left` to `right`.
    pub fn grad_h(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        left: Color,
        right: Color,
        clip: Option<[f32; 4]>,
    ) {
        if left.a == 0 && right.a == 0 {
            return;
        }
        let corner = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let wide = rect[2].max(1.0);
        let ink = |x: u32, _: u32| {
            let at = (x as f32 + 0.5 - rect[0]) / wide;
            left.lerp(right, at.clamp(0.0, 1.0))
        };
        let shape = Shape {
            across: true,
            ..Shape::of(rect, corner)
        };
        self.fill_shape(shape, gradient_edge(rect, corner), clip, ink);
    }

    /// Rasterizes an inner rounded-rectangle stroke of thickness `width`.
    pub fn outline(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        width: f32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if width <= 0.0 || color.a == 0 {
            return;
        }
        let corner = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let shape = Shape {
            ring: Some(width),
            ..Shape::of(rect, corner)
        };
        let edge = |x: f32, y: f32| sdf_rounded_box(x, y, rect, corner);
        self.fill_shape(shape, edge, clip, |_, _| color);
    }

    /// Blits a single antialiased `Alpha8` glyph bitmap at integer destination `origin = [x, y]`
    /// with dimensions `size = [width, height]`.
    fn blit_bitmap(
        &mut self,
        origin: [i32; 2],
        size: [u32; 2],
        pixel: impl Fn(usize) -> Color,
        clip: Option<[f32; 4]>,
    ) {
        let [dst_x, dst_y] = origin;
        let [width, height] = size;
        if width == 0 || height == 0 {
            return;
        }
        let w = width as usize;
        let h = height as usize;
        for row in 0..h {
            let py = dst_y + (row as i32);
            if py < 0 || py >= (self.height as i32) {
                continue;
            }
            if let Some(c) = clip {
                let fy = (py as f32) + 0.5;
                if fy < c[1] || fy > c[1] + c[3] {
                    continue;
                }
            }
            let row_off = row * w;
            for col in 0..w {
                let color = pixel(row_off + col);
                if color.a == 0 {
                    continue;
                }
                let px = dst_x + (col as i32);
                if px < 0 || px >= (self.width as i32) {
                    continue;
                }
                if let Some(c) = clip {
                    let fx = (px as f32) + 0.5;
                    if fx < c[0] || fx > c[0] + c[2] {
                        continue;
                    }
                }
                self.blend_pixel_unchecked(px as u32, py as u32, color);
            }
        }
    }

    /// Draws a bitmap by how much of each pixel `color` covers.
    fn blit_alpha_bitmap(
        &mut self,
        origin: [i32; 2],
        size: [u32; 2],
        alpha: &[u8],
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        let covered = |at: usize| color.with_alpha(share(color.a, alpha[at]));
        self.blit_bitmap(origin, size, covered, clip);
    }

    /// Rasterizes antialiased TrueType text in `Face::Regular` at `pos = [x, y]` (top-left of the
    /// first line).
    pub fn draw_text(
        &mut self,
        pos: [f32; 2],
        size: f32,
        color: Color,
        text: &str,
        clip: Option<[f32; 4]>,
    ) {
        self.draw_text_face(pos, size, Face::Regular, color, text, clip);
    }

    /// Rasterizes antialiased TrueType text in `face` at `pos = [x, y]` (top-left of the first
    /// line).
    pub fn draw_text_face(
        &mut self,
        pos: [f32; 2],
        size: f32,
        face: Face,
        color: Color,
        text: &str,
        clip: Option<[f32; 4]>,
    ) {
        if color.a == 0 || size <= 0.0 || text.is_empty() {
            return;
        }
        let fm = font::font_metrics(face, size);
        let mut pen_x = pos[0];
        let mut baseline_y = pos[1] + (size + fm.cap_height) * 0.5;

        for line in text.split('\n') {
            for piece in font::pieces(line) {
                let glyph = font::rasterize(face, size, &piece);
                if glyph.width > 0 && glyph.height > 0 {
                    let gx = (pen_x + (glyph.left as f32)).round() as i32;
                    let gy = (baseline_y - (glyph.top as f32)).round() as i32;
                    self.blit_alpha_bitmap(
                        [gx, gy],
                        [glyph.width, glyph.height],
                        &glyph.alpha,
                        color,
                        clip,
                    );
                    if let Some(own) = &glyph.color {
                        let own = own.as_chunks::<4>().0;
                        let pixel = |at: usize| {
                            let [r, g, b, a] = own[at];
                            Color::rgba(r, g, b, share(color.a, a))
                        };
                        self.blit_bitmap([gx, gy], [glyph.width, glyph.height], pixel, clip);
                    }
                }
                pen_x += glyph.advance;
            }
            pen_x = pos[0];
            baseline_y += fm.line_height;
        }
    }

    /// Rasterizes a single optically centered glyph from `face` (icon or prompt) inside `rect`.
    pub fn draw_centered_glyph(
        &mut self,
        rect: [f32; 4],
        size: f32,
        face: Face,
        glyph_str: &str,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if color.a == 0 || size <= 0.0 {
            return;
        }
        let glyph = font::rasterize(face, size, &font::mark(glyph_str));
        if glyph.width == 0 || glyph.height == 0 {
            return;
        }
        let gx = (rect[0] + (rect[2] - (glyph.width as f32)) * 0.5).round() as i32;
        let gy = (rect[1] + (rect[3] - (glyph.height as f32)) * 0.5).round() as i32;
        self.blit_alpha_bitmap(
            [gx, gy],
            [glyph.width, glyph.height],
            &glyph.alpha,
            color,
            clip,
        );
    }

    /// Bilinearly scales and composites a straight-alpha RGBA8 image into `rect` with rounded or
    /// chamfered corner clipping for CPU software thumbnail fallbacks.
    #[expect(
        clippy::too_many_arguments,
        reason = "software RGBA thumbnail blitter exposes explicit rect, UV crop, dimensions, SDF corners, tint, and clip"
    )]
    pub fn blit_rgba_rounded(
        &mut self,
        rect: [f32; 4],
        uv: [f32; 4],
        src_size: [u32; 2],
        src_rgba: &[u8],
        radius: f32,
        chamfer: f32,
        tint: Color,
        clip: Option<[f32; 4]>,
    ) {
        let [sw, sh] = src_size;
        let expected = (sw as usize).saturating_mul(sh as usize).saturating_mul(4);
        if sw == 0 || sh == 0 || src_rgba.len() != expected || tint.a == 0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let r = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let c = chamfer.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let dst_w = rect[2].max(1.0);
        let dst_h = rect[3].max(1.0);
        let max_sx = (sw - 1) as f32;
        let max_sy = (sh - 1) as f32;
        let sw_usize = sw as usize;

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let local_v = ((py - rect[1]) / dst_h).clamp(0.0, 1.0);
            let sample_v = (uv[1] + (uv[3] - uv[1]) * local_v).clamp(0.0, 1.0);
            let sy_f = sample_v * max_sy;
            let sy0 = (sy_f.floor() as u32).min(sh - 1) as usize;
            let sy1 = (sy0 + 1).min((sh - 1) as usize);
            let fy = sy_f - (sy0 as f32);

            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let cov = if c > 0.5 {
                    (0.5 - sdf_chamfer_box(px, py, rect, c)).clamp(0.0, 1.0)
                } else if r > 0.5 {
                    (0.5 - sdf_rounded_box(px, py, rect, r)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if cov <= 0.0 {
                    continue;
                }

                let local_u = ((px - rect[0]) / dst_w).clamp(0.0, 1.0);
                let sample_u = (uv[0] + (uv[2] - uv[0]) * local_u).clamp(0.0, 1.0);
                let sx_f = sample_u * max_sx;
                let sx0 = (sx_f.floor() as u32).min(sw - 1) as usize;
                let sx1 = (sx0 + 1).min((sw - 1) as usize);
                let fx = sx_f - (sx0 as f32);

                let i00 = (sy0 * sw_usize + sx0) * 4;
                let i10 = (sy0 * sw_usize + sx1) * 4;
                let i01 = (sy1 * sw_usize + sx0) * 4;
                let i11 = (sy1 * sw_usize + sx1) * 4;
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let sample_ch = |off: usize| -> f32 {
                    f32::from(src_rgba[i00 + off]) * w00
                        + f32::from(src_rgba[i10 + off]) * w10
                        + f32::from(src_rgba[i01 + off]) * w01
                        + f32::from(src_rgba[i11 + off]) * w11
                };
                let sr = (sample_ch(0) * (f32::from(tint.r) / 255.0))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let sg = (sample_ch(1) * (f32::from(tint.g) / 255.0))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let sb = (sample_ch(2) * (f32::from(tint.b) / 255.0))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let sa = (sample_ch(3) * (f32::from(tint.a) / 255.0) * cov)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                if sa > 0 {
                    self.blend_pixel_unchecked(x, y, Color::rgba(sr, sg, sb, sa));
                }
            }
        }
    }

    /// Rasterizes a thick anti-aliased line segment from `a` to `b` for telemetry sparklines.
    pub fn draw_line(
        &mut self,
        a: [f32; 2],
        b: [f32; 2],
        thickness: f32,
        color: Color,
        clip: Option<[f32; 4]>,
    ) {
        if color.a == 0 || thickness <= 0.0 {
            return;
        }
        let half = thickness * 0.5;
        let min_x = a[0].min(b[0]) - half - 1.0;
        let min_y = a[1].min(b[1]) - half - 1.0;
        let max_x = a[0].max(b[0]) + half + 1.0;
        let max_y = a[1].max(b[1]) + half + 1.0;
        let Some((x0, y0, x1, y1)) =
            self.clipped_bounds([min_x, min_y, max_x - min_x, max_y - min_y], clip)
        else {
            return;
        };

        let abx = b[0] - a[0];
        let aby = b[1] - a[1];
        let ab_len_sq = abx * abx + aby * aby;

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let t = if ab_len_sq > f32::EPSILON {
                    (((px - a[0]) * abx + (py - a[1]) * aby) / ab_len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = a[0] + abx * t;
                let cy = a[1] + aby * t;
                let dist = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - half;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(color, cov));
                }
            }
        }
    }

    /// Rasterizes a smooth telemetry sparkline with translucent vertical gradient area fill, its line
    /// `stroke.0` pixels thick.
    pub fn draw_area_sparkline(
        &mut self,
        rect: [f32; 4],
        values: &[f32],
        max_val: f32,
        (thickness, stroke): (f32, Color),
        fill_top: Color,
        clip: Option<[f32; 4]>,
    ) {
        if values.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 || max_val <= 0.0 {
            return;
        }
        let count = values.len();
        if count == 1 {
            let norm = (values[0] / max_val).clamp(0.0, 1.0);
            let y = rect[1] + rect[3] * (1.0 - norm);
            self.grad_v(
                [rect[0], y, rect[2], rect[1] + rect[3] - y],
                0.0,
                fill_top,
                fill_top.with_alpha(0),
                clip,
            );
            self.draw_line(
                [rect[0], y],
                [rect[0] + rect[2], y],
                thickness,
                stroke,
                clip,
            );
            return;
        }

        // Fill vertical gradient area under the piecewise-linear curve.
        if fill_top.a > 0
            && let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip)
        {
            let bottom = rect[1] + rect[3];
            let span = (count - 1) as f32;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let u = ((px - rect[0]) / rect[2]).clamp(0.0, 1.0) * span;
                let idx = (u.floor() as usize).min(count - 2);
                let frac = u - (idx as f32);
                let v = values[idx] * (1.0 - frac) + values[idx + 1] * frac;
                let norm = (v / max_val).clamp(0.0, 1.0);
                let curve_y = bottom - norm * rect[3];
                let fill_h = (bottom - curve_y).max(1.0);
                let start_y = (curve_y.floor().max(y0 as f32) as u32).min(y1);
                for y in start_y..y1 {
                    let py = y as f32 + 0.5;
                    let t = ((py - curve_y) / fill_h).clamp(0.0, 1.0);
                    let col = fill_top.lerp(fill_top.with_alpha(0), t);
                    if col.a > 0 {
                        self.blend_pixel_unchecked(x, y, col);
                    }
                }
            }
        }

        // Stroke the crisp anti-aliased top line.
        let step_x = rect[2] / ((count - 1) as f32);
        let mut prev = [
            rect[0],
            rect[1] + rect[3] * (1.0 - (values[0] / max_val).clamp(0.0, 1.0)),
        ];
        for (idx, &v) in values.iter().enumerate().skip(1) {
            let cur = [
                rect[0] + (idx as f32) * step_x,
                rect[1] + rect[3] * (1.0 - (v / max_val).clamp(0.0, 1.0)),
            ];
            self.draw_line(prev, cur, thickness, stroke, clip);
            prev = cur;
        }
    }

    /// Rasterizes an anti-aliased circular progress ring starting at 12 o'clock clockwise.
    ///
    /// `colors` holds `(track, fill)`.
    pub fn progress_ring(
        &mut self,
        center: [f32; 2],
        radius: f32,
        thickness: f32,
        frac: f32,
        colors: (Color, Color),
        clip: Option<[f32; 4]>,
    ) {
        self.arc_ring(
            center, radius, thickness, frac, colors.0, colors.1, colors.1, clip,
        );
    }

    /// Rasterizes an anti-aliased circular gauge sweeping clockwise from 12 o'clock with a smooth
    /// angular gradient from `fill_start` to `fill_end`.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches public Canvas::arc_ring parameters plus software clip rect"
    )]
    pub fn arc_ring(
        &mut self,
        center: [f32; 2],
        radius: f32,
        thickness: f32,
        frac: f32,
        track: Color,
        fill_start: Color,
        fill_end: Color,
        clip: Option<[f32; 4]>,
    ) {
        if radius <= 0.5 || thickness <= 0.0 {
            return;
        }
        let half_t = thickness * 0.5;
        let outer = radius + half_t + 1.0;
        let bbox = [
            center[0] - outer,
            center[1] - outer,
            outer * 2.0,
            outer * 2.0,
        ];
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(bbox, clip) else {
            return;
        };
        let clamped_frac = frac.clamp(0.0, 1.0);
        let sweep = clamped_frac * std::f32::consts::TAU;

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let dy = py - center[1];
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let dx = px - center[0];
                let dist = (dx * dx + dy * dy).sqrt();
                let ring_d = (dist - radius).abs() - half_t;
                let cov = (0.5 - ring_d).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let mut angle = dy.atan2(dx) + std::f32::consts::FRAC_PI_2;
                if angle < 0.0 {
                    angle += std::f32::consts::TAU;
                }
                let color = if sweep > 0.0 && angle <= sweep {
                    let t = (angle / sweep).clamp(0.0, 1.0);
                    fill_start.lerp(fill_end, t)
                } else {
                    track
                };
                if color.a > 0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(color, cov));
                }
            }
        }
    }
}

/// Active rendering backend wrapped by [`Canvas`].
#[derive(Clone, Debug)]
pub enum CanvasTarget {
    /// Emits packed GPU commands into a [`UiFrame`] display list.
    Gpu(UiFrame),
    /// Rasterizes directly into a software RGBA8 [`CpuSurface`].
    Cpu(CpuSurface),
    /// Performs zero pixel work while collecting the full [`InspectTree`].
    Inspect,
}

/// Unified 2D drawing surface and semantic inspector collector passed to every shell's `draw()`.
#[derive(Clone, Debug)]
pub struct Canvas {
    target: CanvasTarget,
    metrics: DisplayMetrics,
    /// Pixels of a software surface to a point.
    dense: f32,
    clip_stack: Vec<[f32; 4]>,
    inspect: InspectCollector,
}

impl Canvas {
    /// Creates a GPU display-list canvas sized to `metrics`.
    pub fn new_gpu(metrics: DisplayMetrics) -> Self {
        let mut frame = UiFrame::new();
        frame.epoch = font::atlas_epoch();
        Self {
            target: CanvasTarget::Gpu(frame),
            metrics,
            dense: 1.0,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
        }
    }

    /// Creates a CPU software rasterizer canvas with a pixel to each point of `metrics`.
    pub fn new_cpu(metrics: DisplayMetrics) -> Self {
        Self::new_cpu_sized(metrics, (metrics.width, metrics.height))
    }

    /// Creates a CPU software rasterizer canvas that draws all of `metrics` on `size` pixels.
    pub fn new_cpu_sized(metrics: DisplayMetrics, size: (u32, u32)) -> Self {
        Self {
            target: CanvasTarget::Cpu(CpuSurface::new(size.0, size.1)),
            metrics,
            dense: size.0 as f32 / metrics.width.max(1) as f32,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
        }
    }

    /// Creates a zero-rasterization headless inspection canvas sized to `metrics`.
    pub fn new_inspect(metrics: DisplayMetrics) -> Self {
        Self {
            target: CanvasTarget::Inspect,
            metrics,
            dense: 1.0,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
        }
    }

    /// Returns `true` when this canvas targets a GPU display list.
    pub fn is_gpu(&self) -> bool {
        matches!(self.target, CanvasTarget::Gpu(_))
    }

    /// Returns the viewport metrics active for this frame.
    pub fn metrics(&self) -> DisplayMetrics {
        self.metrics
    }

    /// Returns the active scissor clip rectangle, if any.
    fn current_clip(&self) -> Option<[f32; 4]> {
        self.clip_stack.last().copied()
    }

    /// Clears the canvas to `color`.
    pub fn clear(&mut self, color: Color) {
        self.inspect.record_clear(color);
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.clear = rgba_bytes(color);
            }
            CanvasTarget::Cpu(surface) => surface.clear(color),
            CanvasTarget::Inspect => {}
        }
    }

    /// Pushes a scissor clip rectangle intersected with the active clip region.
    pub fn push_clip(&mut self, rect: [f32; 4]) {
        let effective = match self.current_clip() {
            Some(prev) => intersect_rects(prev, rect),
            None => rect,
        };
        self.clip_stack.push(effective);
        if let CanvasTarget::Gpu(frame) = &mut self.target {
            frame.push_clip(effective);
        }
    }

    /// Pops the most recently pushed scissor clip rectangle.
    pub fn pop_clip(&mut self) {
        if self.clip_stack.pop().is_some()
            && let CanvasTarget::Gpu(frame) = &mut self.target
        {
            frame.push_unclip();
        }
    }

    /// Draws an axis-aligned solid rectangle.
    pub fn fill_rect(&mut self, rect: [f32; 4], color: Color) {
        self.note_fill(rect, color);
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, 0.0, 0.0, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => {
                surface.fill_rect(by(rect, k), color, clip.map(|clip| by(clip, k)))
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a solid rounded rectangle.
    pub fn rounded_rect(&mut self, rect: [f32; 4], radius: f32, color: Color) {
        self.note_fill(rect, color);
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, radius, 0.0, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => {
                surface.rounded_rect(by(rect, k), radius * k, color, clip.map(|clip| by(clip, k)))
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a rectangle with 45-degree chamfered corners (used by the Vector-01 technical shell).
    pub fn chamfer_rect(&mut self, rect: [f32; 4], chamfer: f32, color: Color) {
        self.note_fill(rect, color);
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, 0.0, 0.0, chamfer, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => surface.chamfer_rect(
                by(rect, k),
                chamfer * k,
                color,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an inner 45-degree chamfered border stroke.
    ///
    /// Never records an interior paint in [`CanvasTarget::Inspect`] mode.
    pub fn chamfer_outline(&mut self, rect: [f32; 4], chamfer: f32, width: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) || width <= 0.0 || color.a == 0 {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, 0.0, width, chamfer, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => {
                surface.chamfer_outline(
                    by(rect, k),
                    chamfer * k,
                    width * k,
                    color,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a rounded rectangle with a vertical linear gradient from `top` to `bottom`.
    pub fn grad_v(&mut self, rect: [f32; 4], radius: f32, top: Color, bottom: Color) {
        self.note_fill(rect, top.lerp(bottom, 0.5));
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    0.0,
                    0.0,
                    UiGrad::Vertical,
                    rgba_bytes(top),
                    rgba_bytes(bottom),
                );
            }
            CanvasTarget::Cpu(surface) => surface.grad_v(
                by(rect, k),
                radius * k,
                top,
                bottom,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Tells the inspector of a fill, as far as the clip lets it show.
    fn note_fill(&mut self, rect: [f32; 4], color: Color) {
        let seen = self
            .current_clip()
            .map_or(rect, |clip| intersect_rects(rect, clip));
        self.inspect.record_fill(seen, color);
    }

    /// Draws a rounded rectangle with a horizontal linear gradient from `left` to `right`.
    pub fn grad_h(&mut self, rect: [f32; 4], radius: f32, left: Color, right: Color) {
        self.note_fill(rect, left.lerp(right, 0.5));
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    0.0,
                    0.0,
                    UiGrad::Horizontal,
                    rgba_bytes(left),
                    rgba_bytes(right),
                );
            }
            CanvasTarget::Cpu(surface) => surface.grad_h(
                by(rect, k),
                radius * k,
                left,
                right,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an inner rounded-rectangle border stroke.
    ///
    /// Returns immediately in [`CanvasTarget::Inspect`] mode and never records an interior fill so
    /// thin borders never pollute `LowContrast` interior surface sampling.
    pub fn outline(&mut self, rect: [f32; 4], radius: f32, width: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) || width <= 0.0 || color.a == 0 {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, radius, width, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => surface.outline(
                by(rect, k),
                radius * k,
                width * k,
                color,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an analytic rounded-box drop shadow behind `rect` on GPU surfaces only.
    ///
    /// Strict no-op on CPU software and inspection canvases so software mode stays crisp and fast
    /// and shadow geometry never pollutes `InspectTree` interior paints.
    pub fn shadow(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        spread: f32,
        offset_y: f32,
        color: Color,
    ) {
        if !self.is_gpu() || color.a == 0 || spread <= 0.0 {
            return;
        }
        if let CanvasTarget::Gpu(frame) = &mut self.target {
            frame.push_shadow(rect, radius, spread, offset_y, rgba_bytes(color));
        }
    }

    /// Draws a smooth radial ambient glow centered at `center` on GPU surfaces only.
    ///
    /// Strict no-op on CPU software and inspection canvases.
    pub fn radial_glow(&mut self, center: [f32; 2], radius: f32, color: Color) {
        if !self.is_gpu() || color.a == 0 || radius <= 0.0 {
            return;
        }
        if let CanvasTarget::Gpu(frame) = &mut self.target {
            frame.push_radial_glow(center, radius, rgba_bytes(color));
        }
    }

    /// Draws a symmetric soft outer SDF focus halo behind `rect` on GPU surfaces only.
    ///
    /// Strict no-op on CPU software and inspection canvases.
    pub fn focus_glow(&mut self, rect: [f32; 4], radius: f32, spread: f32, color: Color) {
        self.shadow(rect, radius, spread, 0.0, color);
    }

    /// Draws a subtle procedural dot grid across `rect` at `spacing` pixel steps.
    ///
    /// Emits [`crate::batch::UiCmd::DotGrid`] on GPU, crisp 1px dots on CPU, and is a no-op in
    /// inspection mode.
    pub fn dot_grid(&mut self, rect: [f32; 4], spacing: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) || color.a == 0 {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_dot_grid(rect, spacing, rgba_bytes(color));
            }
            CanvasTarget::Cpu(surface) => surface.dot_grid(
                by(rect, k),
                spacing * k,
                k.round().max(1.0) as u32,
                color,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a crisp 1px horizontal specular or divider hairline without polluting inspection
    /// interior fill sampling.
    pub fn hairline_h(&mut self, x: f32, y: f32, w: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) || w <= 0.0 || color.a == 0 {
            return;
        }
        let rect = [x, y, w, 1.0];
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, 0.0, 0.0, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => {
                surface.fill_rect(by(rect, k), color, clip.map(|clip| by(clip, k)))
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a crisp 1px vertical divider hairline without polluting inspection interior fills.
    pub fn hairline_v(&mut self, x: f32, y: f32, h: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) || h <= 0.0 || color.a == 0 {
            return;
        }
        let rect = [x, y, 1.0, h];
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, 0.0, 0.0, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => {
                surface.fill_rect(by(rect, k), color, clip.map(|clip| by(clip, k)))
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an anti-aliased filled SDF circle centered at `center`.
    pub fn circle(&mut self, center: [f32; 2], radius: f32, color: Color) {
        if radius <= 0.0 || color.a == 0 {
            return;
        }
        let rect = [
            center[0] - radius,
            center[1] - radius,
            radius * 2.0,
            radius * 2.0,
        ];
        self.note_fill(rect, color);
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let c = rgba_bytes(color);
                frame.push_rect(rect, radius, 0.0, 0.0, UiGrad::Solid, c, c);
            }
            CanvasTarget::Cpu(surface) => surface.circle(
                by(center, k),
                radius * k,
                color,
                clip.map(|clip| by(clip, k)),
            ),
            CanvasTarget::Inspect => {}
        }
    }

    /// Measures the bounding box `(width, height)` in logical pixels for `text` at `size` in
    /// [`Face::Regular`].
    pub fn measure_text(&self, size: f32, text: &str) -> (f32, f32) {
        font::measure_text(Face::Regular, size, text)
    }

    /// Measures the bounding box `(width, height)` in logical pixels for `text` in `face` at
    /// `size`.
    pub fn measure_text_face(&self, face: Face, size: f32, text: &str) -> (f32, f32) {
        font::measure_text(face, size, text)
    }

    /// Truncates `text` with `"..."` only when its advance width in `face` at `size` exceeds
    /// `max_width`.
    pub fn fit_text_face(&self, face: Face, size: f32, text: &str, max_width: f32) -> String {
        font::fit_text(face, size, text, max_width)
    }

    /// Draws `text` in [`Face::Regular`] starting at `pos = [x, y]` without clipping.
    pub fn text(&mut self, pos: [f32; 2], size: f32, color: Color, text: &str) {
        self.text_face(pos, size, Face::Regular, color, text);
    }

    /// Draws `text` in `face` starting at `pos = [x, y]` without clipping.
    pub fn text_face(&mut self, pos: [f32; 2], size: f32, face: Face, color: Color, text: &str) {
        let (w, h) = font::measure_text(face, size, text);
        self.inspect
            .record_text([pos[0], pos[1], w, h], color, false);
        self.draw_text_raw(pos, size, face, color, text);
    }

    /// Draws `text` in [`Face::Regular`] clipped and horizontally aligned inside `rect`, returning
    /// `true` when `text` overflowed `rect` and recording that overflow in the inspection tree.
    pub fn text_clipped(
        &mut self,
        rect: [f32; 4],
        size: f32,
        color: Color,
        align: TextAlign,
        text: &str,
    ) -> bool {
        self.text_clipped_face(rect, size, Face::Regular, color, align, text)
    }

    /// Draws `text` in `face` clipped and horizontally aligned inside `rect`, returning `true`
    /// when `text` overflowed `rect` and recording that overflow in the inspection tree.
    pub fn text_clipped_face(
        &mut self,
        rect: [f32; 4],
        size: f32,
        face: Face,
        color: Color,
        align: TextAlign,
        text: &str,
    ) -> bool {
        let (tw, th) = font::measure_text(face, size, text);
        let clipped = tw > rect[2] + 0.5 || th > rect[3] + 0.5;
        let x = match align {
            TextAlign::Left => rect[0],
            TextAlign::Center => rect[0] + ((rect[2] - tw) * 0.5).max(0.0),
            TextAlign::Right => rect[0] + (rect[2] - tw).max(0.0),
        };
        let y = rect[1] + ((rect[3] - th) * 0.5).max(0.0);

        self.inspect.record_text(rect, color, clipped);
        self.push_clip(rect);
        self.draw_text_raw([x, y], size, face, color, text);
        self.pop_clip();
        clipped
    }

    /// Tells the inspector that a text at `rect` is written shorter than it is.
    pub fn note_cut(&mut self, rect: [f32; 4], color: Color) {
        self.inspect.record_cut(rect, color);
    }

    /// Draws a rounded `Rgba8` textured quad (such as an uploaded application icon) on GPU
    /// canvases.
    ///
    /// On CPU software and headless inspection canvases, this method is a no-op so callers can
    /// render a styled vector fallback without emitting invalid texture references.
    pub fn image(&mut self, rect: [f32; 4], tex_id: UiTextureId, radius: f32, tint: Color) {
        if rect[2] <= 0.0 || rect[3] <= 0.0 || tint.a == 0 {
            return;
        }
        if let CanvasTarget::Gpu(frame) = &mut self.target {
            frame.push_image(
                rect,
                [0.0, 0.0, 1.0, 1.0],
                radius,
                rgba_bytes(tint),
                tex_id,
                false,
                [0.0; 4],
            );
        }
    }

    /// Draws an `Rgba8` textured quad on GPU canvases AND blits the decoded RGBA8 buffer directly
    /// on CPU software canvases, with optional aspect-preserving center-crop (`cover == true`) and
    /// rounded or chamfered corners.
    ///
    /// In [`CanvasTarget::Inspect`] mode this performs zero pixel work and does not distort
    /// interior fill contrast sampling.
    #[expect(
        clippy::too_many_arguments,
        reason = "unified GPU+CPU image primitive accepts rect, texture handle, corner radius/chamfer, tint, optional CPU pixels, and cover crop flag"
    )]
    pub fn image_rgba(
        &mut self,
        rect: [f32; 4],
        tex_id: UiTextureId,
        radius: f32,
        chamfer: f32,
        tint: Color,
        cpu_rgba: Option<(u32, u32, &[u8])>,
        cover: bool,
    ) {
        if rect[2] <= 0.0 || rect[3] <= 0.0 || tint.a == 0 {
            return;
        }
        let uv = match cpu_rgba {
            Some((sw, sh, _)) if cover && sw > 0 && sh > 0 => {
                cover_crop_uv(rect[2], rect[3], sw as f32, sh as f32)
            }
            _ => [0.0, 0.0, 1.0, 1.0],
        };
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let effective_r = if chamfer > 0.0 { chamfer } else { radius };
                frame.push_image(
                    rect,
                    uv,
                    effective_r,
                    rgba_bytes(tint),
                    tex_id,
                    false,
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => {
                if let Some((sw, sh, pixels)) = cpu_rgba {
                    surface.blit_rgba_rounded(
                        by(rect, k),
                        uv,
                        [sw, sh],
                        pixels,
                        radius * k,
                        chamfer * k,
                        tint,
                        clip.map(|clip| by(clip, k)),
                    );
                }
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an optically centered Phosphor Regular vector icon (`Face::Icons`) inside `rect`.
    pub fn icon(&mut self, rect: [f32; 4], size: f32, glyph: &str, color: Color) {
        self.draw_centered_glyph_raw(rect, size, Face::Icons, glyph, color);
    }

    /// Draws an optically centered PromptFont gamepad or keyboard prompt (`Face::Prompts`) inside
    /// `rect`.
    pub fn prompt_glyph(&mut self, rect: [f32; 4], size: f32, glyph: &str, color: Color) {
        self.draw_centered_glyph_raw(rect, size, Face::Prompts, glyph, color);
    }

    /// The pixels to a point that letters and icons are drawn with, so that each pixel of theirs is
    /// one of the screen's, whichever the screen's scale and the page's zoom.
    fn gpu_glyph_scale(&self) -> f32 {
        if self.metrics.scale.is_finite() {
            self.metrics.scale.clamp(0.25, 4.0)
        } else {
            1.0
        }
    }

    /// Emits a single optically centered glyph to the active GPU or CPU backend without mutating
    /// inspector text-clipping records.
    fn draw_centered_glyph_raw(
        &mut self,
        rect: [f32; 4],
        size: f32,
        face: Face,
        glyph_str: &str,
        color: Color,
    ) {
        if color.a == 0 || size <= 0.0 || glyph_str.is_empty() {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        let dpr = self.gpu_glyph_scale();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let piece = font::mark(glyph_str);
                let entry = font::gpu_glyph_entry(face, size * dpr, &piece, &mut frame.uploads);
                if entry.width == 0 || entry.height == 0 {
                    return;
                }
                let inv = 1.0 / dpr;
                let gw = (entry.width as f32) * inv;
                let gh = (entry.height as f32) * inv;
                let gx = ((rect[0] + (rect[2] - gw) * 0.5) * dpr).round() * inv;
                let gy = ((rect[1] + (rect[3] - gh) * 0.5) * dpr).round() * inv;
                frame.push_glyph(
                    [gx, gy, gw, gh],
                    entry.uv,
                    BUILTIN_FONT_ATLAS_ID,
                    rgba_bytes(color),
                );
            }
            CanvasTarget::Cpu(surface) => {
                surface.draw_centered_glyph(
                    by(rect, k),
                    size * k,
                    face,
                    glyph_str,
                    color,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Emits antialiased TrueType glyphs to the active GPU or CPU backend without mutating
    /// inspector records.
    fn draw_text_raw(&mut self, pos: [f32; 2], size: f32, face: Face, color: Color, text: &str) {
        if color.a == 0 || size <= 0.0 || text.is_empty() {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        let dpr = self.gpu_glyph_scale();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let fm = font::font_metrics(face, size);
                let phys_size = size * dpr;
                let inv = 1.0 / dpr;
                let rgba = rgba_bytes(color);
                let mut pen_x = pos[0];
                let mut baseline_y = pos[1] + (size + fm.cap_height) * 0.5;

                for line in text.split('\n') {
                    for piece in font::pieces(line) {
                        let entry =
                            font::gpu_glyph_entry(face, phys_size, &piece, &mut frame.uploads);
                        if entry.width > 0 && entry.height > 0 {
                            let gx = ((pen_x + (entry.left as f32) * inv) * dpr).round() * inv;
                            let gy = ((baseline_y - (entry.top as f32) * inv) * dpr).round() * inv;
                            let (w, h) = (entry.width as f32 * inv, entry.height as f32 * inv);
                            let place = [gx, gy, w, h];
                            frame.push_glyph(place, entry.uv, BUILTIN_FONT_ATLAS_ID, rgba);
                            if let Some(uv) = entry.color {
                                let faint = [255, 255, 255, color.a];
                                let atlas = COLOR_ATLAS_TEX_ID;
                                frame.push_image(place, uv, 0.0, faint, atlas, false, [0.0; 4]);
                            }
                        }
                        pen_x += entry.advance * inv;
                    }
                    pen_x = pos[0];
                    baseline_y += fm.line_height;
                }
            }
            CanvasTarget::Cpu(surface) => {
                surface.draw_text_face(
                    by(pos, k),
                    size * k,
                    face,
                    color,
                    text,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a straight antialiased stroke segment from `from` to `to` with pixel thickness `width`.
    pub fn stroke_segment(&mut self, from: [f32; 2], to: [f32; 2], width: f32, color: Color) {
        if color.a == 0
            || !width.is_finite()
            || width <= 0.0
            || !from[0].is_finite()
            || !from[1].is_finite()
            || !to[0].is_finite()
            || !to[1].is_finite()
        {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let dx = to[0] - from[0];
                let dy = to[1] - from[1];
                let dist = dx.hypot(dy);
                let steps = ((dist / (width * 0.45).max(0.65)).ceil().max(1.0) as usize).min(256);
                let r = width * 0.5;
                let rgba = rgba_bytes(color);
                for i in 0..=steps {
                    let t = (i as f32) / (steps as f32);
                    let x = from[0] + dx * t;
                    let y = from[1] + dy * t;
                    frame.push_rect(
                        [x - r, y - r, width, width],
                        r,
                        0.0,
                        0.0,
                        UiGrad::Solid,
                        rgba,
                        rgba,
                    );
                }
            }
            CanvasTarget::Cpu(surface) => {
                surface.draw_line(
                    by(from, k),
                    by(to, k),
                    width * k,
                    color,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a live telemetry sparkline across `rect` normalized against `max_val`.
    pub fn sparkline(&mut self, rect: [f32; 4], values: &[f32], max_val: f32, color: Color) {
        self.area_sparkline(rect, values, max_val, color, scale_alpha(color, 0.35));
    }

    /// Draws a telemetry sparkline with a smooth line stroke and subtle vertical gradient area
    /// fill underneath.
    pub fn area_sparkline(
        &mut self,
        rect: [f32; 4],
        values: &[f32],
        max_val: f32,
        stroke: Color,
        fill_top: Color,
    ) {
        if values.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 || max_val <= 0.0 {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        let count = values.len();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let bar_w = (rect[2] / (count as f32)).max(1.0);
                let top_rgba = rgba_bytes(fill_top);
                let bot_rgba = rgba_bytes(fill_top.with_alpha(0));
                let cap_rgba = rgba_bytes(stroke);
                for (idx, &v) in values.iter().enumerate() {
                    let norm = (v / max_val).clamp(0.0, 1.0);
                    let h = (norm * rect[3]).max(1.0);
                    let x = rect[0] + (idx as f32) * bar_w;
                    let y = rect[1] + rect[3] - h;
                    let w = if bar_w > 2.5 { bar_w - 0.5 } else { bar_w };
                    if fill_top.a > 0 {
                        frame.push_rect(
                            [x, y, w, h],
                            1.0,
                            0.0,
                            0.0,
                            UiGrad::Vertical,
                            top_rgba,
                            bot_rgba,
                        );
                    }
                    if stroke.a > 0 {
                        frame.push_rect(
                            [x, y, w.max(1.5), 2.0],
                            1.0,
                            0.0,
                            0.0,
                            UiGrad::Solid,
                            cap_rgba,
                            cap_rgba,
                        );
                    }
                }
            }
            CanvasTarget::Cpu(surface) => {
                surface.draw_area_sparkline(
                    by(rect, k),
                    values,
                    max_val,
                    (2.0 * k, stroke),
                    fill_top,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a circular progress ring centered at `center` sweeping clockwise from 12 o'clock.
    pub fn progress_ring(
        &mut self,
        center: [f32; 2],
        radius: f32,
        thickness: f32,
        frac: f32,
        track: Color,
        fill: Color,
    ) {
        self.arc_ring(center, radius, thickness, frac, track, fill, fill);
    }

    /// Draws a smooth anti-aliased circular gauge sweeping clockwise from 12 o'clock with a color
    /// gradient from `fill_start` to `fill_end`.
    #[expect(
        clippy::too_many_arguments,
        reason = "public PS5 circular gauge signature takes track and dual gradient endpoints"
    )]
    pub fn arc_ring(
        &mut self,
        center: [f32; 2],
        radius: f32,
        thickness: f32,
        frac: f32,
        track: Color,
        fill_start: Color,
        fill_end: Color,
    ) {
        if radius <= 0.5 || thickness <= 0.0 {
            return;
        }
        let clip = self.current_clip();
        let k = self.dense;
        let clamped_frac = frac.clamp(0.0, 1.0);
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                // Smooth outer track ring in a single SDF stroke quad.
                if track.a > 0 {
                    let outer_r = radius + thickness * 0.5;
                    let c = rgba_bytes(track);
                    frame.push_rect(
                        [
                            center[0] - outer_r,
                            center[1] - outer_r,
                            outer_r * 2.0,
                            outer_r * 2.0,
                        ],
                        outer_r,
                        thickness,
                        0.0,
                        UiGrad::Solid,
                        c,
                        c,
                    );
                }

                // Dense overlapping rounded dots along the swept arc for smooth angular gradient.
                if clamped_frac > 0.0 && (fill_start.a > 0 || fill_end.a > 0) {
                    let segments: u32 = 64;
                    let filled =
                        ((clamped_frac * (segments as f32)).round() as u32).clamp(1, segments);
                    let dot_r = thickness * 0.5;
                    for idx in 0..filled {
                        let t = if filled <= 1 {
                            1.0
                        } else {
                            (idx as f32) / ((filled - 1) as f32)
                        };
                        let angle = (idx as f32) * std::f32::consts::TAU / (segments as f32)
                            - std::f32::consts::FRAC_PI_2;
                        let px = center[0] + angle.cos() * radius - dot_r;
                        let py = center[1] + angle.sin() * radius - dot_r;
                        let col = fill_start.lerp(fill_end, t);
                        if col.a > 0 {
                            let c = rgba_bytes(col);
                            frame.push_rect(
                                [px, py, thickness, thickness],
                                dot_r,
                                0.0,
                                0.0,
                                UiGrad::Solid,
                                c,
                                c,
                            );
                        }
                    }
                }
            }
            CanvasTarget::Cpu(surface) => {
                surface.arc_ring(
                    by(center, k),
                    radius * k,
                    thickness * k,
                    clamped_frac,
                    track,
                    fill_start,
                    fill_end,
                    clip.map(|clip| by(clip, k)),
                );
            }
            CanvasTarget::Inspect => {}
        }
    }

    /// Enters a named semantic layout region for spatial budget and occlusion inspection.
    pub fn begin_region(&mut self, kind: RegionKind, label: &str, rect: [f32; 4]) {
        self.inspect.begin_region(kind, label, rect);
    }

    /// Leaves the most recently entered semantic layout region.
    pub fn end_region(&mut self) {
        self.inspect.end_region();
    }

    /// Registers a scrollable viewport and its total content height so the runtime can clamp
    /// scroll bounds and route wheel/touch fling gestures cleanly.
    pub fn register_scroll_area(&mut self, id: &str, viewport: [f32; 4], content_height: f32) {
        self.inspect
            .record_scroll_area(id, viewport, content_height);
    }

    /// Tags an interactive or static element, returning its deterministic `@eN` reference handle.
    #[expect(
        clippy::too_many_arguments,
        reason = "public Canvas::tag_element API takes flat element metadata fields"
    )]
    pub fn tag_element(
        &mut self,
        id: &str,
        role: ElementRole,
        label: &str,
        rect: [f32; 4],
        focused: bool,
        interactive: bool,
        fg: Option<Color>,
        bg: Option<Color>,
    ) -> String {
        let clip = self.current_clip();
        self.inspect.tag_element_clipped(
            ElementSpec {
                id,
                role,
                label,
                rect,
                focused,
                interactive,
                fg,
                bg,
            },
            clip,
        )
    }

    /// Consumes this canvas and returns its GPU [`UiFrame`] if created with [`Canvas::new_gpu`].
    pub fn into_gpu_frame(self) -> Option<UiFrame> {
        match self.target {
            CanvasTarget::Gpu(frame) => Some(frame),
            CanvasTarget::Cpu(_) | CanvasTarget::Inspect => None,
        }
    }

    /// Consumes this canvas and returns its [`CpuSurface`] if created with [`Canvas::new_cpu`].
    pub fn into_cpu_surface(self) -> Option<CpuSurface> {
        match self.target {
            CanvasTarget::Cpu(surface) => Some(surface),
            CanvasTarget::Gpu(_) | CanvasTarget::Inspect => None,
        }
    }

    /// Consumes this canvas and returns the collected [`InspectTree`].
    pub fn into_inspect_tree(self) -> InspectTree {
        self.inspect.into_tree()
    }

    /// Consumes this canvas and returns both the rendered output (if any) and the [`InspectTree`].
    pub fn finish(self) -> (Option<UiFrame>, Option<CpuSurface>, InspectTree) {
        let tree = self.inspect.into_tree();
        match self.target {
            CanvasTarget::Gpu(frame) => (Some(frame), None, tree),
            CanvasTarget::Cpu(surface) => (None, Some(surface), tree),
            CanvasTarget::Inspect => (None, None, tree),
        }
    }
}

/// A place in points, in pixels.
fn by<const N: usize>(place: [f32; N], dense: f32) -> [f32; N] {
    place.map(|part| part * dense)
}

/// Computes aspect-preserving center-crop UV bounds `[u0, v0, u1, v1]` fitting a source image of
/// size `(src_w, src_h)` into destination size `(dst_w, dst_h)` without stretching.
fn cover_crop_uv(dst_w: f32, dst_h: f32, src_w: f32, src_h: f32) -> [f32; 4] {
    if dst_w <= 0.0 || dst_h <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let dst_aspect = dst_w / dst_h;
    let src_aspect = src_w / src_h;
    if src_aspect > dst_aspect {
        let keep_u = (dst_aspect / src_aspect).clamp(0.01, 1.0);
        let pad = (1.0 - keep_u) * 0.5;
        [pad, 0.0, 1.0 - pad, 1.0]
    } else if src_aspect < dst_aspect {
        let keep_v = (src_aspect / dst_aspect).clamp(0.01, 1.0);
        let pad = (1.0 - keep_v) * 0.5;
        [0.0, pad, 1.0, 1.0 - pad]
    } else {
        [0.0, 0.0, 1.0, 1.0]
    }
}

/// Converts a [`Color`] into a packed `[u8; 4]` RGBA tuple.
#[inline]
const fn rgba_bytes(color: Color) -> [u8; 4] {
    [color.r, color.g, color.b, color.a]
}

/// Intersects two `[x, y, w, h]` rectangles, returning a zero-area rectangle when disjoint.
fn intersect_rects(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Scales `color`'s alpha channel by `factor` in `[0.0, 1.0]`.
fn scale_alpha(color: Color, factor: f32) -> Color {
    let a = (f32::from(color.a) * factor.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8;
    color.with_alpha(a)
}

/// A shape as the software renderer fills it.
#[derive(Clone, Copy)]
struct Shape {
    /// The box it is in.
    rect: [f32; 4],
    /// How far its corners reach into the box.
    corner: f32,
    /// How wide the line along its edge is, where only that is drawn.
    ring: Option<f32>,
    /// Whether its color changes from left to right.
    across: bool,
}

impl Shape {
    /// A shape filled with a color that is the same all along a row.
    const fn of(rect: [f32; 4], corner: f32) -> Self {
        Self {
            rect,
            corner,
            ring: None,
            across: false,
        }
    }
}

/// How far a point is from the edge of a box with a gradient, whose square corners fill every
/// pixel they touch.
fn gradient_edge(rect: [f32; 4], corner: f32) -> impl Fn(f32, f32) -> f32 {
    move |x, y| {
        if corner > 0.5 {
            sdf_rounded_box(x, y, rect, corner)
        } else {
            f32::MIN
        }
    }
}

/// Signed distance from `(px, py)` to a rounded rectangle (`< 0` inside, `> 0` outside).
fn sdf_rounded_box(px: f32, py: f32, rect: [f32; 4], radius: f32) -> f32 {
    let hx = rect[2] * 0.5;
    let hy = rect[3] * 0.5;
    let cx = rect[0] + hx;
    let cy = rect[1] + hy;
    let qx = (px - cx).abs() - (hx - radius);
    let qy = (py - cy).abs() - (hy - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Signed distance from `(px, py)` to an octagonally chamfered rectangle (`< 0` inside).
fn sdf_chamfer_box(px: f32, py: f32, rect: [f32; 4], chamfer: f32) -> f32 {
    let hx = rect[2] * 0.5;
    let hy = rect[3] * 0.5;
    let cx = rect[0] + hx;
    let cy = rect[1] + hy;
    let dx = (px - cx).abs() - hx;
    let dy = (py - cy).abs() - hy;
    let box_d = dx.max(dy);
    let diag_d =
        ((px - cx).abs() + (py - cy).abs() - (hx + hy - chamfer)) * std::f32::consts::FRAC_1_SQRT_2;
    box_d.max(diag_d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::{UiCmd, UiTextureUpload};
    use crate::icons;
    use crate::input::ViewportPreset;

    /// A picture with something of its own under every shape.
    fn ground() -> CpuSurface {
        let mut out = CpuSurface::new(90, 70);
        for (at, cell) in out.pixels.iter_mut().enumerate() {
            *cell = (at / 4 % 90 / 9 * 28) as u8;
        }
        out
    }

    #[test]
    fn a_shape_filled_by_rows_is_the_one_its_formula_gives_point_by_point() {
        let ink = Color::rgba(200, 90, 30, 140);
        let boxes = [
            [4.0, 3.0, 80.0, 60.0],
            [10.3, 7.7, 41.4, 23.9],
            [-20.0, 30.5, 200.0, 11.0],
            [5.0, 5.0, 6.5, 50.0],
            [50.0, 40.0, 3.0, 2.0],
        ];
        for (rect, corner) in boxes
            .into_iter()
            .flat_map(|r| [0.8, 3.0, 9.5, 40.0].map(|c| (r, c)))
        {
            for clip in [None, Some([12.0, 9.0, 30.0, 40.0])] {
                for ring in [None, Some(1.0), Some(2.5)] {
                    for cut in [false, true] {
                        let mut quick = ground();
                        match (ring, cut) {
                            (None, false) => quick.rounded_rect(rect, corner, ink, clip),
                            (None, true) => quick.chamfer_rect(rect, corner, ink, clip),
                            (Some(w), false) => quick.outline(rect, corner, w, ink, clip),
                            (Some(w), true) => quick.chamfer_outline(rect, corner, w, ink, clip),
                        }
                        let mut plain = ground();
                        let r = corner.min(rect[2] * 0.5).min(rect[3] * 0.5);
                        let (x0, y0, x1, y1) = plain.clipped_bounds(rect, clip).unwrap_or_default();
                        for (x, y) in (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))) {
                            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                            let edge = if cut {
                                sdf_chamfer_box
                            } else {
                                sdf_rounded_box
                            };
                            let outer = edge(px, py, rect, r);
                            let edge = ring.map_or(outer, |ring| outer.max(-(outer + ring)));
                            let cover = (0.5 - edge).clamp(0.0, 1.0);
                            plain.blend_pixel_unchecked(x, y, scale_alpha(ink, cover));
                        }
                        let same = quick.pixels == plain.pixels;
                        assert!(
                            same,
                            "{rect:?} corner {corner} ring {ring:?} cut {cut} in {clip:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_canvas_emits_ps5_commands_and_incremental_glyph_atlas() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let mut canvas = Canvas::new_gpu(metrics);
        assert!(canvas.is_gpu());

        canvas.clear(Color::hex(0x0a0c10));
        canvas.radial_glow([100.0, 60.0], 80.0, Color::rgba(0, 229, 255, 64));
        canvas.shadow(
            [20.0, 20.0, 140.0, 48.0],
            10.0,
            14.0,
            4.0,
            Color::rgba(0, 0, 0, 160),
        );
        canvas.dot_grid(
            [0.0, 0.0, 300.0, 140.0],
            16.0,
            Color::rgba(255, 255, 255, 20),
        );
        canvas.focus_glow([20.0, 20.0, 140.0, 48.0], 10.0, 8.0, Color::hex(0x00e5ff));
        canvas.rounded_rect([20.0, 20.0, 140.0, 48.0], 10.0, Color::hex(0x161c26));
        canvas.outline([20.0, 20.0, 140.0, 48.0], 10.0, 1.5, Color::hex(0x00e5ff));
        canvas.hairline_h(30.0, 21.0, 120.0, Color::rgba(255, 255, 255, 40));
        canvas.circle([180.0, 44.0], 8.0, Color::hex(0x22e58b));
        canvas.icon(
            [28.0, 32.0, 24.0, 24.0],
            18.0,
            icons::ui::GAMEPAD,
            Color::WHITE,
        );
        canvas.prompt_glyph(
            [56.0, 32.0, 24.0, 24.0],
            18.0,
            icons::prompt::A,
            Color::WHITE,
        );
        canvas.text_face([84.0, 34.0], 14.0, Face::Bold, Color::WHITE, "OK");
        canvas.area_sparkline(
            [20.0, 84.0, 140.0, 32.0],
            &[10.0, 22.0, 16.0, 28.0],
            30.0,
            Color::hex(0x00e5ff),
            Color::rgba(0, 229, 255, 72),
        );
        canvas.arc_ring(
            [220.0, 60.0],
            20.0,
            4.0,
            0.75,
            Color::hex(0x222834),
            Color::hex(0x00e5ff),
            Color::hex(0x22e58b),
        );

        let frame = canvas.into_gpu_frame().expect("gpu frame");
        assert!(!frame.is_empty());
        assert!(frame.uploads.iter().all(|u| match u {
            UiTextureUpload::Full { id, .. } | UiTextureUpload::SubRect { id, .. } => {
                *id == BUILTIN_FONT_ATLAS_ID
            }
        }));
        assert!(
            frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::RadialGlow { .. }))
        );
        assert!(
            frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Shadow { .. }))
        );
        assert!(
            frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::DotGrid { .. }))
        );
        assert!(
            frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Glyph { .. }))
        );
    }

    #[test]
    fn cpu_canvas_skips_gpu_glows_and_rasterizes_antialiased_shapes_and_text() {
        let metrics = DisplayMetrics {
            width: 160,
            height: 100,
            scale: 1.0,
            insets: [0.0; 4],
            touch: false,
            dark_mode: true,
        };
        let mut canvas = Canvas::new_cpu(metrics);
        assert!(!canvas.is_gpu());

        canvas.clear(Color::BLACK);
        // GPU-only effects must be strict no-ops on CPU mode.
        canvas.shadow([10.0, 10.0, 40.0, 20.0], 4.0, 12.0, 4.0, Color::WHITE);
        canvas.radial_glow([30.0, 20.0], 25.0, Color::WHITE);
        canvas.focus_glow([10.0, 10.0, 40.0, 20.0], 4.0, 10.0, Color::WHITE);
        let surface_check = canvas.clone().into_cpu_surface().expect("cpu surface");
        assert_eq!(surface_check.pixel(12, 12), Some(Color::BLACK));

        canvas.chamfer_rect([10.0, 10.0, 60.0, 30.0], 6.0, Color::hex(0x161c26));
        canvas.grad_h(
            [10.0, 46.0, 60.0, 20.0],
            4.0,
            Color::rgb(255, 0, 0),
            Color::rgb(0, 0, 255),
        );
        canvas.text_face([16.0, 16.0], 16.0, Face::Bold, Color::WHITE, "HI");
        canvas.icon(
            [80.0, 12.0, 24.0, 24.0],
            18.0,
            icons::ui::PLAY,
            Color::WHITE,
        );
        canvas.arc_ring(
            [124.0, 56.0],
            16.0,
            4.0,
            0.5,
            Color::rgb(40, 40, 40),
            Color::rgb(0, 229, 255),
            Color::rgb(34, 229, 139),
        );

        let surface = canvas.into_cpu_surface().expect("cpu surface");
        assert_ne!(surface.pixel(40, 25), Some(Color::BLACK));
        assert_eq!(surface.pixel(10, 10), Some(Color::BLACK));
        let left_px = surface.pixel(14, 56).expect("left grad px");
        let right_px = surface.pixel(66, 56).expect("right grad px");
        assert!(left_px.r > left_px.b);
        assert!(right_px.b > right_px.r);

        // Verify the centered icon actually painted white/antialiased pixels inside [80..104, 12..36].
        let mut icon_lit = 0_u32;
        for y in 12..36 {
            for x in 80..104 {
                if let Some(px) = surface.pixel(x, y)
                    && px.r > 80
                {
                    icon_lit += 1;
                }
            }
        }
        assert!(icon_lit > 10, "expected antialiased icon pixels on CPU");
    }

    #[test]
    fn inspect_mode_ignores_shadows_glows_grids_and_outlines_for_contrast() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let mut canvas = Canvas::new_inspect(metrics);

        canvas.clear(Color::hex(0x0a0c10));
        // Paint dark card interior, then paint white glows/outlines/shadows/grids over the same
        // rect. None of those decorative passes may pollute the inferred card background!
        let card = [40.0, 40.0, 200.0, 60.0];
        canvas.rounded_rect(card, 12.0, Color::hex(0x161c26));
        canvas.shadow(card, 12.0, 16.0, 4.0, Color::WHITE);
        canvas.radial_glow([140.0, 70.0], 80.0, Color::WHITE);
        canvas.focus_glow(card, 12.0, 8.0, Color::WHITE);
        canvas.dot_grid(card, 12.0, Color::WHITE);
        canvas.outline(card, 12.0, 2.0, Color::WHITE);
        canvas.hairline_h(44.0, 41.0, 192.0, Color::WHITE);
        canvas.text_clipped(card, 14.0, Color::WHITE, TextAlign::Center, "Ready");
        canvas.tag_element(
            "card_ready",
            ElementRole::Card,
            "Ready",
            card,
            false,
            true,
            None,
            None,
        );

        let tree = canvas.into_inspect_tree();
        let el = tree.find_id("card_ready").expect("tagged card");
        assert_eq!(el.bg, Some(Color::hex(0x161c26)));
        assert!(tree.lints().is_empty(), "lints: {:?}", tree.lints());
    }

    #[test]
    fn text_clipping_and_measurement_are_deterministic() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let mut canvas = Canvas::new_inspect(metrics);
        let fit = canvas.text_clipped(
            [10.0, 10.0, 200.0, 24.0],
            14.0,
            Color::WHITE,
            TextAlign::Center,
            "Short",
        );
        assert!(!fit);

        let overflow = canvas.text_clipped(
            [10.0, 40.0, 24.0, 24.0],
            14.0,
            Color::WHITE,
            TextAlign::Left,
            "WayTooWideForTwentyFourPixels",
        );
        assert!(overflow);
    }
}
