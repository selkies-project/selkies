/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Unified immediate-mode 2D drawing canvas targeting GPU display lists, CPU software surfaces,
//! and headless semantic inspection trees from one shell `draw()` pass.
//!
//! Shells draw with [`Canvas`] using logical pixels. In [`CanvasTarget::Gpu`] mode, primitives
//! lower into [`UiFrame`] commands (plus a lazy built-in `Alpha8` bitmap font atlas texture so
//! text renders identically with zero external font files). In [`CanvasTarget::Cpu`] mode,
//! primitives rasterize directly onto a straight-RGBA8 [`CpuSurface`] with rounded-box and
//! chamfered-box signed distance fields and an opaque span fast path. In [`CanvasTarget::Inspect`]
//! mode, zero pixel work runs while [`InspectCollector`] records regions, elements, clipping, and
//! interior fill colors.

use serde::{Deserialize, Serialize};

use crate::batch::{UiFrame, UiGrad, UiTextureFormat, UiTextureId, UiTextureUpload};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, ElementSpec, InspectCollector, InspectTree, RegionKind};
use crate::theme::Color;

/// Reserved texture handle for the built-in deterministic 5x7 ASCII bitmap glyph atlas.
pub const BUILTIN_FONT_ATLAS_ID: UiTextureId = 1;

/// Glyph cell pixel width inside the built-in 5x7 bitmap font (5 glyph columns).
const GLYPH_W: usize = 5;
/// Glyph cell pixel height inside the built-in 5x7 bitmap font (7 glyph rows).
const GLYPH_H: usize = 7;
/// Atlas cell width including 1 px padding on the right.
const ATLAS_CELL_W: u32 = 6;
/// Atlas cell height including 1 px padding on the bottom.
const ATLAS_CELL_H: u32 = 8;
/// Atlas grid columns (16 x 6 = 96 cells covering ASCII `0x20..=0x7E` plus fallback).
const ATLAS_COLS: u32 = 16;
/// Atlas grid rows.
const ATLAS_ROWS: u32 = 6;

/// Horizontal alignment used by [`Canvas::text_clipped`].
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
        if color.a == 0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let stride = (self.width as usize) * 4;
        if color.a == 255 {
            let rgba = [color.r, color.g, color.b, 255];
            for y in y0..y1 {
                let row_start = (y as usize) * stride + (x0 as usize) * 4;
                let row_end = (y as usize) * stride + (x1 as usize) * 4;
                let (chunks, _) = self.pixels[row_start..row_end].as_chunks_mut::<4>();
                for px in chunks {
                    *px = rgba;
                }
            }
        } else {
            for y in y0..y1 {
                for x in x0..x1 {
                    self.blend_pixel_unchecked(x, y, color);
                }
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
        if color.a == 0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let r = radius.min(rect[2] * 0.5).min(rect[3] * 0.5);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let d = sdf_rounded_box(px, py, rect, r);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let c = scale_alpha(color, cov);
                    self.blend_pixel_unchecked(x, y, c);
                }
            }
        }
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
        if color.a == 0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let c = chamfer.min(rect[2] * 0.5).min(rect[3] * 0.5);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let d = sdf_chamfer_box(px, py, rect, c);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let col = scale_alpha(color, cov);
                    self.blend_pixel_unchecked(x, y, col);
                }
            }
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
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let r = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let h = rect[3].max(1.0);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let t = ((py - rect[1]) / h).clamp(0.0, 1.0);
            let row_color = top.lerp(bottom, t);
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let cov = if r > 0.5 {
                    (0.5 - sdf_rounded_box(px, py, rect, r)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if cov > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(row_color, cov));
                }
            }
        }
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
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let r = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        let w = rect[2].max(1.0);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let t = ((px - rect[0]) / w).clamp(0.0, 1.0);
                let col = left.lerp(right, t);
                let cov = if r > 0.5 {
                    (0.5 - sdf_rounded_box(px, py, rect, r)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if cov > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(col, cov));
                }
            }
        }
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
        let Some((x0, y0, x1, y1)) = self.clipped_bounds(rect, clip) else {
            return;
        };
        let r = radius.max(0.0).min(rect[2] * 0.5).min(rect[3] * 0.5);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let outer_d = sdf_rounded_box(px, py, rect, r);
                let inner_d = -(outer_d + width);
                let ring_d = outer_d.max(inner_d);
                let cov = (0.5 - ring_d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel_unchecked(x, y, scale_alpha(color, cov));
                }
            }
        }
    }

    /// Rasterizes crisp scaled bitmap text at `pos = [x, y]` (top-left of first line).
    pub fn draw_text(
        &mut self,
        pos: [f32; 2],
        size: f32,
        color: Color,
        text: &str,
        clip: Option<[f32; 4]>,
    ) {
        if color.a == 0 || size <= 0.0 || text.is_empty() {
            return;
        }
        let scale_x = (size * 0.6) / ((GLYPH_W + 1) as f32);
        let scale_y = size / (GLYPH_H as f32);
        let advance = size * 0.6;
        let line_h = size * 1.25;

        let mut pen_x = pos[0];
        let mut pen_y = pos[1];

        for ch in text.chars() {
            if ch == '\n' {
                pen_x = pos[0];
                pen_y += line_h;
                continue;
            }
            let bitmap = glyph_bitmap(ch);
            for (row_idx, &row_bits) in bitmap.iter().enumerate() {
                if row_bits == 0 {
                    continue;
                }
                let py0 = pen_y + (row_idx as f32) * scale_y;
                let py1 = pen_y + ((row_idx + 1) as f32) * scale_y;
                for col_idx in 0..GLYPH_W {
                    if (row_bits & (1 << (GLYPH_W - 1 - col_idx))) != 0 {
                        let px0 = pen_x + (col_idx as f32) * scale_x;
                        let px1 = pen_x + ((col_idx + 1) as f32) * scale_x;
                        self.fill_rect(
                            [px0, py0, (px1 - px0).max(1.0), (py1 - py0).max(1.0)],
                            color,
                            clip,
                        );
                    }
                }
            }
            pen_x += advance;
        }
    }

    /// Rasterizes a thick line segment from `a` to `b` for telemetry sparklines.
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
        let (track, fill) = colors;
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
        let sweep = frac.clamp(0.0, 1.0) * std::f32::consts::TAU;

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
                // Angle clockwise from 12 o'clock in [0, TAU).
                let mut angle = dy.atan2(dx) + std::f32::consts::FRAC_PI_2;
                if angle < 0.0 {
                    angle += std::f32::consts::TAU;
                }
                let color = if sweep > 0.0 && angle <= sweep {
                    fill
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
    clip_stack: Vec<[f32; 4]>,
    inspect: InspectCollector,
    gpu_atlas_uploaded: bool,
}

impl Canvas {
    /// Creates a GPU display-list canvas sized to `metrics`.
    pub fn new_gpu(metrics: DisplayMetrics) -> Self {
        Self {
            target: CanvasTarget::Gpu(UiFrame::new()),
            metrics,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
            gpu_atlas_uploaded: false,
        }
    }

    /// Creates a CPU software rasterizer canvas sized to `metrics`.
    pub fn new_cpu(metrics: DisplayMetrics) -> Self {
        Self {
            target: CanvasTarget::Cpu(CpuSurface::new(metrics.width, metrics.height)),
            metrics,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
            gpu_atlas_uploaded: false,
        }
    }

    /// Creates a zero-rasterization headless inspection canvas sized to `metrics`.
    pub fn new_inspect(metrics: DisplayMetrics) -> Self {
        Self {
            target: CanvasTarget::Inspect,
            metrics,
            clip_stack: Vec::new(),
            inspect: InspectCollector::new(metrics),
            gpu_atlas_uploaded: false,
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
                frame.clear_color = Some(color.to_f32_array());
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
            frame.push_clip(effective[0], effective[1], effective[2], effective[3]);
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
        self.inspect.record_fill(rect, color);
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    0.0,
                    0.0,
                    UiGrad::Solid(color.to_f32_array()),
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => surface.fill_rect(rect, color, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a solid rounded rectangle.
    pub fn rounded_rect(&mut self, rect: [f32; 4], radius: f32, color: Color) {
        self.inspect.record_fill(rect, color);
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    0.0,
                    UiGrad::Solid(color.to_f32_array()),
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => surface.rounded_rect(rect, radius, color, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a rectangle with 45-degree chamfered corners (used by the Vector-01 technical shell).
    pub fn chamfer_rect(&mut self, rect: [f32; 4], chamfer: f32, color: Color) {
        self.inspect.record_fill(rect, color);
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    chamfer * 0.5,
                    0.0,
                    UiGrad::Solid(color.to_f32_array()),
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => surface.chamfer_rect(rect, chamfer, color, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a rounded rectangle with a vertical linear gradient from `top` to `bottom`.
    pub fn grad_v(&mut self, rect: [f32; 4], radius: f32, top: Color, bottom: Color) {
        self.inspect.record_fill(rect, top.lerp(bottom, 0.5));
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    0.0,
                    UiGrad::LinearV(top.to_f32_array(), bottom.to_f32_array()),
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => surface.grad_v(rect, radius, top, bottom, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a rounded rectangle with a horizontal linear gradient from `left` to `right`.
    pub fn grad_h(&mut self, rect: [f32; 4], radius: f32, left: Color, right: Color) {
        self.inspect.record_fill(rect, left.lerp(right, 0.5));
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    0.0,
                    UiGrad::LinearH(left.to_f32_array(), right.to_f32_array()),
                    [0.0; 4],
                );
            }
            CanvasTarget::Cpu(surface) => surface.grad_h(rect, radius, left, right, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws an inner rounded-rectangle border stroke.
    ///
    /// Returns immediately in [`CanvasTarget::Inspect`] mode and never records an interior fill so
    /// thin borders never pollute `LowContrast` interior surface sampling.
    pub fn outline(&mut self, rect: [f32; 4], radius: f32, width: f32, color: Color) {
        if matches!(self.target, CanvasTarget::Inspect) {
            return;
        }
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                frame.push_rect(
                    rect,
                    radius,
                    width,
                    UiGrad::Solid([0.0; 4]),
                    color.to_f32_array(),
                );
            }
            CanvasTarget::Cpu(surface) => surface.outline(rect, radius, width, color, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a soft outer glow halo behind `rect` on GPU surfaces only.
    ///
    /// This is a strict no-op on CPU software and inspection canvases so software mode avoids
    /// expensive blur/overdraw passes.
    pub fn glow_rect(&mut self, rect: [f32; 4], radius: f32, color: Color) {
        if !self.is_gpu() || color.a == 0 {
            return;
        }
        if let CanvasTarget::Gpu(frame) = &mut self.target {
            for (spread, factor) in [(8.0_f32, 0.16_f32), (4.0, 0.28), (1.5, 0.45)] {
                let halo_rect = [
                    rect[0] - spread,
                    rect[1] - spread,
                    rect[2] + spread * 2.0,
                    rect[3] + spread * 2.0,
                ];
                let halo_color = scale_alpha(color, factor).to_f32_array();
                frame.push_rect(
                    halo_rect,
                    radius + spread,
                    0.0,
                    UiGrad::Solid(halo_color),
                    [0.0; 4],
                );
            }
        }
    }

    /// Measures the bounding box `(width, height)` in logical pixels for `text` at `size`.
    pub fn measure_text(&self, size: f32, text: &str) -> (f32, f32) {
        measure_text_metrics(size, text)
    }

    /// Draws `text` starting at `pos = [x, y]` without clipping.
    pub fn text(&mut self, pos: [f32; 2], size: f32, color: Color, text: &str) {
        let (w, h) = measure_text_metrics(size, text);
        self.inspect
            .record_text([pos[0], pos[1], w, h], color, false);
        self.draw_text_raw(pos, size, color, text);
    }

    /// Draws `text` clipped and horizontally aligned inside `rect`, returning `true` when `text`
    /// overflowed `rect` and recording that overflow in the inspection tree.
    pub fn text_clipped(
        &mut self,
        rect: [f32; 4],
        size: f32,
        color: Color,
        align: TextAlign,
        text: &str,
    ) -> bool {
        let (tw, th) = measure_text_metrics(size, text);
        let clipped = tw > rect[2] + 0.5 || th > rect[3] + 0.5;
        let x = match align {
            TextAlign::Left => rect[0],
            TextAlign::Center => rect[0] + ((rect[2] - tw) * 0.5).max(0.0),
            TextAlign::Right => rect[0] + (rect[2] - tw).max(0.0),
        };
        let y = rect[1] + ((rect[3] - th) * 0.5).max(0.0);

        self.inspect.record_text(rect, color, clipped);
        self.push_clip(rect);
        self.draw_text_raw([x, y], size, color, text);
        self.pop_clip();
        clipped
    }

    /// Emits glyphs to the active GPU or CPU backend without mutating inspector records.
    fn draw_text_raw(&mut self, pos: [f32; 2], size: f32, color: Color, text: &str) {
        if color.a == 0 || size <= 0.0 || text.is_empty() {
            return;
        }
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                if !self.gpu_atlas_uploaded {
                    frame.upload_texture(build_builtin_font_atlas());
                    self.gpu_atlas_uploaded = true;
                }
                let advance = size * 0.6;
                let glyph_w = advance * (GLYPH_W as f32 / (GLYPH_W + 1) as f32);
                let line_h = size * 1.25;
                let atlas_w = (ATLAS_COLS * ATLAS_CELL_W) as f32;
                let atlas_h = (ATLAS_ROWS * ATLAS_CELL_H) as f32;
                let rgba = color.to_f32_array();

                let mut pen_x = pos[0];
                let mut pen_y = pos[1];
                for ch in text.chars() {
                    if ch == '\n' {
                        pen_x = pos[0];
                        pen_y += line_h;
                        continue;
                    }
                    if ch != ' ' {
                        let idx = glyph_atlas_index(ch);
                        let col = idx % ATLAS_COLS;
                        let row = idx / ATLAS_COLS;
                        let u0 = ((col * ATLAS_CELL_W) as f32) / atlas_w;
                        let v0 = ((row * ATLAS_CELL_H) as f32) / atlas_h;
                        let u1 = ((col * ATLAS_CELL_W + GLYPH_W as u32) as f32) / atlas_w;
                        let v1 = ((row * ATLAS_CELL_H + GLYPH_H as u32) as f32) / atlas_h;
                        frame.push_glyph(
                            [pen_x, pen_y, glyph_w, size],
                            [u0, v0, u1, v1],
                            BUILTIN_FONT_ATLAS_ID,
                            rgba,
                        );
                    }
                    pen_x += advance;
                }
            }
            CanvasTarget::Cpu(surface) => surface.draw_text(pos, size, color, text, clip),
            CanvasTarget::Inspect => {}
        }
    }

    /// Draws a live telemetry sparkline across `rect` normalized against `max_val`.
    pub fn sparkline(&mut self, rect: [f32; 4], values: &[f32], max_val: f32, color: Color) {
        if values.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 || max_val <= 0.0 {
            return;
        }
        let clip = self.current_clip();
        let count = values.len();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let bar_w = (rect[2] / (count as f32)).max(1.0);
                let fill_col = scale_alpha(color, 0.35).to_f32_array();
                let cap_col = color.to_f32_array();
                for (idx, &v) in values.iter().enumerate() {
                    let norm = (v / max_val).clamp(0.0, 1.0);
                    let h = (norm * rect[3]).max(1.0);
                    let x = rect[0] + (idx as f32) * bar_w;
                    let y = rect[1] + rect[3] - h;
                    let w = (bar_w - 1.0).max(1.0);
                    frame.push_rect([x, y, w, h], 1.0, 0.0, UiGrad::Solid(fill_col), [0.0; 4]);
                    frame.push_rect([x, y, w, 2.0], 0.0, 0.0, UiGrad::Solid(cap_col), [0.0; 4]);
                }
            }
            CanvasTarget::Cpu(surface) => {
                if count == 1 {
                    let norm = (values[0] / max_val).clamp(0.0, 1.0);
                    let y = rect[1] + rect[3] * (1.0 - norm);
                    surface.draw_line([rect[0], y], [rect[0] + rect[2], y], 2.0, color, clip);
                    return;
                }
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
                    surface.draw_line(prev, cur, 2.0, color, clip);
                    prev = cur;
                }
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
        if radius <= 0.5 || thickness <= 0.0 {
            return;
        }
        let clip = self.current_clip();
        match &mut self.target {
            CanvasTarget::Gpu(frame) => {
                let segments: u32 = 32;
                let filled =
                    ((frac.clamp(0.0, 1.0) * (segments as f32)).round() as u32).min(segments);
                let dot_r = thickness * 0.5;
                for idx in 0..segments {
                    let angle = (idx as f32) * std::f32::consts::TAU / (segments as f32)
                        - std::f32::consts::FRAC_PI_2;
                    let px = center[0] + angle.cos() * radius - dot_r;
                    let py = center[1] + angle.sin() * radius - dot_r;
                    let col = if idx < filled { fill } else { track };
                    if col.a > 0 {
                        frame.push_rect(
                            [px, py, thickness, thickness],
                            dot_r,
                            0.0,
                            UiGrad::Solid(col.to_f32_array()),
                            [0.0; 4],
                        );
                    }
                }
            }
            CanvasTarget::Cpu(surface) => {
                surface.progress_ring(center, radius, thickness, frac, (track, fill), clip);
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
        self.inspect.tag_element(ElementSpec {
            id,
            role,
            label,
            rect,
            focused,
            interactive,
            fg,
            bg,
        })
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

/// Deterministic text measurement shared by layout math and [`Canvas::measure_text`].
pub fn measure_text_metrics(size: f32, text: &str) -> (f32, f32) {
    if size <= 0.0 || text.is_empty() {
        return (0.0, 0.0);
    }
    let advance = size * 0.6;
    let mut max_chars = 0_usize;
    let mut lines = 0_usize;
    for line in text.split('\n') {
        lines += 1;
        max_chars = max_chars.max(line.chars().count());
    }
    let width = (max_chars as f32) * advance;
    let height = if lines <= 1 {
        size
    } else {
        size + ((lines - 1) as f32) * size * 1.25
    };
    (width, height)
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

/// Maps any character into the 96-cell built-in font atlas (`0..95` ASCII, `95` fallback box).
fn glyph_atlas_index(ch: char) -> u32 {
    let code = u32::from(ch);
    if (0x20..=0x7e).contains(&code) {
        code - 0x20
    } else {
        95
    }
}

/// Builds the full `Alpha8` texture upload for the deterministic 5x7 ASCII bitmap font atlas.
fn build_builtin_font_atlas() -> UiTextureUpload {
    let width = ATLAS_COLS * ATLAS_CELL_W;
    let height = ATLAS_ROWS * ATLAS_CELL_H;
    let mut pixels = vec![0_u8; (width as usize) * (height as usize)];

    for idx in 0_u32..96 {
        let ch = if idx < 95 {
            char::from_u32(0x20 + idx).unwrap_or('?')
        } else {
            '\u{FFFD}'
        };
        let bitmap = glyph_bitmap(ch);
        let col = idx % ATLAS_COLS;
        let row = idx / ATLAS_COLS;
        let ox = col * ATLAS_CELL_W;
        let oy = row * ATLAS_CELL_H;

        for (ry, &bits) in bitmap.iter().enumerate() {
            for cx in 0..GLYPH_W {
                if (bits & (1 << (GLYPH_W - 1 - cx))) != 0 {
                    let px = (ox as usize) + cx;
                    let py = (oy as usize) + ry;
                    pixels[py * (width as usize) + px] = 255;
                }
            }
        }
    }

    UiTextureUpload::Full {
        id: BUILTIN_FONT_ATLAS_ID,
        width,
        height,
        format: UiTextureFormat::Alpha8,
        pixels,
    }
}

/// Returns the 7-row, 5-bit-wide bitmap pattern for `ch` (ASCII `0x20..=0x7E` plus fallback).
fn glyph_bitmap(ch: char) -> [u8; GLYPH_H] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0a, 0x0a, 0x0a, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0a, 0x0a, 0x1f, 0x0a, 0x1f, 0x0a, 0x0a],
        '$' => [0x04, 0x0f, 0x14, 0x0e, 0x05, 0x1e, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x0c, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0d],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0e, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1f, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        ':' => [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
        ';' => [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1f, 0x00, 0x1f, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0e, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        '@' => [0x0e, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0e],
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        '[' => [0x0e, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0e],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0e, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0e],
        '^' => [0x04, 0x0a, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f],
        '`' => [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0e, 0x01, 0x0f, 0x11, 0x0f],
        'b' => [0x10, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x1e],
        'c' => [0x00, 0x00, 0x0e, 0x10, 0x10, 0x11, 0x0e],
        'd' => [0x01, 0x01, 0x0f, 0x11, 0x11, 0x11, 0x0f],
        'e' => [0x00, 0x00, 0x0e, 0x11, 0x1f, 0x10, 0x0e],
        'f' => [0x06, 0x09, 0x08, 0x1c, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0f, 0x11, 0x11, 0x0f, 0x01, 0x0e],
        'h' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0c, 0x04, 0x04, 0x04, 0x0e],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0c],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0c, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'm' => [0x00, 0x00, 0x1a, 0x15, 0x15, 0x15, 0x15],
        'n' => [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0e, 0x11, 0x11, 0x11, 0x0e],
        'p' => [0x00, 0x00, 0x1e, 0x11, 0x1e, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0f, 0x11, 0x0f, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0f, 0x10, 0x0e, 0x01, 0x1e],
        't' => [0x08, 0x08, 0x1c, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0d],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0a],
        'x' => [0x00, 0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0f, 0x01, 0x0e],
        'z' => [0x00, 0x00, 0x1f, 0x02, 0x04, 0x08, 0x1f],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x08, 0x15, 0x02, 0x00, 0x00, 0x00],
        // Non-ASCII fallback outline box.
        _ => [0x1f, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1f],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::UiCmd;
    use crate::input::ViewportPreset;

    #[test]
    fn gpu_canvas_emits_commands_glow_and_lazy_glyph_atlas() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let mut canvas = Canvas::new_gpu(metrics);
        assert!(canvas.is_gpu());

        canvas.clear(Color::hex(0x0a0c10));
        canvas.glow_rect([20.0, 20.0, 120.0, 44.0], 8.0, Color::hex(0x00e5ff));
        canvas.rounded_rect([20.0, 20.0, 120.0, 44.0], 8.0, Color::hex(0x161c26));
        canvas.outline([20.0, 20.0, 120.0, 44.0], 8.0, 1.5, Color::hex(0x00e5ff));
        canvas.text([32.0, 34.0], 14.0, Color::WHITE, "OK");
        canvas.sparkline(
            [20.0, 80.0, 120.0, 30.0],
            &[10.0, 20.0, 15.0],
            30.0,
            Color::hex(0x00e5ff),
        );
        canvas.progress_ring(
            [200.0, 60.0],
            20.0,
            4.0,
            0.75,
            Color::hex(0x222834),
            Color::hex(0x00e5ff),
        );

        let frame = canvas.into_gpu_frame().expect("gpu frame");
        assert!(!frame.is_empty());
        assert_eq!(
            frame.uploads.len(),
            1,
            "font atlas should upload once lazily"
        );
        assert!(frame.cmds.iter().any(|c| matches!(c, UiCmd::Glyph { .. })));
    }

    #[test]
    fn cpu_canvas_skips_glow_and_rasterizes_shapes_and_text() {
        let metrics = DisplayMetrics {
            width: 120,
            height: 80,
            scale: 1.0,
            insets: [0.0; 4],
            touch: false,
            dark_mode: true,
        };
        let mut canvas = Canvas::new_cpu(metrics);
        assert!(!canvas.is_gpu());

        canvas.clear(Color::BLACK);
        // Glow must be a complete no-op on CPU mode.
        canvas.glow_rect([10.0, 10.0, 40.0, 20.0], 4.0, Color::WHITE);
        let surface_check = canvas.clone().into_cpu_surface().expect("cpu surface");
        assert_eq!(surface_check.pixel(12, 12), Some(Color::BLACK));

        canvas.chamfer_rect([10.0, 10.0, 60.0, 30.0], 6.0, Color::hex(0x161c26));
        canvas.grad_h(
            [10.0, 46.0, 60.0, 20.0],
            4.0,
            Color::rgb(255, 0, 0),
            Color::rgb(0, 0, 255),
        );
        canvas.text([18.0, 18.0], 14.0, Color::WHITE, "HI");
        canvas.progress_ring(
            [95.0, 40.0],
            14.0,
            4.0,
            0.5,
            Color::rgb(40, 40, 40),
            Color::rgb(0, 229, 255),
        );

        let surface = canvas.into_cpu_surface().expect("cpu surface");
        // Center of chamfer rect is painted.
        assert_ne!(surface.pixel(40, 25), Some(Color::BLACK));
        // Chamfered top-left corner pixel is cut off (remains black).
        assert_eq!(surface.pixel(10, 10), Some(Color::BLACK));
        // Horizontal gradient transitions from reddish left to bluish right.
        let left_px = surface.pixel(14, 56).expect("left grad px");
        let right_px = surface.pixel(66, 56).expect("right grad px");
        assert!(left_px.r > left_px.b);
        assert!(right_px.b > right_px.r);
    }

    #[test]
    fn text_clipping_and_measurement_are_deterministic() {
        let (w, h) = measure_text_metrics(14.0, "Selkies");
        assert!(w > 50.0);
        assert_eq!(h, 14.0);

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
