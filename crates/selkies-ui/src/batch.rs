/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure-Rust GPU display-list ABI shared by WebGL 2, OpenGL, and Metal UI renderers.
//!
//! UI shells emit backend-independent [`UiFrame`] command streams containing clip state, rounded
//! rectangles with gradients and borders, textured quads, glyph runs, and texture atlas updates.
//! Renderers lower those commands into packed 80-byte [`UiInstance`] records consumed by a single
//! instanced shader across native and WebAssembly builds. When a shell is idle and no clear or
//! draw command is recorded, [`UiFrame::is_empty`] returns `true` so the backend issues zero draw
//! calls.

use serde::{Deserialize, Serialize};

/// Opaque texture handle referenced by [`UiCmd::Image`], [`UiCmd::Glyph`], and texture lifecycle
/// operations inside a [`UiFrame`].
pub type UiTextureId = u32;

/// Pixel format for GPU texture uploads.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTextureFormat {
    /// Four-channel premultiplied 8-bit RGBA pixels.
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

/// Fill paint style for [`UiCmd::Rect`] primitives.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum UiGrad {
    /// Uniform RGBA fill color.
    Solid([f32; 4]),
    /// Linear vertical gradient from top color to bottom color.
    LinearV([f32; 4], [f32; 4]),
    /// Linear horizontal gradient from left color to right color.
    LinearH([f32; 4], [f32; 4]),
    /// Smoothstep vertical gradient from top color to bottom color.
    SmoothV([f32; 4], [f32; 4]),
    /// Smoothstep horizontal gradient from left color to right color.
    SmoothH([f32; 4], [f32; 4]),
}

impl UiGrad {
    /// Returns the shader primitive kind tag for this gradient mode.
    pub const fn kind_code(self) -> f32 {
        match self {
            UiGrad::Solid(_) => UiInstance::KIND_RECT_SOLID,
            UiGrad::LinearV(_, _) => UiInstance::KIND_RECT_LINEAR_V,
            UiGrad::LinearH(_, _) => UiInstance::KIND_RECT_LINEAR_H,
            UiGrad::SmoothV(_, _) => UiInstance::KIND_RECT_SMOOTH_V,
            UiGrad::SmoothH(_, _) => UiInstance::KIND_RECT_SMOOTH_H,
        }
    }

    /// Returns the start and end RGBA color stops for shader packing.
    pub const fn colors(self) -> ([f32; 4], [f32; 4]) {
        match self {
            UiGrad::Solid(color) => (color, color),
            UiGrad::LinearV(a, b)
            | UiGrad::LinearH(a, b)
            | UiGrad::SmoothV(a, b)
            | UiGrad::SmoothH(a, b) => (a, b),
        }
    }
}

/// Single drawing or scissor-state command recorded into a [`UiFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum UiCmd {
    /// Pushes a scissor clip rectangle in logical pixels.
    Clip {
        /// Left edge in logical pixels.
        x: f32,
        /// Top edge in logical pixels.
        y: f32,
        /// Width in logical pixels.
        w: f32,
        /// Height in logical pixels.
        h: f32,
    },
    /// Pops the most recent clip rectangle pushed by [`UiCmd::Clip`].
    Unclip,
    /// Draws a rounded rectangle with an optional border and gradient fill.
    Rect {
        /// Left edge in logical pixels.
        x: f32,
        /// Top edge in logical pixels.
        y: f32,
        /// Width in logical pixels.
        w: f32,
        /// Height in logical pixels.
        h: f32,
        /// Corner radius in logical pixels.
        radius: f32,
        /// Inner border thickness in logical pixels (`0.0` disables the border).
        border_width: f32,
        /// Interior fill color or gradient.
        fill: UiGrad,
        /// Border RGBA color when `border_width > 0.0`.
        border_color: [f32; 4],
    },
    /// Draws a textured quad (RGBA image or icon) with optional rounded corners and tint.
    Image {
        /// Left edge in logical pixels.
        x: f32,
        /// Top edge in logical pixels.
        y: f32,
        /// Width in logical pixels.
        w: f32,
        /// Height in logical pixels.
        h: f32,
        /// Normalized texture coordinates `[u0, v0, u1, v1]`.
        uv: [f32; 4],
        /// Source texture handle.
        texture: UiTextureId,
        /// Multiplicative RGBA tint color.
        tint: [f32; 4],
        /// Corner radius in logical pixels.
        radius: f32,
    },
    /// Draws a single alpha-masked glyph quad sampled from a font atlas texture.
    Glyph {
        /// Left edge in logical pixels.
        x: f32,
        /// Top edge in logical pixels.
        y: f32,
        /// Width in logical pixels.
        w: f32,
        /// Height in logical pixels.
        h: f32,
        /// Normalized atlas coordinates `[u0, v0, u1, v1]`.
        uv: [f32; 4],
        /// Source font atlas texture handle.
        texture: UiTextureId,
        /// Foreground RGBA text color.
        color: [f32; 4],
    },
}

/// Complete display list and texture delta produced by a UI shell for one frame.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiFrame {
    /// Optional RGBA clear color executed before drawing commands.
    pub clear_color: Option<[f32; 4]>,
    /// Ordered drawing and clip commands for this frame.
    pub cmds: Vec<UiCmd>,
    /// Texture creations and sub-rectangle uploads to apply before drawing.
    pub uploads: Vec<UiTextureUpload>,
    /// Texture handles to destroy after the previous frame completes.
    pub releases: Vec<UiTextureId>,
}

impl UiFrame {
    /// Creates an empty display list that issues zero draw calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the frame to an idle state while retaining allocated vector capacity.
    pub fn clear(&mut self) {
        self.clear_color = None;
        self.cmds.clear();
        self.uploads.clear();
        self.releases.clear();
    }

    /// Returns `true` when this frame requests neither a clear nor any draw commands.
    ///
    /// Renderers check this before binding pipelines so idle overlay frames cost zero draw calls.
    pub fn is_empty(&self) -> bool {
        self.clear_color.is_none() && self.cmds.is_empty()
    }

    /// Returns `true` when the frame carries pending texture uploads or releases.
    pub fn has_texture_ops(&self) -> bool {
        !self.uploads.is_empty() || !self.releases.is_empty()
    }

    /// Appends a raw [`UiCmd`] to this frame.
    pub fn push(&mut self, cmd: UiCmd) {
        self.cmds.push(cmd);
    }

    /// Records a [`UiCmd::Clip`] command.
    pub fn push_clip(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.cmds.push(UiCmd::Clip { x, y, w, h });
    }

    /// Records a [`UiCmd::Unclip`] command.
    pub fn push_unclip(&mut self) {
        self.cmds.push(UiCmd::Unclip);
    }

    /// Records a [`UiCmd::Rect`] command for `rect = [x, y, w, h]`.
    pub fn push_rect(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        border_width: f32,
        fill: UiGrad,
        border_color: [f32; 4],
    ) {
        self.cmds.push(UiCmd::Rect {
            x: rect[0],
            y: rect[1],
            w: rect[2],
            h: rect[3],
            radius,
            border_width,
            fill,
            border_color,
        });
    }

    /// Records a [`UiCmd::Image`] command for `rect = [x, y, w, h]`.
    pub fn push_image(
        &mut self,
        rect: [f32; 4],
        uv: [f32; 4],
        texture: UiTextureId,
        tint: [f32; 4],
        radius: f32,
    ) {
        self.cmds.push(UiCmd::Image {
            x: rect[0],
            y: rect[1],
            w: rect[2],
            h: rect[3],
            uv,
            texture,
            tint,
            radius,
        });
    }

    /// Records a [`UiCmd::Glyph`] command for `rect = [x, y, w, h]`.
    pub fn push_glyph(
        &mut self,
        rect: [f32; 4],
        uv: [f32; 4],
        texture: UiTextureId,
        color: [f32; 4],
    ) {
        self.cmds.push(UiCmd::Glyph {
            x: rect[0],
            y: rect[1],
            w: rect[2],
            h: rect[3],
            uv,
            texture,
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

/// Packed 80-byte instanced GPU vertex record (`5 x [f32; 4]`) shared across WebGL 2, OpenGL, and
/// Metal UI shaders.
///
/// Each instance describes one quad in logical pixel space along with its UV bounds, two RGBA
/// color channels, and four shader parameters. Keeping the layout fixed at five `vec4` attributes
/// avoids uniform-buffer divergence between WebGL 2 vertex attribute divisors and native Metal or
/// OpenGL instanced buffers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiInstance {
    /// Destination quad `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
    /// Normalized texture coordinates `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// Primary RGBA color (solid fill, gradient start, image tint, or glyph color).
    pub color_a: [f32; 4],
    /// Secondary RGBA color (gradient end or border color).
    pub color_b: [f32; 4],
    /// Primitive parameters `[kind, radius, border_width, extra]`.
    pub params: [f32; 4],
}

impl UiInstance {
    /// Shader kind code for a solid rounded rectangle.
    pub const KIND_RECT_SOLID: f32 = 0.0;
    /// Shader kind code for a linear vertical gradient rectangle.
    pub const KIND_RECT_LINEAR_V: f32 = 1.0;
    /// Shader kind code for a linear horizontal gradient rectangle.
    pub const KIND_RECT_LINEAR_H: f32 = 2.0;
    /// Shader kind code for a smoothstep vertical gradient rectangle.
    pub const KIND_RECT_SMOOTH_V: f32 = 3.0;
    /// Shader kind code for a smoothstep horizontal gradient rectangle.
    pub const KIND_RECT_SMOOTH_H: f32 = 4.0;
    /// Shader kind code for an RGBA textured quad.
    pub const KIND_IMAGE: f32 = 5.0;
    /// Shader kind code for a single-channel alpha glyph quad.
    pub const KIND_GLYPH: f32 = 6.0;

    /// Packs a filled rectangle into a GPU instance record.
    pub const fn rect(
        rect: [f32; 4],
        radius: f32,
        border_width: f32,
        fill: UiGrad,
        border_color: [f32; 4],
    ) -> Self {
        let (start, end) = fill.colors();
        let secondary = if border_width > 0.0 {
            border_color
        } else {
            end
        };
        Self {
            rect,
            uv: [0.0, 0.0, 1.0, 1.0],
            color_a: start,
            color_b: secondary,
            params: [fill.kind_code(), radius, border_width, 0.0],
        }
    }

    /// Packs a textured RGBA image quad into a GPU instance record.
    pub const fn image(rect: [f32; 4], uv: [f32; 4], tint: [f32; 4], radius: f32) -> Self {
        Self {
            rect,
            uv,
            color_a: tint,
            color_b: [0.0; 4],
            params: [Self::KIND_IMAGE, radius, 0.0, 0.0],
        }
    }

    /// Packs an alpha-masked glyph quad into a GPU instance record.
    pub const fn glyph(rect: [f32; 4], uv: [f32; 4], color: [f32; 4]) -> Self {
        Self {
            rect,
            uv,
            color_a: color,
            color_b: [0.0; 4],
            params: [Self::KIND_GLYPH, 0.0, 0.0, 0.0],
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

        frame.clear_color = Some([0.0, 0.0, 0.0, 0.0]);
        frame.push_clip(0.0, 0.0, 400.0, 300.0);
        frame.push_rect(
            [10.0, 20.0, 120.0, 40.0],
            6.0,
            1.0,
            UiGrad::Solid([0.1, 0.2, 0.3, 1.0]),
            [1.0, 1.0, 1.0, 0.2],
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
        assert_eq!(frame.cmds.len(), 3);

        frame.clear();
        assert!(frame.is_empty());
        assert!(!frame.has_texture_ops());
        assert!(frame.cmds.is_empty());
        assert!(frame.uploads.is_empty());
        assert!(frame.releases.is_empty());
    }

    #[test]
    fn command_recording_and_instance_packing_preserve_parameters() {
        let mut frame = UiFrame::new();
        frame.push_clip(4.0, 8.0, 200.0, 100.0);
        frame.push_image(
            [12.0, 16.0, 64.0, 64.0],
            [0.0, 0.0, 0.5, 0.5],
            3,
            [1.0, 1.0, 1.0, 1.0],
            8.0,
        );
        frame.push_glyph(
            [80.0, 24.0, 10.0, 14.0],
            [0.1, 0.2, 0.2, 0.4],
            4,
            [0.9, 0.9, 0.9, 1.0],
        );
        frame.push_unclip();
        frame.upload_texture(UiTextureUpload::SubRect {
            id: 4,
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            format: UiTextureFormat::Alpha8,
            pixels: vec![255, 128],
        });

        assert_eq!(frame.cmds.len(), 4);
        assert!(matches!(frame.cmds[0], UiCmd::Clip { .. }));
        assert!(matches!(frame.cmds[1], UiCmd::Image { texture: 3, .. }));
        assert!(matches!(frame.cmds[2], UiCmd::Glyph { texture: 4, .. }));
        assert_eq!(frame.cmds[3], UiCmd::Unclip);

        let rect_inst = UiInstance::rect(
            [1.0, 2.0, 100.0, 50.0],
            8.0,
            0.0,
            UiGrad::SmoothV([0.1, 0.1, 0.1, 1.0], [0.2, 0.2, 0.2, 1.0]),
            [0.0; 4],
        );
        assert_eq!(rect_inst.params[0], UiInstance::KIND_RECT_SMOOTH_V);
        assert_eq!(rect_inst.params[1], 8.0);
        assert_eq!(rect_inst.color_b, [0.2, 0.2, 0.2, 1.0]);

        let img_inst = UiInstance::image(
            [0.0, 0.0, 32.0, 32.0],
            [0.0, 0.0, 1.0, 1.0],
            [1.0, 0.5, 0.5, 1.0],
            4.0,
        );
        assert_eq!(img_inst.params[0], UiInstance::KIND_IMAGE);
        assert_eq!(img_inst.params[1], 4.0);

        let glyph_inst = UiInstance::glyph(
            [10.0, 10.0, 8.0, 12.0],
            [0.25, 0.25, 0.5, 0.5],
            [1.0, 1.0, 1.0, 1.0],
        );
        assert_eq!(glyph_inst.params[0], UiInstance::KIND_GLYPH);
    }
}
