/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Hardware-accelerated OpenGL / OpenGL ES presentation pipeline for desktop `selkies-app`.
//!
//! [`GlPresenter`] creates a `glutin` OpenGL 3.3 Core (or OpenGL ES 3.0 fallback) surface bound
//! to a `winit` window via `glutin-winit` and renders all four composition layers directly on the
//! GPU through `glow`:
//!
//! 1. **Video quad pass**: uploads straight-RGBA8 decoded video frames into a persistent `GL_RGBA8`
//!    texture and draws a letterboxed fullscreen quad preserving aspect ratio over a dark `#0B0F19`
//!    canvas clear.
//! 2. **Still-screen overlay pass**: uploads active lossless PNG still-screen pixels from
//!    [`StillOverlayCompositor`] into a second `GL_RGBA8` texture only when the stamp or coverage
//!    changes and alpha-blends it cleanly over the video quad.
//! 3. **Instanced 6-kind UI pass**: processes [`UiFrame::releases`] and [`UiFrame::uploads`]
//!    (`Rgba8` with hardware mipmaps and `Alpha8` as `GL_R8`), lowers [`UiFrame::commands`] via
//!    [`lower_ui_frame`] into contiguous 80-byte [`UiInstance`] VBO batches, and draws them with a
//!    single instanced six-kind SDF/procedural/textured GLSL shader matching
//!    `web/selkies-dashboard/src/rust-ui/interface-picture.ts`. Issues zero UI draw calls whenever
//!    [`UiFrame::is_empty`] is `true`.
//! 4. **Hover chrome pass**: uploads and alpha-blends the optional top-edge floating hover bar at
//!    physical `(0, 0)` only when `chrome_rgba` is present and non-empty.
//!
//! Software-emulated OpenGL drivers (`llvmpipe`, `softpipe`, `swrast`, `SwiftShader`, and
//! `Microsoft Basic Render`) are rejected during [`GlPresenter::new`] so [`crate::desktop`]
//! transparently falls back to its pure-CPU `softbuffer` presenter without software GL overhead.

use std::collections::HashMap;
use std::mem::{offset_of, size_of, size_of_val};
use std::num::NonZeroU32;
use std::sync::Arc;

use glow::HasContext;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext, Version};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use glutin_winit::DisplayBuilder;
use raw_window_handle::HasWindowHandle;
use selkies_client_core::decode::StillOverlayCompositor;
use selkies_client_core::monitors::ViewportRect;
use selkies_ui::batch::{
    UiCmd, UiFrame, UiGrad, UiInstance, UiTextureFormat, UiTextureId, UiTextureUpload,
};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

use crate::chrome::RgbaImageRef;

/// Expected byte size of one packed [`UiInstance`] (`5 x [f32; 4]`).
pub const UI_INSTANCE_BYTES: usize = 80;

const _: () = assert!(size_of::<UiInstance>() == UI_INSTANCE_BYTES);

/// Attribute locations and byte offsets matching the 80-byte [`UiInstance`] layout.
const UI_ATTRIBS: [(u32, usize); 5] = [
    (0, offset_of!(UiInstance, rect)),
    (1, offset_of!(UiInstance, uv)),
    (2, offset_of!(UiInstance, color0)),
    (3, offset_of!(UiInstance, color1)),
    (4, offset_of!(UiInstance, params)),
];

/// Deep slate canvas clear color (`#0B0F19`) behind letterbox pillars and idle sessions.
const CANVAS_CLEAR_RGBA: [f32; 4] = [11.0 / 255.0, 15.0 / 255.0, 25.0 / 255.0, 1.0];

/// Textured screen-space quad vertex shader shared by video, still overlay, and hover chrome.
const QUAD_VERT_BODY: &str = r"
uniform vec2 u_fb_size;
uniform vec4 u_dst_rect;

out vec2 v_uv;

void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    vec2 pos = u_dst_rect.xy + corner * u_dst_rect.zw;
    vec2 ndc = (pos / max(u_fb_size, vec2(1.0))) * 2.0 - 1.0;
    gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
    v_uv = corner;
}
";

/// Textured screen-space quad fragment shader supporting opaque video and straight-alpha layers.
const QUAD_FRAG_BODY: &str = r"
uniform sampler2D u_tex;
uniform float u_force_opaque;

in vec2 v_uv;

out vec4 frag_color;

void main() {
    vec4 sampled = texture(u_tex, v_uv);
    frag_color = vec4(sampled.rgb, mix(sampled.a, 1.0, u_force_opaque));
}
";

/// Instanced six-kind UI vertex shader consuming packed 80-byte [`UiInstance`] attributes.
const UI_VERT_BODY: &str = r"
uniform vec2 u_viewport;

layout(location = 0) in vec4 a_p0;
layout(location = 1) in vec4 a_p1;
layout(location = 2) in vec4 a_p2;
layout(location = 3) in vec4 a_p3;
layout(location = 4) in vec4 a_p4;

out vec2 v_local;
out vec2 v_pos;
out vec2 v_size;
out vec2 v_uv;
flat out vec4 v_uv_raw;
flat out vec4 v_color0;
flat out vec4 v_color1;
flat out vec4 v_params;

void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    vec2 pos = a_p0.xy + corner * a_p0.zw;
    vec2 ndc = (pos / max(u_viewport, vec2(1.0))) * 2.0 - 1.0;
    gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
    v_local = corner;
    v_pos = pos;
    v_size = a_p0.zw;
    v_uv = mix(a_p1.xy, a_p1.zw, corner);
    v_uv_raw = a_p1;
    v_color0 = a_p2;
    v_color1 = a_p3;
    v_params = a_p4;
}
";

/// Instanced six-kind UI fragment shader matching `interface-picture.ts` and `selkies-ui::batch`.
const UI_FRAG_BODY: &str = r"
uniform sampler2D u_tex;

in vec2 v_local;
in vec2 v_pos;
in vec2 v_size;
in vec2 v_uv;
flat in vec4 v_uv_raw;
flat in vec4 v_color0;
flat in vec4 v_color1;
flat in vec4 v_params;

out vec4 frag_color;

float sdf_rounded_box(vec2 p, vec2 half_size, float radius) {
    float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(p) - half_size + vec2(r);
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

float sdf_chamfer_box(vec2 p, vec2 half_size, float chamfer) {
    float c = clamp(chamfer, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(p) - half_size;
    float box_d = max(q.x, q.y);
    float diag_d = (abs(p.x) + abs(p.y) - (half_size.x + half_size.y - c)) * 0.70710678;
    return max(box_d, diag_d);
}

vec4 eval_grad(float grad_mode, vec2 local, vec4 c0, vec4 c1) {
    if (grad_mode > 3.5) {
        return mix(c0, c1, smoothstep(0.0, 1.0, local.x));
    }
    if (grad_mode > 2.5) {
        return mix(c0, c1, smoothstep(0.0, 1.0, local.y));
    }
    if (grad_mode > 1.5) {
        return mix(c0, c1, local.x);
    }
    if (grad_mode > 0.5) {
        return mix(c0, c1, local.y);
    }
    return c0;
}

void main() {
    float kind = v_params.w;

    // KIND_GLYPH = 5.0: single-channel Alpha8 glyph or mask quad tinted by color0.
    if (kind > 4.5) {
        float cov = texture(u_tex, v_uv).r;
        float alpha = v_color0.a * cov;
        if (alpha <= 0.001) discard;
        frag_color = vec4(v_color0.rgb * alpha, alpha);
        return;
    }

    // KIND_IMAGE = 4.0: rounded RGBA8 textured quad with tint (color0) and edge fade (color1).
    if (kind > 3.5) {
        float radius = v_params.x;
        vec2 half_size = v_size * 0.5;
        vec2 p = (v_local - 0.5) * v_size;
        float fill_cov = 1.0;
        if (radius > 0.5) {
            float d = sdf_rounded_box(p, half_size, radius);
            float aa = max(fwidth(d), 0.75);
            fill_cov = clamp(0.5 - d / aa, 0.0, 1.0);
        }
        vec4 fade = v_color1;
        float fade_k = 1.0;
        if (fade.x > 0.001) fade_k *= smoothstep(0.0, fade.x, v_local.x);
        if (fade.y > 0.001) fade_k *= smoothstep(0.0, fade.y, v_local.y);
        if (fade.z > 0.001) fade_k *= smoothstep(0.0, fade.z, 1.0 - v_local.x);
        if (fade.w > 0.001) fade_k *= smoothstep(0.0, fade.w, 1.0 - v_local.y);
        vec4 sampled = texture(u_tex, v_uv) * v_color0;
        float alpha = sampled.a * fill_cov * fade_k;
        if (alpha <= 0.001) discard;
        frag_color = vec4(sampled.rgb * alpha, alpha);
        return;
    }

    // KIND_DOT_GRID = 3.0: procedural anti-aliased regular dot grid.
    if (kind > 2.5) {
        float spacing = max(v_params.x, 4.0);
        vec2 local_px = v_local * v_size;
        vec2 cell = mod(local_px + spacing * 0.5, spacing) - spacing * 0.5;
        float dist = length(cell) - 0.85;
        float aa = max(fwidth(dist), 0.75);
        float cov = clamp(0.5 - dist / aa, 0.0, 1.0);
        float alpha = v_color0.a * cov;
        if (alpha <= 0.001) discard;
        frag_color = vec4(v_color0.rgb * alpha, alpha);
        return;
    }

    // KIND_SHADOW = 2.0: analytic rounded-box drop shadow or focus glow.
    if (kind > 1.5) {
        float radius = v_params.x;
        float spread = max(v_params.y, 1.0);
        vec2 inner_center = v_uv_raw.xy;
        vec2 inner_half = v_uv_raw.zw;
        float d = sdf_rounded_box(v_pos - inner_center, inner_half, radius);
        float pad = spread * 1.35;
        float t = clamp(d / pad, 0.0, 1.0);
        float norm_d = max(d, 0.0) / spread;
        float atten = exp(-2.8 * norm_d * norm_d) * smoothstep(1.0, 0.0, t);
        float alpha = v_color0.a * atten;
        if (alpha <= 0.001) discard;
        frag_color = vec4(v_color0.rgb * alpha, alpha);
        return;
    }

    // KIND_GLOW = 1.0: smooth radial ambient glow fading to zero before the quad edge.
    if (kind > 0.5) {
        vec2 norm_p = (v_local - 0.5) * 2.0;
        float dist = length(norm_p);
        if (dist >= 1.0) discard;
        float t = clamp(1.0 - dist, 0.0, 1.0);
        float s = t * t * (3.0 - 2.0 * t);
        float alpha = v_color0.a * s * s;
        if (alpha <= 0.001) discard;
        frag_color = vec4(v_color0.rgb * alpha, alpha);
        return;
    }

    // KIND_RECT = 0.0: rounded or chamfered SDF rectangle (solid/gradient fill or outline stroke).
    float radius = v_params.x;
    float stroke = v_params.y;
    float chamfer = v_params.z;
    vec2 half_size = v_size * 0.5;
    vec2 p = (v_local - 0.5) * v_size;
    float d = chamfer > 0.5
        ? sdf_chamfer_box(p, half_size, chamfer)
        : sdf_rounded_box(p, half_size, radius);
    float aa = max(fwidth(d), 0.75);
    vec4 col = eval_grad(v_uv_raw.x, v_local, v_color0, v_color1);

    float cov = stroke > 0.0
        ? clamp(0.5 - max(d, -(d + stroke)) / aa, 0.0, 1.0)
        : clamp(0.5 - d / aa, 0.0, 1.0);
    float alpha = col.a * cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(col.rgb * alpha, alpha);
}
";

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

/// Returns `true` when an OpenGL `GL_RENDERER` string identifies a CPU-emulated software driver
/// that should drop down to `softbuffer` instead of paying software OpenGL overhead.
#[must_use]
pub fn is_software_gl_renderer(renderer: &str) -> bool {
    let lower = renderer.to_ascii_lowercase();
    lower.contains("llvmpipe")
        || lower.contains("softpipe")
        || lower.contains("swrast")
        || lower.contains("swiftshader")
        || lower.contains("microsoft basic render")
}

/// Returns `true` when `SELKIES_NO_GL` explicitly disables OpenGL acceleration.
fn env_disables_gl() -> bool {
    std::env::var("SELKIES_NO_GL").ok().is_some_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// All inputs submitted to [`GlPresenter::present`] for one hardware-accelerated composition pass.
#[derive(Clone, Copy, Debug)]
pub struct GlPresentFrame<'a> {
    /// Physical framebuffer width in pixels.
    pub fb_width: u32,
    /// Physical framebuffer height in pixels.
    pub fb_height: u32,
    /// Logical UI viewport width in pixels.
    pub logical_width: u32,
    /// Logical UI viewport height in pixels.
    pub logical_height: u32,
    /// Optional decoded straight-RGBA8 remote video frame.
    pub video_rgba: Option<RgbaImageRef<'a>>,
    /// Optional lossless PNG still-screen overlay compositor.
    pub still_overlay: Option<&'a StillOverlayCompositor>,
    /// Optional GPU UI display list produced by `SelkiesUi::draw_gpu()`.
    pub ui_frame: Option<&'a UiFrame>,
    /// Optional straight-RGBA8 top-edge hover chrome bar drawn at physical `(0, 0)`.
    pub chrome_rgba: Option<RgbaImageRef<'a>>,
}

/// Cached GPU texture entry owned by the instanced UI pipeline.
struct UiGlTexture {
    handle: glow::Texture,
    width: u32,
    height: u32,
    has_mipmaps: bool,
}

/// Hardware-accelerated OpenGL / OpenGL ES window presenter hosting video blitting, lossless still
/// overlay blending, six-kind instanced `selkies-ui` rendering, and floating hover chrome.
pub struct GlPresenter {
    gl: glow::Context,
    renderer_name: String,
    version_string: String,
    surface_size: (u32, u32),
    quad_program: glow::Program,
    quad_fb_size_loc: Option<glow::UniformLocation>,
    quad_dst_rect_loc: Option<glow::UniformLocation>,
    quad_tex_loc: Option<glow::UniformLocation>,
    quad_force_opaque_loc: Option<glow::UniformLocation>,
    quad_vao: glow::VertexArray,
    video_tex: glow::Texture,
    video_tex_size: (u32, u32),
    still_tex: glow::Texture,
    still_tex_size: (u32, u32),
    still_last_stamp: Option<u32>,
    still_last_active_count: usize,
    still_rgba_scratch: Vec<u8>,
    chrome_tex: glow::Texture,
    chrome_tex_size: (u32, u32),
    ui_program: glow::Program,
    ui_viewport_loc: Option<glow::UniformLocation>,
    ui_tex_loc: Option<glow::UniformLocation>,
    ui_vao: glow::VertexArray,
    ui_vbo: glow::Buffer,
    ui_vbo_cap: usize,
    ui_textures: HashMap<UiTextureId, UiGlTexture>,
    lowered: LoweredUiFrame,
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    /// Declared last so the OS window outlives the GL surface and context on drop.
    window: Arc<Window>,
}

impl GlPresenter {
    /// Creates a `winit` window paired with a hardware-accelerated OpenGL 3.3 Core (or OpenGL ES
    /// 3.0 fallback) `glutin` surface and `glow::Context`.
    ///
    /// Returns `Err` cleanly if OpenGL is disabled via `SELKIES_NO_GL`, unavailable on the host,
    /// backed by a software driver (`llvmpipe`, `softpipe`, `swrast`, `SwiftShader`, or
    /// `Microsoft Basic Render`), or if shader compilation fails, allowing callers to fall back to
    /// `softbuffer`.
    pub fn new(
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> Result<(Arc<Window>, Self), String> {
        if env_disables_gl() {
            return Err("OpenGL disabled by SELKIES_NO_GL".to_owned());
        }

        let template = ConfigTemplateBuilder::new().with_alpha_size(8);
        let (maybe_window, gl_config) = DisplayBuilder::new()
            .with_window_attributes(Some(attrs))
            .build(event_loop, template, |configs| {
                configs
                    .reduce(|best, cfg| {
                        if cfg.num_samples() < best.num_samples() {
                            cfg
                        } else {
                            best
                        }
                    })
                    .expect("glutin config picker receives at least one config")
            })
            .map_err(|err| format!("glutin display build failed: {err}"))?;

        let raw_window =
            maybe_window.ok_or_else(|| "glutin did not return a native window".to_owned())?;
        let window = Arc::new(raw_window);
        let raw_handle = window
            .window_handle()
            .map_err(|err| format!("window handle unavailable: {err}"))?
            .as_raw();
        let inner = window.inner_size();
        let init_w = at_least_one(inner.width);
        let init_h = at_least_one(inner.height);

        let display = gl_config.display();
        let gl_33_core = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::OpenGl(Some(Version::new(3, 3))))
            .build(Some(raw_handle));
        let gl_default = ContextAttributesBuilder::new().build(Some(raw_handle));
        let gles_30 = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(Some(Version::new(3, 0))))
            .build(Some(raw_handle));
        let gles_default = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(None))
            .build(Some(raw_handle));

        let surface_attrs =
            SurfaceAttributesBuilder::<WindowSurface>::new().build(raw_handle, init_w, init_h);

        // SAFETY: `raw_handle` belongs to `window`, which is stored as the final field of
        // `GlPresenter` so it outlives both `surface` and `context`.
        let (not_current, surface) = unsafe {
            let ctx = display
                .create_context(&gl_config, &gl_33_core)
                .or_else(|_| display.create_context(&gl_config, &gl_default))
                .or_else(|_| display.create_context(&gl_config, &gles_30))
                .or_else(|_| display.create_context(&gl_config, &gles_default))
                .map_err(|err| format!("OpenGL context creation failed: {err}"))?;
            let surf = display
                .create_window_surface(&gl_config, &surface_attrs)
                .map_err(|err| format!("OpenGL window surface creation failed: {err}"))?;
            (ctx, surf)
        };

        let context = not_current
            .make_current(&surface)
            .map_err(|err| format!("failed to make OpenGL context current: {err}"))?;

        // Low-latency presentation: disable blocking vsync where the driver supports DontWait.
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);

        // SAFETY: `context` is current on this thread and `display` is its GL loader.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name))
        };

        // SAFETY: `context` is current on this thread.
        let (renderer_name, version_string) = unsafe {
            (
                gl.get_parameter_string(glow::RENDERER),
                gl.get_parameter_string(glow::VERSION),
            )
        };

        if is_software_gl_renderer(&renderer_name) {
            return Err(format!(
                "software OpenGL renderer detected ({renderer_name})"
            ));
        }

        let preamble = shader_preamble(&gl);

        // SAFETY: `context` is current on this thread; all created objects are owned and deleted
        // in `Drop` (or on early initialization error).
        let (
            quad_program,
            quad_fb_size_loc,
            quad_dst_rect_loc,
            quad_tex_loc,
            quad_force_opaque_loc,
            quad_vao,
            video_tex,
            still_tex,
            chrome_tex,
            ui_program,
            ui_viewport_loc,
            ui_tex_loc,
            ui_vao,
            ui_vbo,
        ) = unsafe {
            let quad_program = compile_program(&gl, preamble, QUAD_VERT_BODY, QUAD_FRAG_BODY)?;
            let ui_program = match compile_program(&gl, preamble, UI_VERT_BODY, UI_FRAG_BODY) {
                Ok(prog) => prog,
                Err(err) => {
                    gl.delete_program(quad_program);
                    return Err(err);
                }
            };

            let quad_fb_size_loc = gl.get_uniform_location(quad_program, "u_fb_size");
            let quad_dst_rect_loc = gl.get_uniform_location(quad_program, "u_dst_rect");
            let quad_tex_loc = gl.get_uniform_location(quad_program, "u_tex");
            let quad_force_opaque_loc = gl.get_uniform_location(quad_program, "u_force_opaque");

            let ui_viewport_loc = gl.get_uniform_location(ui_program, "u_viewport");
            let ui_tex_loc = gl.get_uniform_location(ui_program, "u_tex");

            let quad_vao = gl.create_vertex_array()?;
            let video_tex = create_linear_rgba_texture(&gl)?;
            let still_tex = create_linear_rgba_texture(&gl)?;
            let chrome_tex = create_linear_rgba_texture(&gl)?;

            let ui_vao = gl.create_vertex_array()?;
            let ui_vbo = gl.create_buffer()?;
            gl.bind_vertex_array(Some(ui_vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(ui_vbo));
            for (loc, _) in UI_ATTRIBS {
                gl.enable_vertex_attrib_array(loc);
                gl.vertex_attrib_divisor(loc, 1);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_vertex_array(None);

            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);

            (
                quad_program,
                quad_fb_size_loc,
                quad_dst_rect_loc,
                quad_tex_loc,
                quad_force_opaque_loc,
                quad_vao,
                video_tex,
                still_tex,
                chrome_tex,
                ui_program,
                ui_viewport_loc,
                ui_tex_loc,
                ui_vao,
                ui_vbo,
            )
        };

        // Ensure the persistent `selkies-ui` glyph atlas emits a full texture allocation on the
        // first `draw_gpu()` call for this GL context.
        selkies_ui::font::invalidate_gpu_atlas();

        let presenter = Self {
            gl,
            renderer_name,
            version_string,
            surface_size: (init_w.get(), init_h.get()),
            quad_program,
            quad_fb_size_loc,
            quad_dst_rect_loc,
            quad_tex_loc,
            quad_force_opaque_loc,
            quad_vao,
            video_tex,
            video_tex_size: (0, 0),
            still_tex,
            still_tex_size: (0, 0),
            still_last_stamp: None,
            still_last_active_count: 0,
            still_rgba_scratch: Vec::new(),
            chrome_tex,
            chrome_tex_size: (0, 0),
            ui_program,
            ui_viewport_loc,
            ui_tex_loc,
            ui_vao,
            ui_vbo,
            ui_vbo_cap: 0,
            ui_textures: HashMap::new(),
            lowered: LoweredUiFrame::default(),
            surface,
            context,
            window: Arc::clone(&window),
        };
        Ok((window, presenter))
    }

    /// Returns the OpenGL `GL_RENDERER` adapter string (for example an NVIDIA/AMD/Intel GPU name).
    #[must_use]
    pub fn renderer_name(&self) -> &str {
        &self.renderer_name
    }

    /// Returns the OpenGL `GL_VERSION` driver string.
    #[must_use]
    pub fn version_string(&self) -> &str {
        &self.version_string
    }

    /// Resizes the OpenGL window surface to `(width, height)` physical pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        let nw = at_least_one(width);
        let nh = at_least_one(height);
        let target = (nw.get(), nh.get());
        if self.surface_size == target {
            return;
        }
        if self.ensure_current().is_ok() {
            self.surface.resize(&self.context, nw, nh);
            self.surface_size = target;
        }
    }

    /// Renders video, optional still-screen overlay, optional six-kind [`UiFrame`], and optional
    /// hover chrome bar directly on the GPU, then swaps buffers.
    pub fn present(&mut self, frame: GlPresentFrame<'_>) -> Result<(), String> {
        if frame.fb_width == 0 || frame.fb_height == 0 {
            return Ok(());
        }
        self.ensure_current()?;

        let nw = at_least_one(frame.fb_width);
        let nh = at_least_one(frame.fb_height);
        if self.surface_size != (nw.get(), nh.get()) {
            self.surface.resize(&self.context, nw, nh);
            self.surface_size = (nw.get(), nh.get());
        }

        let fb_w = i32::try_from(frame.fb_width).unwrap_or(i32::MAX);
        let fb_h = i32::try_from(frame.fb_height).unwrap_or(i32::MAX);

        // SAFETY: `self.ensure_current()` guaranteed the GL context is current on this thread and
        // all texture, buffer, VAO, and program handles were created in this context.
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, fb_w, fb_h);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::DEPTH_TEST);
            self.gl.disable(glow::CULL_FACE);
            self.gl.clear_color(
                CANVAS_CLEAR_RGBA[0],
                CANVAS_CLEAR_RGBA[1],
                CANVAS_CLEAR_RGBA[2],
                CANVAS_CLEAR_RGBA[3],
            );
            self.gl.clear(glow::COLOR_BUFFER_BIT);

            // 1. Video & lossless PNG still-screen overlay GPU pass.
            self.draw_video_and_still(
                frame.video_rgba,
                frame.still_overlay,
                frame.fb_width,
                frame.fb_height,
            );

            // 2. Instanced six-kind `UiFrame` GPU pass (zero draw calls when `frame.is_empty()`).
            if let Some(ui) = frame.ui_frame {
                self.draw_ui_frame(
                    ui,
                    (frame.logical_width, frame.logical_height),
                    (frame.fb_width, frame.fb_height),
                );
            }

            // 3. Optional top-edge hover chrome bar GPU pass.
            if let Some(chrome) = frame.chrome_rgba
                && chrome.width > 0
                && chrome.height > 0
                && has_rgba_bytes(chrome)
            {
                self.draw_chrome_bar(chrome, frame.fb_width, frame.fb_height);
            }

            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::BLEND);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }

        self.window.pre_present_notify();
        self.surface
            .swap_buffers(&self.context)
            .map_err(|err| format!("OpenGL swap_buffers failed: {err}"))
    }

    fn ensure_current(&self) -> Result<(), String> {
        if self.context.is_current() {
            return Ok(());
        }
        self.context
            .make_current(&self.surface)
            .map_err(|err| format!("failed to make OpenGL context current: {err}"))
    }

    /// Uploads and draws the letterboxed video frame and optional still-screen overlay.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_video_and_still(
        &mut self,
        video_rgba: Option<RgbaImageRef<'_>>,
        still_overlay: Option<&StillOverlayCompositor>,
        fb_width: u32,
        fb_height: u32,
    ) {
        let Some(vid) = video_rgba else {
            return;
        };
        if vid.width == 0 || vid.height == 0 || !has_rgba_bytes(vid) {
            return;
        }

        let vp = ViewportRect::fit_aspect(fb_width as f32, fb_height as f32, vid.width, vid.height);
        let dst_rect = [vp.origin_x, vp.origin_y, vp.width, vp.height];

        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            upload_rgba_texture(
                &self.gl,
                self.video_tex,
                &mut self.video_tex_size,
                vid.width,
                vid.height,
                vid.pixels,
            );
            self.gl.disable(glow::BLEND);
            self.draw_textured_quad(self.video_tex, dst_rect, fb_width, fb_height, true);

            if let Some(still) = still_overlay
                && still.has_active_overlay()
            {
                let (sw, sh) = still.dimensions();
                if sw > 0 && sh > 0 {
                    let stamp = still.last_stamp();
                    let active_count = still.active_pixel_count();
                    let still_dirty = self.still_last_stamp != Some(stamp)
                        || self.still_last_active_count != active_count
                        || self.still_tex_size != (sw, sh);
                    if still_dirty {
                        let byte_len = (sw as usize).saturating_mul(sh as usize).saturating_mul(4);
                        self.still_rgba_scratch.clear();
                        self.still_rgba_scratch.resize(byte_len, 0);
                        if still
                            .composite_onto(&mut self.still_rgba_scratch, sw, sh)
                            .is_ok()
                        {
                            upload_rgba_texture(
                                &self.gl,
                                self.still_tex,
                                &mut self.still_tex_size,
                                sw,
                                sh,
                                &self.still_rgba_scratch,
                            );
                            self.still_last_stamp = Some(stamp);
                            self.still_last_active_count = active_count;
                        }
                    }

                    if self.still_tex_size.0 > 0 && self.still_tex_size.1 > 0 {
                        self.gl.enable(glow::BLEND);
                        self.gl.blend_func_separate(
                            glow::SRC_ALPHA,
                            glow::ONE_MINUS_SRC_ALPHA,
                            glow::ZERO,
                            glow::ONE,
                        );
                        self.draw_textured_quad(
                            self.still_tex,
                            dst_rect,
                            fb_width,
                            fb_height,
                            false,
                        );
                    }
                }
            }
        }
    }

    /// Uploads and alpha-blends the floating top-edge hover chrome bar at physical `(0, 0)`.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_chrome_bar(&mut self, chrome: RgbaImageRef<'_>, fb_width: u32, fb_height: u32) {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            upload_rgba_texture(
                &self.gl,
                self.chrome_tex,
                &mut self.chrome_tex_size,
                chrome.width,
                chrome.height,
                chrome.pixels,
            );
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.enable(glow::BLEND);
            self.gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ZERO,
                glow::ONE,
            );
            self.draw_textured_quad(
                self.chrome_tex,
                [0.0, 0.0, chrome.width as f32, chrome.height as f32],
                fb_width,
                fb_height,
                false,
            );
        }
    }

    /// Issues one screen-space textured quad draw call.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_textured_quad(
        &self,
        tex: glow::Texture,
        dst_rect: [f32; 4],
        fb_width: u32,
        fb_height: u32,
        force_opaque: bool,
    ) {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            self.gl.use_program(Some(self.quad_program));
            self.gl.uniform_2_f32(
                self.quad_fb_size_loc.as_ref(),
                fb_width as f32,
                fb_height as f32,
            );
            self.gl.uniform_4_f32(
                self.quad_dst_rect_loc.as_ref(),
                dst_rect[0],
                dst_rect[1],
                dst_rect[2],
                dst_rect[3],
            );
            self.gl.uniform_1_i32(self.quad_tex_loc.as_ref(), 0);
            self.gl.uniform_1_f32(
                self.quad_force_opaque_loc.as_ref(),
                if force_opaque { 1.0 } else { 0.0 },
            );
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Processes UI texture lifecycle deltas and executes all batched six-kind UI draw calls.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_ui_frame(
        &mut self,
        frame: &UiFrame,
        logical_size: (u32, u32),
        fb_size: (u32, u32),
    ) {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            if frame.has_texture_ops() {
                self.apply_ui_texture_ops(frame);
            }
            if frame.is_empty() {
                return;
            }

            let logical_w = logical_size.0.max(1);
            let logical_h = logical_size.1.max(1);

            if frame.clear[3] == 255 {
                self.gl.disable(glow::SCISSOR_TEST);
                self.gl.clear_color(
                    f32::from(frame.clear[0]) / 255.0,
                    f32::from(frame.clear[1]) / 255.0,
                    f32::from(frame.clear[2]) / 255.0,
                    1.0,
                );
                self.gl.clear(glow::COLOR_BUFFER_BIT);
            }

            lower_ui_frame(frame, &mut self.lowered);

            // Translucent clears (0 < alpha < 255) blend cleanly over the remote video quad.
            if frame.clear[3] > 0 && frame.clear[3] < 255 {
                let scrim = UiInstance::rect(
                    [0.0, 0.0, logical_w as f32, logical_h as f32],
                    0.0,
                    0.0,
                    0.0,
                    UiGrad::Solid,
                    frame.clear,
                    frame.clear,
                );
                self.lowered.instances.insert(0, scrim);
                for batch in &mut self.lowered.batches {
                    batch.first_instance += 1;
                }
                self.lowered.batches.insert(
                    0,
                    UiDrawBatch {
                        first_instance: 0,
                        count: 1,
                        tex_id: None,
                        clip: None,
                    },
                );
            }

            if self.lowered.is_empty() {
                return;
            }

            let instances = self.lowered.instances.as_slice();
            let byte_len = size_of_val(instances);
            if byte_len == 0 {
                return;
            }
            // SAFETY: `UiInstance` is `#[repr(C)]` plain `f32` data with exact size `byte_len`.
            let raw_bytes = std::slice::from_raw_parts(instances.as_ptr().cast::<u8>(), byte_len);

            self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.ui_vbo));
            if byte_len > self.ui_vbo_cap {
                self.ui_vbo_cap = byte_len.next_power_of_two().max(16 * 1024);
            }
            let alloc_i32 = i32::try_from(self.ui_vbo_cap).unwrap_or(i32::MAX);
            // Orphan the streaming VBO each frame so the GPU never stalls on previous draws.
            self.gl
                .buffer_data_size(glow::ARRAY_BUFFER, alloc_i32, glow::STREAM_DRAW);
            self.gl
                .buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, raw_bytes);

            self.gl.bind_vertex_array(Some(self.ui_vao));
            self.gl.use_program(Some(self.ui_program));
            self.gl.uniform_2_f32(
                self.ui_viewport_loc.as_ref(),
                logical_w as f32,
                logical_h as f32,
            );
            self.gl.uniform_1_i32(self.ui_tex_loc.as_ref(), 0);
            self.gl.enable(glow::BLEND);
            // UI fragment shader outputs premultiplied RGB (`col.rgb * alpha`); keep window alpha 1.
            self.gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ZERO,
                glow::ONE,
            );

            let stride = i32::try_from(UI_INSTANCE_BYTES).unwrap_or(80);
            let mut active_clip: Option<[i32; 4]> = None;
            let mut active_tex: Option<UiTextureId> = None;

            for batch in &self.lowered.batches {
                if batch.count == 0 {
                    continue;
                }
                if batch.clip != active_clip {
                    active_clip = batch.clip;
                    if let Some(clip) = active_clip {
                        let [sx, sy, sw, sh] =
                            logical_clip_to_gl_scissor(clip, (logical_w, logical_h), fb_size);
                        self.gl.enable(glow::SCISSOR_TEST);
                        self.gl.scissor(sx, sy, sw, sh);
                    } else {
                        self.gl.disable(glow::SCISSOR_TEST);
                    }
                }

                if let Some(tid) = batch.tex_id
                    && active_tex != Some(tid)
                {
                    let Some(tex) = self.ui_textures.get(&tid) else {
                        continue;
                    };
                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex.handle));
                    active_tex = Some(tid);
                }

                let base_byte = batch.first_instance.saturating_mul(UI_INSTANCE_BYTES);
                for (loc, off) in UI_ATTRIBS {
                    let ptr_off = i32::try_from(base_byte.saturating_add(off)).unwrap_or(0);
                    self.gl
                        .vertex_attrib_pointer_f32(loc, 4, glow::FLOAT, false, stride, ptr_off);
                }
                let count_i32 = i32::try_from(batch.count).unwrap_or(i32::MAX);
                self.gl
                    .draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, count_i32);
            }

            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
    }

    /// Processes `frame.releases` and `frame.uploads` (`Full` and `SubRect` for `Rgba8` and
    /// `Alpha8`).
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn apply_ui_texture_ops(&mut self, frame: &UiFrame) {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            for &id in &frame.releases {
                if let Some(tex) = self.ui_textures.remove(&id) {
                    self.gl.delete_texture(tex.handle);
                }
            }

            if frame.uploads.is_empty() {
                return;
            }

            self.gl.active_texture(glow::TEXTURE0);
            for upload in &frame.uploads {
                match upload {
                    UiTextureUpload::Full {
                        id,
                        width,
                        height,
                        format,
                        pixels,
                    } => {
                        let bpp: usize = match format {
                            UiTextureFormat::Rgba8 => 4,
                            UiTextureFormat::Alpha8 => 1,
                        };
                        let expected = (*width as usize)
                            .saturating_mul(*height as usize)
                            .saturating_mul(bpp);
                        if *width == 0 || *height == 0 || pixels.len() < expected {
                            continue;
                        }
                        let handle = match self.ui_textures.get(id) {
                            Some(existing) => existing.handle,
                            None => match self.gl.create_texture() {
                                Ok(t) => t,
                                Err(_) => continue,
                            },
                        };
                        let w_i32 = i32::try_from(*width).unwrap_or(0);
                        let h_i32 = i32::try_from(*height).unwrap_or(0);
                        if w_i32 <= 0 || h_i32 <= 0 {
                            continue;
                        }

                        self.gl.bind_texture(glow::TEXTURE_2D, Some(handle));
                        self.gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            glow::TEXTURE_WRAP_S,
                            glow::CLAMP_TO_EDGE as i32,
                        );
                        self.gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            glow::TEXTURE_WRAP_T,
                            glow::CLAMP_TO_EDGE as i32,
                        );
                        self.gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            glow::TEXTURE_MAG_FILTER,
                            glow::LINEAR as i32,
                        );

                        let has_mipmaps = match format {
                            UiTextureFormat::Rgba8 => {
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                                self.gl.tex_image_2d(
                                    glow::TEXTURE_2D,
                                    0,
                                    glow::RGBA8 as i32,
                                    w_i32,
                                    h_i32,
                                    0,
                                    glow::RGBA,
                                    glow::UNSIGNED_BYTE,
                                    glow::PixelUnpackData::Slice(Some(&pixels[..expected])),
                                );
                                if *width >= 4 && *height >= 4 {
                                    self.gl.generate_mipmap(glow::TEXTURE_2D);
                                    self.gl.tex_parameter_i32(
                                        glow::TEXTURE_2D,
                                        glow::TEXTURE_MIN_FILTER,
                                        glow::LINEAR_MIPMAP_LINEAR as i32,
                                    );
                                    true
                                } else {
                                    self.gl.tex_parameter_i32(
                                        glow::TEXTURE_2D,
                                        glow::TEXTURE_MIN_FILTER,
                                        glow::LINEAR as i32,
                                    );
                                    false
                                }
                            }
                            UiTextureFormat::Alpha8 => {
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                                self.gl.tex_image_2d(
                                    glow::TEXTURE_2D,
                                    0,
                                    glow::R8 as i32,
                                    w_i32,
                                    h_i32,
                                    0,
                                    glow::RED,
                                    glow::UNSIGNED_BYTE,
                                    glow::PixelUnpackData::Slice(Some(&pixels[..expected])),
                                );
                                self.gl.tex_parameter_i32(
                                    glow::TEXTURE_2D,
                                    glow::TEXTURE_MIN_FILTER,
                                    glow::LINEAR as i32,
                                );
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                                false
                            }
                        };

                        self.ui_textures.insert(
                            *id,
                            UiGlTexture {
                                handle,
                                width: *width,
                                height: *height,
                                has_mipmaps,
                            },
                        );
                    }
                    UiTextureUpload::SubRect {
                        id,
                        x,
                        y,
                        width,
                        height,
                        format,
                        pixels,
                    } => {
                        let bpp: usize = match format {
                            UiTextureFormat::Rgba8 => 4,
                            UiTextureFormat::Alpha8 => 1,
                        };
                        let expected = (*width as usize)
                            .saturating_mul(*height as usize)
                            .saturating_mul(bpp);
                        if *width == 0 || *height == 0 || pixels.len() < expected {
                            continue;
                        }
                        let Some(tex) = self.ui_textures.get(id) else {
                            continue;
                        };
                        if x.saturating_add(*width) > tex.width
                            || y.saturating_add(*height) > tex.height
                        {
                            continue;
                        }
                        let x_i32 = i32::try_from(*x).unwrap_or(0);
                        let y_i32 = i32::try_from(*y).unwrap_or(0);
                        let w_i32 = i32::try_from(*width).unwrap_or(0);
                        let h_i32 = i32::try_from(*height).unwrap_or(0);
                        if w_i32 <= 0 || h_i32 <= 0 {
                            continue;
                        }

                        self.gl.bind_texture(glow::TEXTURE_2D, Some(tex.handle));
                        match format {
                            UiTextureFormat::Rgba8 => {
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                                self.gl.tex_sub_image_2d(
                                    glow::TEXTURE_2D,
                                    0,
                                    x_i32,
                                    y_i32,
                                    w_i32,
                                    h_i32,
                                    glow::RGBA,
                                    glow::UNSIGNED_BYTE,
                                    glow::PixelUnpackData::Slice(Some(&pixels[..expected])),
                                );
                                if tex.has_mipmaps {
                                    self.gl.generate_mipmap(glow::TEXTURE_2D);
                                }
                            }
                            UiTextureFormat::Alpha8 => {
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                                self.gl.tex_sub_image_2d(
                                    glow::TEXTURE_2D,
                                    0,
                                    x_i32,
                                    y_i32,
                                    w_i32,
                                    h_i32,
                                    glow::RED,
                                    glow::UNSIGNED_BYTE,
                                    glow::PixelUnpackData::Slice(Some(&pixels[..expected])),
                                );
                                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Drop for GlPresenter {
    fn drop(&mut self) {
        if self.ensure_current().is_err() {
            return;
        }
        // SAFETY: `self.context` is current and owns every GL resource deleted below.
        unsafe {
            for (_, tex) in self.ui_textures.drain() {
                self.gl.delete_texture(tex.handle);
            }
            self.gl.delete_texture(self.video_tex);
            self.gl.delete_texture(self.still_tex);
            self.gl.delete_texture(self.chrome_tex);
            self.gl.delete_buffer(self.ui_vbo);
            self.gl.delete_vertex_array(self.ui_vao);
            self.gl.delete_vertex_array(self.quad_vao);
            self.gl.delete_program(self.ui_program);
            self.gl.delete_program(self.quad_program);
        }
    }
}

fn at_least_one(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap_or(NonZeroU32::MIN)
}

fn has_rgba_bytes(img: RgbaImageRef<'_>) -> bool {
    let needed = (img.width as usize)
        .saturating_mul(img.height as usize)
        .saturating_mul(4);
    needed > 0 && img.pixels.len() >= needed
}

fn shader_preamble(gl: &glow::Context) -> &'static str {
    if gl.version().is_embedded {
        "#version 300 es\nprecision highp float;\nprecision highp int;\n"
    } else {
        "#version 330 core\n"
    }
}

/// Compiles and links a vertex and fragment shader pair with `preamble`.
///
/// # Safety
/// The OpenGL context `gl` must be current on the calling thread.
unsafe fn compile_program(
    gl: &glow::Context,
    preamble: &str,
    vert_body: &str,
    frag_body: &str,
) -> Result<glow::Program, String> {
    // SAFETY: caller guarantees `gl` is current.
    unsafe {
        let program = gl.create_program()?;
        for (stage, body) in [
            (glow::VERTEX_SHADER, vert_body),
            (glow::FRAGMENT_SHADER, frag_body),
        ] {
            let shader = gl.create_shader(stage)?;
            gl.shader_source(shader, &format!("{preamble}{body}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                gl.delete_program(program);
                return Err(format!("OpenGL shader compilation failed: {log}"));
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("OpenGL program link failed: {log}"));
        }
        Ok(program)
    }
}

/// Creates a clamped linear `TEXTURE_2D` handle for video, still overlay, or hover chrome layers.
///
/// # Safety
/// The OpenGL context `gl` must be current on the calling thread.
unsafe fn create_linear_rgba_texture(gl: &glow::Context) -> Result<glow::Texture, String> {
    // SAFETY: caller guarantees `gl` is current.
    unsafe {
        let tex = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
        Ok(tex)
    }
}

/// Uploads tightly packed straight-RGBA8 pixels into `tex`, reusing existing GPU storage via
/// `tex_sub_image_2d` whenever `(width, height)` matches `cached_size`.
///
/// # Safety
/// The OpenGL context `gl` must be current on the calling thread.
unsafe fn upload_rgba_texture(
    gl: &glow::Context,
    tex: glow::Texture,
    cached_size: &mut (u32, u32),
    width: u32,
    height: u32,
    pixels: &[u8],
) {
    let needed = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if needed == 0 || pixels.len() < needed {
        return;
    }
    let w_i32 = i32::try_from(width).unwrap_or(0);
    let h_i32 = i32::try_from(height).unwrap_or(0);
    if w_i32 <= 0 || h_i32 <= 0 {
        return;
    }
    // SAFETY: caller guarantees `gl` is current.
    unsafe {
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        if *cached_size == (width, height) {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w_i32,
                h_i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&pixels[..needed])),
            );
        } else {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w_i32,
                h_i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&pixels[..needed])),
            );
            *cached_size = (width, height);
        }
    }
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
        assert_eq!(UI_ATTRIBS, [(0, 0), (1, 16), (2, 32), (3, 48), (4, 64)]);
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
    fn software_gl_renderer_detection_identifies_cpu_drivers_only() {
        assert!(is_software_gl_renderer("llvmpipe (LLVM 18.1.3, 256 bits)"));
        assert!(is_software_gl_renderer("Mesa softpipe"));
        assert!(is_software_gl_renderer("Google SwiftShader"));
        assert!(is_software_gl_renderer("Microsoft Basic Render Driver"));
        assert!(is_software_gl_renderer("swrast"));

        assert!(!is_software_gl_renderer(
            "NVIDIA GeForce RTX 4090/PCIe/SSE2"
        ));
        assert!(!is_software_gl_renderer(
            "AMD Radeon RX 7900 XTX (radeonsi)"
        ));
        assert!(!is_software_gl_renderer(
            "Mesa Intel(R) Xe Graphics (TGL GT2)"
        ));
    }
}
