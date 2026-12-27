/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What drawing with a graphics card is made of, whichever interface the system has for it.
//!
//! A window's picture is the stream's ([`VideoSource`]), the still picture over it, the interface,
//! and the bar at the top edge ([`PresentFrame`]). The interface's commands become instances of one
//! quad and as few draws of them as can be ([`lower_ui_frame`]). [`Presenter`] draws them, with
//! OpenGL, or with Metal on Apple's systems.

use std::mem::size_of;
use std::sync::Arc;

use selkies_client_core::chop::ChopMask;
use selkies_client_core::decode::color::{Colors, Depth, PlaneLayout};
use selkies_client_core::decode::{DecodedFrame, StillOverlayCompositor};
use selkies_ui::batch::{UiCmd, UiFrame, UiGrad, UiInstance, UiTextureId};
use selkies_ui::draw::CpuSurface;

use crate::chrome::RgbaImageRef;
use crate::front::CursorImage;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub use crate::gpu_gl::GlPresenter as Presenter;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use crate::gpu_metal::MetalPresenter as Presenter;

/// Expected byte size of one packed [`UiInstance`] (`5 x [f32; 4]`).
pub const UI_INSTANCE_BYTES: usize = 80;

const _: () = assert!(size_of::<UiInstance>() == UI_INSTANCE_BYTES);

/// Deep slate canvas clear color (`#0B0F19`) behind letterbox pillars and idle sessions.
pub(crate) const CANVAS_CLEAR_RGBA: [f32; 4] = [11.0 / 255.0, 15.0 / 255.0, 25.0 / 255.0, 1.0];

/// One coalesced instanced UI draw call sharing texture binding and logical scissor clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiDrawBatch {
    /// Starting index inside [`LoweredUiFrame::instances`].
    pub first_instance: usize,
    /// Number of contiguous [`UiInstance`] records issued by this draw call.
    pub count: usize,
    /// Bound texture handle, or `None` for untextured SDF and procedural primitives.
    pub tex_id: Option<UiTextureId>,
    /// Active top-left logical pixel scissor rectangle `[x, y, w, h]`, if any.
    pub clip: Option<[i32; 4]>,
}

/// Contiguous 80-byte [`UiInstance`] stream and coalesced [`UiDrawBatch`] list lowered from a
/// [`UiFrame`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoweredUiFrame {
    /// Packed 80-byte GPU instances uploaded to the instanced UI VBO.
    pub instances: Vec<UiInstance>,
    /// Coalesced draw batches split only on texture binding or scissor clip changes.
    pub batches: Vec<UiDrawBatch>,
}

impl LoweredUiFrame {
    /// Clears all lowered instances and draw batches while keeping allocated capacity.
    pub fn clear(&mut self) {
        self.instances.clear();
        self.batches.clear();
    }

    /// Returns `true` when zero draw batches were emitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }
}

/// Lowers `frame.commands` into contiguous 80-byte [`UiInstance`] records and coalesced
/// [`UiDrawBatch`] draw calls inside `out`.
///
/// Consecutive draw commands sharing the same `(tex_id, clip)` are merged into a single instanced
/// batch. Produces zero instances and zero batches when `frame.commands` is empty.
pub fn lower_ui_frame(frame: &UiFrame, out: &mut LoweredUiFrame) {
    out.clear();
    if frame.commands.is_empty() {
        return;
    }

    let mut clip_stack: Vec<[i32; 4]> = Vec::new();
    for &cmd in &frame.commands {
        match cmd {
            UiCmd::Clip { rect } => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "logical clip rectangles fit cleanly within i32 pixel coordinates"
                )]
                let snapped = [
                    rect[0].round() as i32,
                    rect[1].round() as i32,
                    rect[2].max(0.0).round() as i32,
                    rect[3].max(0.0).round() as i32,
                ];
                clip_stack.push(snapped);
            }
            UiCmd::Unclip => {
                clip_stack.pop();
            }
            UiCmd::Rect {
                rect,
                radius,
                stroke,
                chamfer,
                grad,
                c0,
                c1,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::rect(rect, radius, stroke, chamfer, grad, c0, c1),
                    None,
                    clip_stack.last().copied(),
                );
            }
            UiCmd::RadialGlow {
                center,
                radius,
                color,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::radial_glow(center, radius, color),
                    None,
                    clip_stack.last().copied(),
                );
            }
            UiCmd::Shadow {
                rect,
                radius,
                spread,
                offset_y,
                color,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::shadow(rect, radius, spread, offset_y, color),
                    None,
                    clip_stack.last().copied(),
                );
            }
            UiCmd::DotGrid {
                rect,
                spacing,
                color,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::dot_grid(rect, spacing, color),
                    None,
                    clip_stack.last().copied(),
                );
            }
            UiCmd::Image {
                rect,
                uv,
                radius,
                tint,
                tex_id,
                mask,
                fade,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::image(rect, uv, radius, tint, mask, fade),
                    Some(tex_id),
                    clip_stack.last().copied(),
                );
            }
            UiCmd::Glyph {
                rect,
                uv,
                tex_id,
                color,
            } => {
                push_lowered_instance(
                    out,
                    UiInstance::glyph(rect, uv, color),
                    Some(tex_id),
                    clip_stack.last().copied(),
                );
            }
        }
    }
}

/// Lowers a frame as [`lower_ui_frame`] does, over a quad of its clear color where that lets the
/// stream's picture through.
pub(crate) fn lower_over(frame: &UiFrame, logical_size: (u32, u32), out: &mut LoweredUiFrame) {
    lower_ui_frame(frame, out);
    if matches!(frame.clear[3], 0 | 255) {
        return;
    }
    let (width, height) = (logical_size.0 as f32, logical_size.1 as f32);
    let whole = [0.0, 0.0, width, height];
    let (grad, color) = (UiGrad::Solid, frame.clear);
    let scrim = UiInstance::rect(whole, 0.0, 0.0, 0.0, grad, color, color);
    out.instances.insert(0, scrim);
    for batch in &mut out.batches {
        batch.first_instance += 1;
    }
    out.batches.insert(
        0,
        UiDrawBatch {
            first_instance: 0,
            count: 1,
            tex_id: None,
            clip: None,
        },
    );
}

fn push_lowered_instance(
    out: &mut LoweredUiFrame,
    instance: UiInstance,
    tex_id: Option<UiTextureId>,
    clip: Option<[i32; 4]>,
) {
    let first_instance = out.instances.len();
    out.instances.push(instance);
    if let Some(last) = out.batches.last_mut()
        && last.tex_id == tex_id
        && last.clip == clip
    {
        last.count += 1;
        return;
    }
    out.batches.push(UiDrawBatch {
        first_instance,
        count: 1,
        tex_id,
        clip,
    });
}

/// Converts a top-left logical clip rectangle `[x, y, w, h]` into Y-flipped OpenGL physical
/// `glScissor(x, y, w, h)` coordinates clamped to `fb_size`.
#[must_use]
pub fn logical_clip_to_gl_scissor(
    clip: [i32; 4],
    logical_size: (u32, u32),
    fb_size: (u32, u32),
) -> [i32; 4] {
    let (fb_w, fb_h) = fb_size;
    if fb_w == 0 || fb_h == 0 {
        return [0, 0, 0, 0];
    }
    let scale_x = f64::from(fb_w) / f64::from(logical_size.0.max(1));
    let scale_y = f64::from(fb_h) / f64::from(logical_size.1.max(1));
    let fb_w_f = f64::from(fb_w);
    let fb_h_f = f64::from(fb_h);
    let fb_w_i = i32::try_from(fb_w).unwrap_or(i32::MAX);
    let fb_h_i = i32::try_from(fb_h).unwrap_or(i32::MAX);

    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped coordinates lie strictly within 0..=fb_w and 0..=fb_h"
    )]
    let sx = (f64::from(clip[0]) * scale_x).floor().clamp(0.0, fb_w_f) as i32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped coordinates lie strictly within 0..=fb_w and 0..=fb_h"
    )]
    let ex = (f64::from(clip[0].saturating_add(clip[2].max(0))) * scale_x)
        .ceil()
        .clamp(0.0, fb_w_f) as i32;
    let sw = (ex - sx).clamp(0, fb_w_i - sx);

    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped coordinates lie strictly within 0..=fb_w and 0..=fb_h"
    )]
    let top_phys = (f64::from(clip[1]) * scale_y).floor().clamp(0.0, fb_h_f) as i32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped coordinates lie strictly within 0..=fb_w and 0..=fb_h"
    )]
    let bottom_phys = (f64::from(clip[1].saturating_add(clip[3].max(0))) * scale_y)
        .ceil()
        .clamp(0.0, fb_h_f) as i32;
    let sy = (fb_h_i - bottom_phys).clamp(0, fb_h_i);
    let sh = (bottom_phys - top_phys).clamp(0, fb_h_i - sy);

    [sx, sy, sw, sh]
}

/// Returns `true` when `SELKIES_NO_GL` keeps the graphics card from drawing.
pub(crate) fn env_disables_gl() -> bool {
    std::env::var("SELKIES_NO_GL").ok().is_some_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// What `SELKIES_WAIT_FOR_SCREEN` says of drawing a window that nothing else keeps whole with the
/// screen's turns: never, or also where nothing reads the screen line by line.
pub(crate) fn waits_for_screen() -> Option<bool> {
    let said = std::env::var("SELKIES_WAIT_FOR_SCREEN").ok()?;
    match said.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Some(false),
        "1" | "true" | "yes" | "on" => Some(true),
        _ => None,
    }
}

/// Animated GPU zoom-in / zoom-out video card transform layered above the fading Session Hub.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoZoomState {
    /// Target video card rectangle `[x, y, w, h]` in logical UI coordinates.
    pub dst_rect_logical: [f32; 4],
    /// Corner rounding radius in logical pixels (`18.0 -> 0.0` on zoom-in, `0.0 -> 18.0` on zoom-out).
    pub corner_radius_logical: f32,
    /// Overall card opacity in `[0.0, 1.0]`.
    pub opacity: f32,
    /// Fullscreen darkening scrim opacity in `[0.0, 1.0]` rendered between the Hub and the card.
    pub scrim_alpha: f32,
    /// Subtle shell accent rim highlight color `[r, g, b, a]` in normalized `0.0..=1.0` RGBA.
    pub accent_rgba: [f32; 4],
}

impl VideoZoomState {
    /// Converts [`Self::dst_rect_logical`] into physical framebuffer pixel coordinates `[x, y, w, h]`.
    #[must_use]
    pub fn physical_rect(&self, logical_size: (u32, u32), fb_size: (u32, u32)) -> [f32; 4] {
        let (fb_w, fb_h) = fb_size;
        if fb_w == 0 || fb_h == 0 {
            return [0.0; 4];
        }
        let scale_x = f64::from(fb_w) / f64::from(logical_size.0.max(1));
        let scale_y = f64::from(fb_h) / f64::from(logical_size.1.max(1));
        let clean = |v: f32| if v.is_finite() { f64::from(v) } else { 0.0 };
        let x = (clean(self.dst_rect_logical[0]) * scale_x) as f32;
        let y = (clean(self.dst_rect_logical[1]) * scale_y) as f32;
        let w = (clean(self.dst_rect_logical[2]).max(0.0) * scale_x) as f32;
        let h = (clean(self.dst_rect_logical[3]).max(0.0) * scale_y) as f32;
        [x, y, w, h]
    }

    /// Converts [`Self::corner_radius_logical`] into physical pixels clamped to half the minimum
    /// physical card dimension.
    #[must_use]
    pub fn clamped_corner_radius_px(
        &self,
        logical_size: (u32, u32),
        fb_size: (u32, u32),
        phys_rect: [f32; 4],
    ) -> f32 {
        let scale_x = f64::from(fb_size.0) / f64::from(logical_size.0.max(1));
        let scale_y = f64::from(fb_size.1) / f64::from(logical_size.1.max(1));
        let scale = ((scale_x + scale_y) * 0.5) as f32;
        let raw_px = if self.corner_radius_logical.is_finite() {
            self.corner_radius_logical * scale.max(0.0)
        } else {
            0.0
        };
        let max_radius = phys_rect[2].max(0.0).min(phys_rect[3].max(0.0)) * 0.5;
        raw_px.clamp(0.0, max_radius)
    }

    /// Returns [`Self::opacity`] clamped safely into `[0.0, 1.0]`.
    #[must_use]
    pub fn clamped_opacity(&self) -> f32 {
        if self.opacity.is_finite() {
            self.opacity.clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    /// Returns [`Self::scrim_alpha`] clamped safely into `[0.0, 1.0]`.
    #[must_use]
    pub fn clamped_scrim_alpha(&self) -> f32 {
        if self.scrim_alpha.is_finite() {
            self.scrim_alpha.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Returns [`Self::accent_rgba`] with every channel clamped safely into `[0.0, 1.0]`.
    #[must_use]
    pub fn clamped_accent_rgba(&self) -> [f32; 4] {
        let clamp_ch = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        [
            clamp_ch(self.accent_rgba[0]),
            clamp_ch(self.accent_rgba[1]),
            clamp_ch(self.accent_rgba[2]),
            clamp_ch(self.accent_rgba[3]),
        ]
    }
}

/// The card a session zooms in and out in, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ZoomedCard {
    pub(crate) dst_rect: [f32; 4],
    pub(crate) corner_radius: f32,
    pub(crate) opacity: f32,
    pub(crate) accent: [f32; 4],
    pub(crate) border_width: f32,
}

impl VideoZoomState {
    /// The card in pixels, or nothing where it is too small or too faint to be seen.
    pub(crate) fn card(&self, logical_size: (u32, u32), fb_size: (u32, u32)) -> Option<ZoomedCard> {
        let dst_rect = self.physical_rect(logical_size, fb_size);
        let opacity = self.clamped_opacity();
        if dst_rect[2] < 1.0 || dst_rect[3] < 1.0 || opacity <= 0.001 {
            return None;
        }
        let corner_radius = self.clamped_corner_radius_px(logical_size, fb_size, dst_rect);
        let accent = self.clamped_accent_rgba();
        let scale = ((f64::from(fb_size.0) / f64::from(logical_size.0.max(1))
            + f64::from(fb_size.1) / f64::from(logical_size.1.max(1)))
            * 0.5) as f32;
        let most = dst_rect[2].min(dst_rect[3]) * 0.25;
        let border_width = if corner_radius > 0.25 && accent[3] > 0.001 {
            (1.5 * scale.max(1.0)).min(most)
        } else {
            0.0
        };
        Some(ZoomedCard {
            dst_rect,
            corner_radius,
            opacity,
            accent,
            border_width,
        })
    }
}

/// Computes normalized texture UV crop `[u0, v0, u1, v1]` that cover-fills a destination
/// rectangle of `(dst_w, dst_h)` without distorting a source image of `(src_w, src_h)`.
#[must_use]
pub fn compute_cover_uv(dst_w: f32, dst_h: f32, src_w: u32, src_h: u32) -> [f32; 4] {
    if !dst_w.is_finite()
        || !dst_h.is_finite()
        || dst_w <= 0.0
        || dst_h <= 0.0
        || src_w == 0
        || src_h == 0
    {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let dst_aspect = f64::from(dst_w) / f64::from(dst_h);
    let src_aspect = f64::from(src_w) / f64::from(src_h);
    if (src_aspect - dst_aspect).abs() < 1e-4 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    if src_aspect > dst_aspect {
        let visible_u = (dst_aspect / src_aspect).clamp(0.0, 1.0);
        let pad_u = ((1.0 - visible_u) * 0.5) as f32;
        [pad_u, 0.0, 1.0 - pad_u, 1.0]
    } else {
        let visible_v = (src_aspect / dst_aspect).clamp(0.0, 1.0);
        let pad_v = ((1.0 - visible_v) * 0.5) as f32;
        [0.0, pad_v, 1.0, 1.0 - pad_v]
    }
}

/// The picture of a session, or of one that was.
#[derive(Clone, Copy, Debug)]
pub enum VideoSource<'a> {
    /// The newest picture of the stream.
    Frame(&'a DecodedFrame),
    /// A small one the hub kept.
    Preview(RgbaImageRef<'a>),
}

/// The still picture over the session's.
#[derive(Clone, Copy, Debug)]
pub enum StillSource<'a> {
    /// As it is now, which goes to the graphics card where it changed.
    New(&'a Arc<StillOverlayCompositor>),
    /// The one that is on the graphics card.
    Kept,
}

/// The interface as the processor drew it.
#[derive(Clone, Copy, Debug)]
pub struct Sheet<'a> {
    pub interface: &'a CpuSurface,
    /// The session's pointer where this program draws it, and its place in points.
    pub pointer: Option<(&'a CursorImage, [f32; 4])>,
}

/// All inputs submitted to [`Presenter`] for one hardware-accelerated composition pass.
#[derive(Clone, Copy, Debug)]
pub struct PresentFrame<'a> {
    /// Physical framebuffer width in pixels.
    pub fb_width: u32,
    /// Physical framebuffer height in pixels.
    pub fb_height: u32,
    /// Logical UI viewport width in pixels.
    pub logical_width: u32,
    /// Logical UI viewport height in pixels.
    pub logical_height: u32,
    /// The session's picture, if there is one.
    pub video: Option<VideoSource<'a>>,
    /// Optional lossless PNG still-screen overlay compositor.
    pub still_overlay: Option<StillSource<'a>>,
    /// What the processor drew of the interface, for a window that it draws.
    pub sheet: Option<Sheet<'a>>,
    /// Optional GPU UI display list produced by `SelkiesUi::draw_gpu()`.
    pub ui_frame: Option<&'a UiFrame>,
    /// Optional straight-RGBA8 top-edge hover chrome bar drawn at physical `(0, 0)`.
    pub chrome_rgba: Option<RgbaImageRef<'a>>,
    /// Optional animated Hub-to-session zoom card state. When `Some`, the Hub UI renders behind a
    /// darkening scrim and the rounded-corner video quad renders on top.
    pub video_zoom: Option<VideoZoomState>,
    /// Optional Y-X banded chop mask for transparent click-through seamless mode. When `Some`,
    /// the framebuffer clears to transparent `[0, 0, 0, 0]` and only pixels inside the mask are
    /// composited from the video and still textures.
    pub chop_mask: Option<&'a ChopMask>,
    /// Optional vertical crop `[y_start, y_end)` in stream physical pixels shown inside this
    /// window when a host Wayland layer-shell bar strut renders the reserved bar strip separately.
    pub chop_crop_y: Option<(u32, u32)>,
}

/// Screen-space quad draw styling passed to a presenter's quads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QuadDrawStyle {
    pub(crate) uv_rect: [f32; 4],
    pub(crate) force_opaque: bool,
    pub(crate) corner_radius: f32,
    pub(crate) opacity: f32,
    pub(crate) border_color: [f32; 4],
    pub(crate) border_width: f32,
    pub(crate) solid_color: [f32; 4],
}

impl Default for QuadDrawStyle {
    fn default() -> Self {
        Self {
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            force_opaque: false,
            corner_radius: 0.0,
            opacity: 1.0,
            border_color: [0.0; 4],
            border_width: 0.0,
            solid_color: [0.0; 4],
        }
    }
}

/// What the shader takes a sample to: the factor to its full value, the black of brightness and
/// the middle of color, the factors to a brightness from 0 to 1 and a color from -1/2 to 1/2, and
/// what of the color goes into red, green twice, and blue.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Levels {
    pub(crate) scale: f32,
    pub(crate) black: [f32; 3],
    pub(crate) range: [f32; 2],
    pub(crate) mix: [f32; 4],
}

/// The levels of a layout and its colors.
pub(crate) fn levels(layout: PlaneLayout, colors: Colors) -> Levels {
    // What a texture reads as 1 is the largest value of its samples' type.
    let (most, scale) = match layout.depth {
        Depth::Eight => (255.0, 1.0),
        Depth::TenLow => (1023.0, 65_535.0 / 1023.0),
        Depth::TenHigh => (1023.0, 65_535.0 / 65_472.0),
    };
    let step = (most + 1.0) / 256.0;
    let middle = 128.0 * step / most;
    let (red, blue) = colors.weights();
    let green = 1.0 - red - blue;
    let (from_v, from_u) = (2.0 * (1.0 - red), 2.0 * (1.0 - blue));
    let mix = [
        from_v,
        -from_u * blue / green,
        -from_v * red / green,
        from_u,
    ];
    if colors.full_range {
        return Levels {
            scale,
            black: [0.0, middle, middle],
            range: [1.0, 1.0],
            mix,
        };
    }
    Levels {
        scale,
        black: [16.0 * step / most, middle, middle],
        range: [most / (219.0 * step), most / (224.0 * step)],
        mix,
    }
}

/// Whether an image has the bytes its size asks for.
pub(crate) fn has_rgba_bytes(img: RgbaImageRef<'_>) -> bool {
    let needed = (img.width as usize)
        .saturating_mul(img.height as usize)
        .saturating_mul(4);
    needed > 0 && img.pixels.len() >= needed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ui_frame_lowers_to_zero_instances_and_zero_batches() {
        let frame = UiFrame::new();
        assert!(frame.is_empty());

        let mut lowered = LoweredUiFrame::default();
        lower_ui_frame(&frame, &mut lowered);
        assert!(lowered.is_empty());
        assert!(lowered.instances.is_empty());
        assert!(lowered.batches.is_empty());
    }

    #[test]
    fn lower_ui_frame_coalesces_six_kinds_and_splits_on_clip_and_texture() {
        let mut frame = UiFrame::new();

        // Batch 0: four untextured unclipped primitives (glow, shadow, dot grid, gradient rect).
        frame.push_radial_glow([64.0, 64.0], 48.0, [0, 229, 255, 96]);
        frame.push_shadow([10.0, 10.0, 100.0, 40.0], 8.0, 12.0, 4.0, [0, 0, 0, 160]);
        frame.push_dot_grid([0.0, 0.0, 120.0, 80.0], 16.0, [255, 255, 255, 24]);
        frame.push_rect(
            [10.0, 10.0, 100.0, 40.0],
            8.0,
            0.0,
            0.0,
            UiGrad::SmoothVertical,
            [26, 51, 77, 255],
            [102, 128, 153, 255],
        );

        // Batch 1: outer clip + two glyphs on texture 1 coalesce into one draw call.
        frame.push_clip([12.0, 24.0, 200.0, 120.0]);
        frame.push_glyph(
            [20.0, 30.0, 8.0, 12.0],
            [0.0, 0.0, 0.1, 0.1],
            1,
            [255, 255, 255, 255],
        );
        frame.push_glyph(
            [30.0, 30.0, 8.0, 12.0],
            [0.1, 0.0, 0.2, 0.1],
            1,
            [255, 255, 255, 255],
        );

        // Batch 2: nested clip + RGBA8 image on texture 7.
        frame.push_clip([20.0, 40.0, 64.0, 64.0]);
        frame.push_image(
            [20.0, 40.0, 64.0, 64.0],
            [0.0, 0.0, 1.0, 1.0],
            6.0,
            [255, 255, 255, 255],
            7,
            false,
            [0.0, 0.0, 0.0, 0.25],
        );

        // Batch 3: pop nested clip restores outer clip; mask image on texture 1.
        frame.push_unclip();
        frame.push_image(
            [40.0, 30.0, 8.0, 12.0],
            [0.2, 0.0, 0.3, 0.1],
            0.0,
            [230, 230, 230, 255],
            1,
            true,
            [0.0; 4],
        );

        // Batch 4: pop outer clip -> unclipped chamfered outline rect.
        frame.push_unclip();
        frame.push_rect(
            [0.0, 0.0, 10.0, 10.0],
            0.0,
            1.5,
            4.0,
            UiGrad::Solid,
            [0, 255, 0, 255],
            [0, 255, 0, 255],
        );

        let mut lowered = LoweredUiFrame::default();
        lower_ui_frame(&frame, &mut lowered);

        assert_eq!(lowered.instances.len(), 9);
        assert_eq!(lowered.batches.len(), 5);

        assert_eq!(
            lowered.batches[0],
            UiDrawBatch {
                first_instance: 0,
                count: 4,
                tex_id: None,
                clip: None,
            }
        );
        assert_eq!(
            lowered.batches[1],
            UiDrawBatch {
                first_instance: 4,
                count: 2,
                tex_id: Some(1),
                clip: Some([12, 24, 200, 120]),
            }
        );
        assert_eq!(
            lowered.batches[2],
            UiDrawBatch {
                first_instance: 6,
                count: 1,
                tex_id: Some(7),
                clip: Some([20, 40, 64, 64]),
            }
        );
        assert_eq!(
            lowered.batches[3],
            UiDrawBatch {
                first_instance: 7,
                count: 1,
                tex_id: Some(1),
                clip: Some([12, 24, 200, 120]),
            }
        );
        assert_eq!(
            lowered.batches[4],
            UiDrawBatch {
                first_instance: 8,
                count: 1,
                tex_id: None,
                clip: None,
            }
        );

        // Verify all six shader kinds and 80-byte ABI attribute offsets.
        assert_eq!(lowered.instances[0].params[3], UiInstance::KIND_GLOW);
        assert_eq!(lowered.instances[1].params[3], UiInstance::KIND_SHADOW);
        assert_eq!(lowered.instances[2].params[3], UiInstance::KIND_DOT_GRID);
        assert_eq!(lowered.instances[3].params[3], UiInstance::KIND_RECT);
        assert_eq!(lowered.instances[3].uv[0], 3.0);
        assert_eq!(lowered.instances[4].params[3], UiInstance::KIND_GLYPH);
        assert_eq!(lowered.instances[6].params[3], UiInstance::KIND_IMAGE);
        assert_eq!(lowered.instances[6].params[0], 6.0);
        assert_eq!(lowered.instances[6].color1, [0.0, 0.0, 0.0, 0.25]);
        assert_eq!(lowered.instances[7].params[3], UiInstance::KIND_GLYPH);
        assert_eq!(lowered.instances[8].params[1], 1.5);
        assert_eq!(lowered.instances[8].params[2], 4.0);
    }

    #[test]
    fn logical_clip_converts_to_y_flipped_hidpi_gl_scissor() {
        // 1x scale: 1280x800 logical -> 1280x800 physical.
        assert_eq!(
            logical_clip_to_gl_scissor([10, 20, 100, 50], (1280, 800), (1280, 800)),
            [10, 730, 100, 50]
        );
        // 2x HiDPI scale: 1280x800 logical -> 2560x1600 physical.
        assert_eq!(
            logical_clip_to_gl_scissor([10, 20, 100, 50], (1280, 800), (2560, 1600)),
            [20, 1460, 200, 100]
        );
        // Out-of-bounds clip clamps safely to framebuffer bounds.
        assert_eq!(
            logical_clip_to_gl_scissor([-20, -10, 5000, 5000], (1280, 800), (1280, 800)),
            [0, 0, 1280, 800]
        );
    }

    #[test]
    fn video_zoom_state_converts_logical_rect_to_physical_pixels() {
        let zoom = VideoZoomState {
            dst_rect_logical: [100.0, 50.0, 320.0, 180.0],
            corner_radius_logical: 18.0,
            opacity: 0.9,
            scrim_alpha: 0.45,
            accent_rgba: [0.0, 0.9, 1.0, 0.7],
        };

        // 1x DPI preserves coordinates verbatim.
        assert_eq!(
            zoom.physical_rect((1280, 800), (1280, 800)),
            [100.0, 50.0, 320.0, 180.0]
        );
        // 2x HiDPI scales all four components cleanly.
        assert_eq!(
            zoom.physical_rect((1280, 800), (2560, 1600)),
            [200.0, 100.0, 640.0, 360.0]
        );
        // Zero framebuffer produces empty rect.
        assert_eq!(zoom.physical_rect((1280, 800), (0, 800)), [0.0; 4]);
    }

    #[test]
    fn video_zoom_state_clamps_corner_radius_opacity_scrim_and_accent() {
        let oversized = VideoZoomState {
            dst_rect_logical: [0.0, 0.0, 40.0, 20.0],
            corner_radius_logical: 50.0,
            opacity: 1.8,
            scrim_alpha: -0.25,
            accent_rgba: [2.0, -0.5, f32::NAN, 0.5],
        };
        let phys = oversized.physical_rect((1000, 500), (2000, 1000));
        assert_eq!(phys, [0.0, 0.0, 80.0, 40.0]);
        // Radius clamps to half of the shorter physical side (40 / 2 = 20).
        assert_eq!(
            oversized.clamped_corner_radius_px((1000, 500), (2000, 1000), phys),
            20.0
        );
        assert_eq!(oversized.clamped_opacity(), 1.0);
        assert_eq!(oversized.clamped_scrim_alpha(), 0.0);
        assert_eq!(oversized.clamped_accent_rgba(), [1.0, 0.0, 0.0, 0.5]);

        let non_finite = VideoZoomState {
            dst_rect_logical: [f32::NAN, f32::INFINITY, -10.0, 30.0],
            corner_radius_logical: f32::NAN,
            opacity: f32::NAN,
            scrim_alpha: f32::INFINITY,
            accent_rgba: [0.2, 0.4, 0.6, 0.8],
        };
        let deg_phys = non_finite.physical_rect((100, 100), (100, 100));
        assert_eq!(deg_phys, [0.0, 0.0, 0.0, 30.0]);
        assert_eq!(
            non_finite.clamped_corner_radius_px((100, 100), (100, 100), deg_phys),
            0.0
        );
        assert_eq!(non_finite.clamped_opacity(), 1.0);
        assert_eq!(non_finite.clamped_scrim_alpha(), 0.0);
    }

    #[test]
    fn compute_cover_uv_preserves_aspect_ratio_without_distortion() {
        // Identical aspect ratio uses full texture coordinates.
        assert_eq!(
            compute_cover_uv(320.0, 180.0, 1920, 1080),
            [0.0, 0.0, 1.0, 1.0]
        );

        // Wider 16:9 source in a 1:1 square destination crops horizontally.
        let wide = compute_cover_uv(200.0, 200.0, 1600, 900);
        assert!(wide[0] > 0.2 && wide[2] < 0.8);
        assert_eq!(wide[1], 0.0);
        assert_eq!(wide[3], 1.0);

        // Taller 4:3 source in a 16:9 destination crops vertically.
        let tall = compute_cover_uv(320.0, 180.0, 800, 600);
        assert_eq!(tall[0], 0.0);
        assert_eq!(tall[2], 1.0);
        assert!(tall[1] > 0.1 && tall[3] < 0.9);
    }
}

#[cfg(test)]
mod conversion {
    use super::*;

    /// What the shader makes of samples, as their texture reads them.
    fn shaded(layout: PlaneLayout, colors: Colors, yuv: [f32; 3]) -> [f32; 3] {
        let levels = levels(layout, colors);
        let sample = |at: usize| yuv[at] * levels.scale - levels.black[at];
        let y = sample(0) * levels.range[0];
        let (u, v) = (sample(1) * levels.range[1], sample(2) * levels.range[1]);
        let [red_v, green_u, green_v, blue_u] = levels.mix;
        [y + red_v * v, y + green_u * u + green_v * v, y + blue_u * u]
    }

    #[test]
    fn white_and_red_are_themselves_in_every_standard() {
        let colors = |full_range, bt601| Colors { full_range, bt601 };
        let reds = [
            (colors(false, false), 235.0, [62.6, 102.3, 240.0]),
            (colors(true, false), 255.0, [54.2, 98.8, 255.5]),
            (colors(false, true), 235.0, [81.5, 90.2, 240.0]),
            (colors(true, true), 255.0, [76.2, 85.0, 255.5]),
        ];
        for (depth, step, most) in [
            (Depth::Eight, 1.0, 255.0),
            (Depth::TenLow, 4.0, 65_535.0),
            (Depth::TenHigh, 256.0, 65_535.0),
        ] {
            let layout = PlaneLayout {
                depth,
                ..PlaneLayout::default()
            };
            for (colors, white, red) in reds {
                for (yuv, wanted) in [
                    ([white, 128.0, 128.0], [1.0, 1.0, 1.0]),
                    (red, [1.0, 0.0, 0.0]),
                ] {
                    let read = yuv.map(|sample: f32| sample * step / most);
                    let shown = shaded(layout, colors, read);
                    let near = |(is, wanted): (&f32, &f32)| (is - wanted).abs() < 0.015;
                    assert!(
                        shown.iter().zip(&wanted).all(near),
                        "{depth:?}, {colors:?}: {shown:?} for {wanted:?}"
                    );
                }
            }
        }
    }
}
