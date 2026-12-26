/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure-Rust GPU display-list ABI shared by WebGL 2, OpenGL, and Metal UI renderers.
//!
//! UI shells emit backend-independent [`UiFrame`] command streams containing clip state, rounded
//! or chamfered SDF rectangles with solid and gradient fills or strokes, analytic outer shadows,
//! radial ambient glows, technical dot grids, textured quads, antialiased glyph quads, and
//! incremental texture atlas updates. Renderers lower those commands into packed 80-byte
//! [`UiInstance`] records (`5 x [f32; 4]`) consumed by a single six-kind instanced shader across
//! native and WebAssembly builds. When a shell is idle and no clear or draw command is recorded,
//! [`UiFrame::is_empty`] returns `true` so the backend issues zero draw calls.

use serde::{Deserialize, Serialize};

/// Opaque texture handle referenced by [`UiCmd::Image`], [`UiCmd::Glyph`], and texture lifecycle
/// operations inside a [`UiFrame`].
pub type UiTextureId = u32;

/// Pixel format for GPU texture uploads.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTextureFormat {
    /// Four-channel straight 8-bit RGBA pixels.
    Rgba8,
    /// Single-channel 8-bit alpha coverage mask (used for glyph atlases).
    Alpha8,
}

/// Texture creation or sub-region upload scheduled alongside a [`UiFrame`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UiTextureUpload {
    /// Allocates or replaces the entire storage of texture `id`.
    Full {
        /// Destination texture handle.
        id: UiTextureId,
        /// Texture width in pixels.
        width: u32,
        /// Texture height in pixels.
        height: u32,
        /// Pixel storage format.
        format: UiTextureFormat,
        /// Tightly packed pixel bytes matching `width * height * bytes_per_pixel`.
        pixels: Vec<u8>,
    },
    /// Updates a rectangular region of an already allocated texture `id`.
    SubRect {
        /// Destination texture handle.
        id: UiTextureId,
        /// Left offset in pixels.
        x: u32,
        /// Top offset in pixels.
        y: u32,
        /// Sub-rectangle width in pixels.
        width: u32,
        /// Sub-rectangle height in pixels.
        height: u32,
        /// Pixel storage format.
        format: UiTextureFormat,
        /// Tightly packed pixel bytes for the sub-rectangle.
        pixels: Vec<u8>,
    },
}

/// Gradient evaluation mode packed into `uv[0]` for [`UiInstance::KIND_RECT`] primitives.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiGrad {
    /// Uniform fill or stroke color (`c0`).
    #[default]
    Solid = 0,
    /// Linear vertical gradient from top (`c0`) to bottom (`c1`).
    Vertical = 1,
    /// Linear horizontal gradient from left (`c0`) to right (`c1`).
    Horizontal = 2,
    /// Smoothstep vertical gradient from top (`c0`) to bottom (`c1`).
    SmoothVertical = 3,
    /// Smoothstep horizontal gradient from left (`c0`) to right (`c1`).
    SmoothHorizontal = 4,
}

/// Single drawing or scissor-state command recorded into a [`UiFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum UiCmd {
    /// Pushes a scissor clip rectangle `[x, y, w, h]` in logical pixels.
    Clip {
        /// Clip rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
    },
    /// Pops the most recent clip rectangle pushed by [`UiCmd::Clip`].
    Unclip,
    /// Draws a rounded or chamfered SDF rectangle with solid/gradient fill or outline stroke.
    Rect {
        /// Destination rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
        /// Corner radius in logical pixels when `chamfer <= 0.0`.
        radius: f32,
        /// Inner outline stroke thickness in logical pixels (`0.0` fills the interior).
        stroke: f32,
        /// 45-degree corner bevel size in logical pixels (`> 0.0` selects chamfered SDF).
        chamfer: f32,
        /// Gradient interpolation mode between `c0` and `c1`.
        grad: UiGrad,
        /// Primary straight-alpha RGBA8 color stop.
        c0: [u8; 4],
        /// Secondary straight-alpha RGBA8 color stop.
        c1: [u8; 4],
    },
    /// Draws a smooth radial ambient glow centered at `center`.
    RadialGlow {
        /// Glow center `[cx, cy]` in logical pixels.
        center: [f32; 2],
        /// Outer falloff radius in logical pixels.
        radius: f32,
        /// Peak straight-alpha RGBA8 glow color at the center.
        color: [u8; 4],
    },
    /// Draws an analytic rounded-rectangle drop shadow or outer focus halo.
    Shadow {
        /// Shadow-casting inner rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
        /// Corner radius of the casting rectangle in logical pixels.
        radius: f32,
        /// Blur falloff spread in logical pixels.
        spread: f32,
        /// Vertical shadow offset in logical pixels (`0.0` produces a symmetric focus halo).
        offset_y: f32,
        /// Straight-alpha RGBA8 shadow color.
        color: [u8; 4],
    },
    /// Draws an anti-aliased regular dot grid across `rect`.
    DotGrid {
        /// Covered rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
        /// Distance between adjacent dot centers in logical pixels.
        spacing: f32,
        /// Straight-alpha RGBA8 dot color.
        color: [u8; 4],
    },
    /// Draws a textured quad (`Rgba8` image or `Alpha8` mask) with optional corner rounding and
    /// edge fade.
    Image {
        /// Destination rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
        /// Normalized texture coordinates `[u0, v0, u1, v1]`.
        uv: [f32; 4],
        /// Corner radius in logical pixels.
        radius: f32,
        /// Multiplicative straight-alpha RGBA8 tint color.
        tint: [u8; 4],
        /// Source texture handle.
        tex_id: UiTextureId,
        /// When `true`, samples the single-channel alpha mask (`KIND_GLYPH`).
        mask: bool,
        /// Normalized edge-fade spans `[left, top, right, bottom]` in `0.0..=1.0`.
        fade: [f32; 4],
    },
    /// Draws a single antialiased alpha-masked glyph quad sampled from a font atlas texture.
    Glyph {
        /// Destination rectangle `[x, y, w, h]` in logical pixels.
        rect: [f32; 4],
        /// Normalized atlas coordinates `[u0, v0, u1, v1]`.
        uv: [f32; 4],
        /// Source font atlas texture handle.
        tex_id: UiTextureId,
        /// Foreground straight-alpha RGBA8 glyph color.
        color: [u8; 4],
    },
}

/// Complete display list and texture delta produced by a UI shell for one frame.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiFrame {
    /// Texture creations and sub-rectangle uploads to apply before drawing.
    pub uploads: Vec<UiTextureUpload>,
    /// Texture handles to destroy after the previous frame completes.
    pub releases: Vec<UiTextureId>,
    /// Ordered drawing and clip commands for this frame.
    pub commands: Vec<UiCmd>,
    /// Straight-alpha RGBA8 clear color (`clear[3] == 0` disables clearing).
    pub clear: [u8; 4],
    /// Monotonic GPU texture atlas epoch incremented across context restorations.
    pub epoch: u64,
}

impl UiFrame {
    /// Creates an empty display list that issues zero draw calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the frame to an idle state while retaining allocated vector capacity.
    pub fn clear_all(&mut self) {
        self.clear = [0; 4];
        self.commands.clear();
        self.uploads.clear();
        self.releases.clear();
    }

    /// Returns `true` when this frame requests neither a clear nor any draw commands.
    ///
    /// Renderers check this before binding pipelines so idle overlay frames cost zero draw calls.
    pub fn is_empty(&self) -> bool {
        self.clear[3] == 0 && self.commands.is_empty()
    }

    /// Returns `true` when the frame carries pending texture uploads or releases.
    pub fn has_texture_ops(&self) -> bool {
        !self.uploads.is_empty() || !self.releases.is_empty()
    }

    /// Appends a raw [`UiCmd`] to this frame.
    pub fn push(&mut self, cmd: UiCmd) {
        self.commands.push(cmd);
    }

    /// Records a [`UiCmd::Clip`] command.
    pub fn push_clip(&mut self, rect: [f32; 4]) {
        self.commands.push(UiCmd::Clip { rect });
    }

    /// Records a [`UiCmd::Unclip`] command.
    pub fn push_unclip(&mut self) {
        self.commands.push(UiCmd::Unclip);
    }

    /// Records a [`UiCmd::Rect`] command.
    #[expect(
        clippy::too_many_arguments,
        reason = "flat command builder matches UiCmd::Rect fields directly"
    )]
    pub fn push_rect(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        stroke: f32,
        chamfer: f32,
        grad: UiGrad,
        c0: [u8; 4],
        c1: [u8; 4],
    ) {
        self.commands.push(UiCmd::Rect {
            rect,
            radius,
            stroke,
            chamfer,
            grad,
            c0,
            c1,
        });
    }

    /// Records a [`UiCmd::RadialGlow`] command.
    pub fn push_radial_glow(&mut self, center: [f32; 2], radius: f32, color: [u8; 4]) {
        self.commands.push(UiCmd::RadialGlow {
            center,
            radius,
            color,
        });
    }

    /// Records a [`UiCmd::Shadow`] command.
    pub fn push_shadow(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        spread: f32,
        offset_y: f32,
        color: [u8; 4],
    ) {
        self.commands.push(UiCmd::Shadow {
            rect,
            radius,
            spread,
            offset_y,
            color,
        });
    }

    /// Records a [`UiCmd::DotGrid`] command.
    pub fn push_dot_grid(&mut self, rect: [f32; 4], spacing: f32, color: [u8; 4]) {
        self.commands.push(UiCmd::DotGrid {
            rect,
            spacing,
            color,
        });
    }

    /// Records a [`UiCmd::Image`] command.
    #[expect(
        clippy::too_many_arguments,
        reason = "flat command builder matches UiCmd::Image fields directly"
    )]
    pub fn push_image(
        &mut self,
        rect: [f32; 4],
        uv: [f32; 4],
        radius: f32,
        tint: [u8; 4],
        tex_id: UiTextureId,
        mask: bool,
        fade: [f32; 4],
    ) {
        self.commands.push(UiCmd::Image {
            rect,
            uv,
            radius,
            tint,
            tex_id,
            mask,
            fade,
        });
    }

    /// Records a [`UiCmd::Glyph`] command.
    pub fn push_glyph(
        &mut self,
        rect: [f32; 4],
        uv: [f32; 4],
        tex_id: UiTextureId,
        color: [u8; 4],
    ) {
        self.commands.push(UiCmd::Glyph {
            rect,
            uv,
            tex_id,
            color,
        });
    }

    /// Queues a texture upload to run before draw commands in this frame.
    pub fn upload_texture(&mut self, upload: UiTextureUpload) {
        self.uploads.push(upload);
    }

    /// Queues a texture handle for destruction.
    pub fn release_texture(&mut self, id: UiTextureId) {
        self.releases.push(id);
    }
}

/// Converts a straight-alpha RGBA8 byte array into normalized `[f32; 4]` floats in `0.0..=1.0`.
#[inline]
pub fn rgba_f32(rgba: [u8; 4]) -> [f32; 4] {
    [
        f32::from(rgba[0]) / 255.0,
        f32::from(rgba[1]) / 255.0,
        f32::from(rgba[2]) / 255.0,
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Packed 80-byte instanced GPU vertex record (`5 x [f32; 4]`) shared across WebGL 2, OpenGL, and
/// Metal UI shaders.
///
/// Each instance describes one quad in logical pixel space along with its auxiliary UV/geometry
/// vector, two RGBA color vectors, and four shader parameters whose last lane (`params[3]`)
/// selects one of the six shader kinds (`KIND_RECT` through `KIND_GLYPH`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiInstance {
    /// Destination quad `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
    /// Normalized texture coordinates `[u0, v0, u1, v1]`, gradient mode in `uv[0]` for rects, or
    /// inner shadow box `[cx, cy, hx, hy]` for shadows.
    pub uv: [f32; 4],
    /// Primary normalized RGBA color (`c0`, tint, glow, shadow, dot, or glyph ink).
    pub color0: [f32; 4],
    /// Secondary normalized RGBA color (`c1` for rect gradients, or `[l, t, r, b]` fade for
    /// images).
    pub color1: [f32; 4],
    /// Primitive parameters `[p0, p1, p2, kind]`.
    pub params: [f32; 4],
}

impl UiInstance {
    /// Shader kind code for a rounded or chamfered SDF rectangle (fill or stroke).
    pub const KIND_RECT: f32 = 0.0;
    /// Shader kind code for a radial ambient glow quad.
    pub const KIND_GLOW: f32 = 1.0;
    /// Shader kind code for an analytic rounded-box drop shadow or outer focus halo.
    pub const KIND_SHADOW: f32 = 2.0;
    /// Shader kind code for a procedural anti-aliased dot grid.
    pub const KIND_DOT_GRID: f32 = 3.0;
    /// Shader kind code for a rounded `Rgba8` textured quad with optional edge fade.
    pub const KIND_IMAGE: f32 = 4.0;
    /// Shader kind code for a single-channel `Alpha8` glyph or mask quad.
    pub const KIND_GLYPH: f32 = 5.0;

    /// Packs a rounded or chamfered SDF rectangle into an 80-byte GPU instance record.
    pub fn rect(
        rect: [f32; 4],
        radius: f32,
        stroke: f32,
        chamfer: f32,
        grad: UiGrad,
        c0: [u8; 4],
        c1: [u8; 4],
    ) -> Self {
        Self {
            rect,
            uv: [f32::from(grad as u8), 0.0, 0.0, 0.0],
            color0: rgba_f32(c0),
            color1: rgba_f32(c1),
            params: [radius, stroke, chamfer, Self::KIND_RECT],
        }
    }

    /// Packs a radial ambient glow into an 80-byte GPU instance record.
    pub fn radial_glow(center: [f32; 2], radius: f32, color: [u8; 4]) -> Self {
        let r = radius.max(0.0);
        Self {
            rect: [center[0] - r, center[1] - r, r * 2.0, r * 2.0],
            uv: [0.0; 4],
            color0: rgba_f32(color),
            color1: [0.0; 4],
            params: [r, 0.0, 0.0, Self::KIND_GLOW],
        }
    }

    /// Packs an analytic rounded-box drop shadow or focus glow into an 80-byte GPU instance record.
    pub fn shadow(rect: [f32; 4], radius: f32, spread: f32, offset_y: f32, color: [u8; 4]) -> Self {
        let s = spread.max(0.0);
        let pad = s * 1.35;
        let outer = [
            rect[0] - pad,
            rect[1] + offset_y - pad,
            rect[2] + pad * 2.0,
            rect[3] + pad * 2.0,
        ];
        let inner_hx = rect[2] * 0.5;
        let inner_hy = rect[3] * 0.5;
        let inner_cx = rect[0] + inner_hx;
        let inner_cy = rect[1] + offset_y + inner_hy;
        Self {
            rect: outer,
            uv: [inner_cx, inner_cy, inner_hx, inner_hy],
            color0: rgba_f32(color),
            color1: [0.0; 4],
            params: [radius, s, 0.0, Self::KIND_SHADOW],
        }
    }

    /// Packs a procedural dot grid into an 80-byte GPU instance record.
    pub fn dot_grid(rect: [f32; 4], spacing: f32, color: [u8; 4]) -> Self {
        Self {
            rect,
            uv: [0.0; 4],
            color0: rgba_f32(color),
            color1: [0.0; 4],
            params: [spacing, 0.0, 0.0, Self::KIND_DOT_GRID],
        }
    }

    /// Packs a textured quad into an 80-byte GPU instance record (`KIND_IMAGE` or `KIND_GLYPH`).
    pub fn image(
        rect: [f32; 4],
        uv: [f32; 4],
        radius: f32,
        tint: [u8; 4],
        mask: bool,
        fade: [f32; 4],
    ) -> Self {
        if mask {
            Self {
                rect,
                uv,
                color0: rgba_f32(tint),
                color1: [0.0; 4],
                params: [0.0, 0.0, 0.0, Self::KIND_GLYPH],
            }
        } else {
            Self {
                rect,
                uv,
                color0: rgba_f32(tint),
                color1: fade,
                params: [radius, 0.0, 0.0, Self::KIND_IMAGE],
            }
        }
    }

    /// Packs an antialiased alpha-masked glyph quad into an 80-byte GPU instance record.
    pub fn glyph(rect: [f32; 4], uv: [f32; 4], color: [u8; 4]) -> Self {
        Self {
            rect,
            uv,
            color0: rgba_f32(color),
            color1: [0.0; 4],
            params: [0.0, 0.0, 0.0, Self::KIND_GLYPH],
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, size_of};

    use super::*;

    #[test]
    fn ui_instance_layout_is_exactly_80_bytes() {
        assert_eq!(size_of::<UiInstance>(), 80);
        assert_eq!(align_of::<UiInstance>(), align_of::<f32>());
    }

    #[test]
    fn ui_frame_clear_restores_zero_draw_call_invariant() {
        let mut frame = UiFrame::new();
        assert!(frame.is_empty());
        assert!(!frame.has_texture_ops());

        frame.clear = [10, 12, 16, 255];
        frame.push_clip([0.0, 0.0, 400.0, 300.0]);
        frame.push_rect(
            [10.0, 20.0, 120.0, 40.0],
            6.0,
            1.0,
            0.0,
            UiGrad::Solid,
            [26, 51, 77, 255],
            [255, 255, 255, 51],
        );
        frame.push_unclip();
        frame.upload_texture(UiTextureUpload::Full {
            id: 1,
            width: 2,
            height: 2,
            format: UiTextureFormat::Alpha8,
            pixels: vec![0, 128, 255, 64],
        });
        frame.release_texture(9);

        assert!(!frame.is_empty());
        assert!(frame.has_texture_ops());
        assert_eq!(frame.commands.len(), 3);

        frame.clear_all();
        assert!(frame.is_empty());
        assert!(!frame.has_texture_ops());
        assert!(frame.commands.is_empty());
        assert!(frame.uploads.is_empty());
        assert!(frame.releases.is_empty());
    }

    #[test]
    fn all_six_shader_kinds_pack_exact_parameters() {
        let rect_inst = UiInstance::rect(
            [1.0, 2.0, 100.0, 50.0],
            8.0,
            1.5,
            6.0,
            UiGrad::SmoothVertical,
            [255, 0, 0, 255],
            [0, 0, 255, 255],
        );
        assert_eq!(rect_inst.uv[0], 3.0);
        assert_eq!(rect_inst.params, [8.0, 1.5, 6.0, UiInstance::KIND_RECT]);
        assert_eq!(rect_inst.color0, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(rect_inst.color1, [0.0, 0.0, 1.0, 1.0]);

        let glow_inst = UiInstance::radial_glow([100.0, 80.0], 40.0, [0, 255, 255, 128]);
        assert_eq!(glow_inst.rect, [60.0, 40.0, 80.0, 80.0]);
        assert_eq!(glow_inst.params, [40.0, 0.0, 0.0, UiInstance::KIND_GLOW]);

        let shadow_inst =
            UiInstance::shadow([20.0, 30.0, 100.0, 60.0], 10.0, 20.0, 4.0, [0, 0, 0, 180]);
        let pad = 20.0 * 1.35;
        assert_eq!(
            shadow_inst.rect,
            [20.0 - pad, 34.0 - pad, 100.0 + 2.0 * pad, 60.0 + 2.0 * pad]
        );
        assert_eq!(shadow_inst.uv, [70.0, 64.0, 50.0, 30.0]);
        assert_eq!(
            shadow_inst.params,
            [10.0, 20.0, 0.0, UiInstance::KIND_SHADOW]
        );

        let grid_inst = UiInstance::dot_grid([0.0, 0.0, 200.0, 100.0], 16.0, [255, 255, 255, 32]);
        assert_eq!(
            grid_inst.params,
            [16.0, 0.0, 0.0, UiInstance::KIND_DOT_GRID]
        );

        let img_inst = UiInstance::image(
            [0.0, 0.0, 32.0, 32.0],
            [0.0, 0.0, 1.0, 1.0],
            4.0,
            [255, 128, 128, 255],
            false,
            [0.0, 0.0, 0.0, 0.25],
        );
        assert_eq!(img_inst.params, [4.0, 0.0, 0.0, UiInstance::KIND_IMAGE]);
        assert_eq!(img_inst.color1, [0.0, 0.0, 0.0, 0.25]);

        let mask_inst = UiInstance::image(
            [0.0, 0.0, 16.0, 16.0],
            [0.1, 0.2, 0.3, 0.4],
            4.0,
            [255, 255, 255, 255],
            true,
            [0.0; 4],
        );
        assert_eq!(mask_inst.params, [0.0, 0.0, 0.0, UiInstance::KIND_GLYPH]);

        let glyph_inst = UiInstance::glyph(
            [10.0, 10.0, 8.0, 12.0],
            [0.25, 0.25, 0.5, 0.5],
            [255, 255, 255, 255],
        );
        assert_eq!(glyph_inst.params, [0.0, 0.0, 0.0, UiInstance::KIND_GLYPH]);
    }
}
