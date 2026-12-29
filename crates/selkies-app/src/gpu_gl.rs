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
//! 1. **Video quad pass**: brings the decoder's picture into a texture ([`video`]) and draws a letterboxed fullscreen quad preserving aspect ratio over a dark `#0B0F19`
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
//! During an active Hub-to-session zoom transition ([`PresentFrame::video_zoom`] is `Some`),
//! [`GlPresenter::present`] reorders composition to `Hub UI -> darkening scrim -> rounded video
//! card` so the live stream (or cached session preview) morphs smoothly out of or back into its
//! originating Hub tile with hardware SDF rounded corners and a subtle shell-accent rim highlight.
//!
//! Software-emulated OpenGL drivers (`llvmpipe`, `softpipe`, `swrast`, `SwiftShader`, and
//! `Microsoft Basic Render`) are rejected during [`GlPresenter::new`] so [`crate::desktop`]
//! transparently falls back to its pure-CPU `softbuffer` presenter without software GL overhead.

#[cfg(target_os = "android")]
mod card_android;
#[cfg(target_os = "linux")]
mod card_linux;
#[cfg(windows)]
mod card_windows;
mod reset;
mod video;

use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::{offset_of, size_of_val};
use std::num::NonZeroU32;
use std::sync::Arc;

use glow::HasContext;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{
    ContextApi, ContextAttributesBuilder, PossiblyCurrentContext, Robustness, Version,
};
use glutin::display::{AsRawDisplay as _, GetGlDisplay, RawDisplay};
use glutin::prelude::*;
use glutin::surface::{Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use glutin_winit::{ApiPreference, DisplayBuilder};
use raw_window_handle::HasWindowHandle;
use selkies_client_core::chop::ChopMask;
use selkies_client_core::monitors::ViewportRect;
use selkies_ui::batch::{UiFrame, UiInstance, UiTextureFormat, UiTextureId, UiTextureUpload};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

use crate::canvas::Draws;
use crate::chrome::RgbaImageRef;
use crate::gpu::{
    CANVAS_CLEAR_RGBA, LoweredUiFrame, PresentFrame, QuadDrawStyle, StillSource, UI_INSTANCE_BYTES,
    VideoSource, VideoZoomState, ZoomedCard, compute_cover_uv, env_disables_gl, has_rgba_bytes,
    logical_clip_to_gl_scissor, lower_over,
};
#[cfg(target_os = "linux")]
use crate::screen_x11::Screen;
use reset::Reset;
use video::Video;

/// Attribute locations and byte offsets matching the 80-byte [`UiInstance`] layout.
const UI_ATTRIBS: [(u32, usize); 5] = [
    (0, offset_of!(UiInstance, rect)),
    (1, offset_of!(UiInstance, uv)),
    (2, offset_of!(UiInstance, color0)),
    (3, offset_of!(UiInstance, color1)),
    (4, offset_of!(UiInstance, params)),
];

/// Textured screen-space quad vertex shader shared by video, still overlay, scrim, and hover chrome.
const QUAD_VERT_BODY: &str = r"
uniform vec2 u_fb_size;
uniform vec4 u_dst_rect;
uniform vec4 u_uv_rect;

out vec2 v_uv;
out vec2 v_local;

void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    vec2 pos = u_dst_rect.xy + corner * u_dst_rect.zw;
    vec2 ndc = (pos / max(u_fb_size, vec2(1.0))) * 2.0 - 1.0;
    gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
    v_local = corner;
    v_uv = mix(u_uv_rect.xy, u_uv_rect.zw, corner);
}
";

/// Textured screen-space quad fragment shader supporting opaque video, straight-alpha layers,
/// solid darkening scrims, and optional SDF rounded-corner clipping with an anti-aliased rim glow.
const QUAD_FRAG_BODY: &str = r"
uniform sampler2D u_tex;
uniform float u_force_opaque;
uniform vec2 u_rect_size;
uniform float u_corner_radius;
uniform float u_opacity;
uniform vec4 u_border_color;
uniform float u_border_width;
uniform vec4 u_solid_color;

in vec2 v_uv;
in vec2 v_local;

out vec4 frag_color;

float quad_sdf_rounded_box(vec2 p, vec2 half_size, float radius) {
    float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(p) - half_size + vec2(r);
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

void main() {
    vec4 base;
    if (u_solid_color.a > 0.0) {
        base = u_solid_color;
    } else {
        vec4 sampled = texture(u_tex, v_uv);
        base = vec4(sampled.rgb, mix(sampled.a, 1.0, u_force_opaque));
    }

    vec3 rgb = base.rgb;
    float alpha = base.a * clamp(u_opacity, 0.0, 1.0);
    float edge_cov = 1.0;

    if (u_corner_radius > 0.001 || u_border_width > 0.001) {
        vec2 size = max(u_rect_size, vec2(1.0));
        vec2 half_size = size * 0.5;
        vec2 p = (v_local - 0.5) * size;
        float d = quad_sdf_rounded_box(p, half_size, u_corner_radius);
        float aa = max(fwidth(d), 0.75);
        edge_cov = clamp(0.5 - d / aa, 0.0, 1.0);
        if (edge_cov <= 0.001) discard;

        if (u_border_width > 0.001 && u_border_color.a > 0.001) {
            float inner_cov = clamp(0.5 - (d + u_border_width) / aa, 0.0, 1.0);
            float rim = clamp(edge_cov - inner_cov, 0.0, 1.0) * u_border_color.a;
            rgb = mix(rgb, u_border_color.rgb, rim);
        }
    }

    frag_color = vec4(rgb, alpha * edge_cov);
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
    // Edges are smoothed over a pixel of the screen, whichever its scale.
    float pixel = fwidth(v_pos.x);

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
            float aa = max(fwidth(d), 0.75 * pixel);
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
        float aa = max(fwidth(dist), 0.75 * pixel);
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
    float aa = max(fwidth(d), 0.75 * pixel);
    vec4 col = eval_grad(v_uv_raw.x, v_local, v_color0, v_color1);

    float cov = stroke > 0.0
        ? clamp(0.5 - max(d, -(d + stroke)) / aa, 0.0, 1.0)
        : clamp(0.5 - d / aa, 0.0, 1.0);
    float alpha = col.a * cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(col.rgb * alpha, alpha);
}
";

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

/// Cached GPU texture entry owned by the instanced UI pipeline.
struct UiGlTexture {
    handle: glow::Texture,
    width: u32,
    height: u32,
    has_mipmaps: bool,
}

/// Cached uniform locations for the shared screen-space quad program.
struct QuadUniforms {
    fb_size: Option<glow::UniformLocation>,
    dst_rect: Option<glow::UniformLocation>,
    uv_rect: Option<glow::UniformLocation>,
    tex: Option<glow::UniformLocation>,
    force_opaque: Option<glow::UniformLocation>,
    rect_size: Option<glow::UniformLocation>,
    corner_radius: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
    border_color: Option<glow::UniformLocation>,
    border_width: Option<glow::UniformLocation>,
    solid_color: Option<glow::UniformLocation>,
}

/// Hardware-accelerated OpenGL / OpenGL ES window presenter hosting video blitting, lossless still
/// overlay blending, six-kind instanced `selkies-ui` rendering, and floating hover chrome.
pub struct GlPresenter {
    gl: glow::Context,
    renderer_name: String,
    version_string: String,
    surface_size: (u32, u32),
    /// The size changed since the last frame, which is to be drawn once more.
    was_resized: bool,
    quad_program: glow::Program,
    quad_uniforms: QuadUniforms,
    quad_vao: glow::VertexArray,
    video: Video,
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
    read_fbo: Option<glow::Framebuffer>,
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    reset: Reset,
    #[cfg(target_os = "linux")]
    screen: Option<Screen>,
    /// Whether frames come with the screen's turns.
    #[cfg(target_os = "linux")]
    whole: bool,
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
        // Only EGL takes a picture from the decoders of Intel's and AMD's cards; Windows would find
        // another program's.
        let preference = if cfg!(target_os = "linux") {
            ApiPreference::PreferEgl
        } else {
            ApiPreference::FallbackEgl
        };
        let (maybe_window, gl_config) = DisplayBuilder::new()
            .with_preference(preference)
            .with_window_attributes(Some(attrs))
            .build(event_loop, template, |configs| {
                configs
                    .reduce(|best, cfg| {
                        let best_alpha = best.supports_transparency().unwrap_or(false);
                        let cfg_alpha = cfg.supports_transparency().unwrap_or(false);
                        if (cfg_alpha && !best_alpha)
                            || (cfg_alpha == best_alpha && cfg.num_samples() < best.num_samples())
                        {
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
            .with_context_api(ContextApi::OpenGl(Some(Version::new(3, 3))));
        // One that says so when the card is reset, which others go on without a word after.
        let gl_33_told = gl_33_core
            .clone()
            .with_robustness(Robustness::RobustLoseContextOnReset)
            .build(Some(raw_handle));
        let gl_33_core = gl_33_core.build(Some(raw_handle));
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
                .create_context(&gl_config, &gl_33_told)
                .or_else(|_| display.create_context(&gl_config, &gl_33_core))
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

        // Where no driver is installed Windows has an OpenGL 1.1 of its own, without shaders. An
        // Android without a graphics chip is an emulator, whose OpenGL is as good as the processor.
        let refused = if gl.version().major < 3 {
            Some("is older than 3.0")
        } else if is_software_gl_renderer(&renderer_name) && !cfg!(target_os = "android") {
            Some("is the processor's")
        } else {
            None
        };
        if let Some(why) = refused {
            // The surface leaves the window to whoever draws to it next only once nothing uses it.
            let _ = context.make_not_current();
            return Err(format!("OpenGL {version_string} of {renderer_name} {why}"));
        }

        let egl = match display.raw_display() {
            RawDisplay::Egl(display) => Some(display),
            #[cfg(not(target_os = "android"))]
            _ => None,
        };
        let find = |name: &CStr| display.get_proc_address(name);
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `context` is current on this thread.
            let vendor = unsafe { gl.get_parameter_string(glow::VENDOR) };
            card_linux::tell_card(&vendor, egl, &find);
        }

        let reset = Reset::of(&gl, find);
        let preamble = shader_preamble(&gl);

        // SAFETY: `context` is current on this thread; all created objects are owned and deleted
        // in `Drop` (or on early initialization error).
        let (
            quad_program,
            quad_uniforms,
            quad_vao,
            video,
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

            let quad_uniforms = QuadUniforms {
                fb_size: gl.get_uniform_location(quad_program, "u_fb_size"),
                dst_rect: gl.get_uniform_location(quad_program, "u_dst_rect"),
                uv_rect: gl.get_uniform_location(quad_program, "u_uv_rect"),
                tex: gl.get_uniform_location(quad_program, "u_tex"),
                force_opaque: gl.get_uniform_location(quad_program, "u_force_opaque"),
                rect_size: gl.get_uniform_location(quad_program, "u_rect_size"),
                corner_radius: gl.get_uniform_location(quad_program, "u_corner_radius"),
                opacity: gl.get_uniform_location(quad_program, "u_opacity"),
                border_color: gl.get_uniform_location(quad_program, "u_border_color"),
                border_width: gl.get_uniform_location(quad_program, "u_border_width"),
                solid_color: gl.get_uniform_location(quad_program, "u_solid_color"),
            };

            let ui_viewport_loc = gl.get_uniform_location(ui_program, "u_viewport");
            let ui_tex_loc = gl.get_uniform_location(ui_program, "u_tex");

            let quad_vao = gl.create_vertex_array()?;
            let video = Video::new(&gl, egl, &find)?;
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
                quad_uniforms,
                quad_vao,
                video,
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
            was_resized: false,
            quad_program,
            quad_uniforms,
            quad_vao,
            video,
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
            read_fbo: None,
            surface,
            context,
            reset,
            #[cfg(target_os = "linux")]
            screen: None,
            #[cfg(target_os = "linux")]
            whole: false,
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

    /// Reads back a thin horizontal RGBA8 strip `[y_start, y_start + strip_height)` from the
    /// latest decoded GPU video texture into `out_rgba`.
    ///
    /// Used on Wayland `zwlr_layer_shell_v1` hosts to present the remote desktop bar inside its
    /// dedicated reserved workarea surface without forcing full-frame CPU readback.
    pub fn read_video_strip_rgba(
        &mut self,
        y_start: u32,
        strip_height: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        let (tex_w, tex_h) = self.video.target.size;
        if tex_w == 0 || tex_h == 0 || strip_height == 0 || y_start >= tex_h {
            return None;
        }
        let h = strip_height.min(tex_h - y_start);
        let needed = (tex_w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if self.ensure_current().is_err() {
            return None;
        }
        out_rgba.resize(needed, 0);
        // SAFETY: `self.ensure_current()` succeeded and `out_rgba` has `tex_w * h * 4` bytes.
        unsafe {
            let fbo = match self.read_fbo {
                Some(fbo) => fbo,
                None => {
                    let created = self.gl.create_framebuffer().ok()?;
                    self.read_fbo = Some(created);
                    created
                }
            };
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            self.gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.video.target.texture),
                0,
            );
            let complete = self.gl.check_framebuffer_status(glow::READ_FRAMEBUFFER)
                == glow::FRAMEBUFFER_COMPLETE;
            if complete {
                self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
                self.gl.read_pixels(
                    0,
                    i32::try_from(y_start).ok()?,
                    i32::try_from(tex_w).ok()?,
                    i32::try_from(h).ok()?,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(out_rgba.as_mut_slice())),
                );
            }
            self.gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                None,
                0,
            );
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            if !complete {
                return None;
            }
        }
        Some((tex_w, h))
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
            self.was_resized = true;
        }
    }

    /// Renders video, optional still-screen overlay, optional six-kind [`UiFrame`], and optional
    /// hover chrome bar directly on the GPU, then swaps buffers.
    pub fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        if frame.fb_width == 0 || frame.fb_height == 0 {
            return Ok(());
        }
        self.ensure_current()?;

        let nw = at_least_one(frame.fb_width);
        let nh = at_least_one(frame.fb_height);
        if self.surface_size != (nw.get(), nh.get()) {
            self.surface.resize(&self.context, nw, nh);
            self.surface_size = (nw.get(), nh.get());
            self.was_resized = true;
        }

        let fb_w = i32::try_from(frame.fb_width).unwrap_or(i32::MAX);
        let fb_h = i32::try_from(frame.fb_height).unwrap_or(i32::MAX);

        // SAFETY: `self.ensure_current()` guaranteed the GL context is current on this thread and
        // all texture, buffer, VAO, and program handles were created in this context.
        unsafe {
            let has_video = frame.video.is_some_and(|video| self.take_video(video));
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, fb_w, fb_h);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::DEPTH_TEST);
            self.gl.disable(glow::CULL_FACE);
            let clear = if frame.chop_mask.is_some() {
                [0.0, 0.0, 0.0, 0.0]
            } else {
                CANVAS_CLEAR_RGBA
            };
            self.gl.clear_color(clear[0], clear[1], clear[2], clear[3]);
            self.gl.clear(glow::COLOR_BUFFER_BIT);

            if let Some(zoom) = frame.video_zoom {
                // Pass 1: Render the fading/blooming themed Hub UI first behind the zooming card.
                if let Some(ui) = frame.ui_frame {
                    self.draw_ui_frame(
                        ui,
                        (frame.logical_width, frame.logical_height),
                        (frame.fb_width, frame.fb_height),
                    );
                }

                // Pass 2: Fullscreen darkening scrim between the Hub and the zooming video card.
                let scrim_alpha = zoom.clamped_scrim_alpha();
                if scrim_alpha > 0.001 {
                    self.gl.disable(glow::SCISSOR_TEST);
                    self.gl.enable(glow::BLEND);
                    self.gl.blend_func_separate(
                        glow::SRC_ALPHA,
                        glow::ONE_MINUS_SRC_ALPHA,
                        glow::ZERO,
                        glow::ONE,
                    );
                    self.draw_quad(
                        None,
                        [0.0, 0.0, frame.fb_width as f32, frame.fb_height as f32],
                        frame.fb_width,
                        frame.fb_height,
                        QuadDrawStyle {
                            solid_color: [0.02, 0.03, 0.06, scrim_alpha],
                            ..QuadDrawStyle::default()
                        },
                    );
                }

                // Pass 3: Rounded-corner live GPU video (or preview) card with accent rim glow.
                self.draw_zoomed_video_card(
                    zoom,
                    has_video,
                    frame.still_overlay,
                    (frame.logical_width, frame.logical_height),
                    (frame.fb_width, frame.fb_height),
                );
            } else {
                // Standard 4-pass order: Video -> Still -> In-session UI -> Hover Chrome.
                self.draw_video_and_still(
                    has_video,
                    frame.still_overlay,
                    frame.chop_mask,
                    frame.chop_crop_y,
                    frame.fb_width,
                    frame.fb_height,
                );

                if let Some(ui) = frame.ui_frame {
                    self.draw_ui_frame(
                        ui,
                        (frame.logical_width, frame.logical_height),
                        (frame.fb_width, frame.fb_height),
                    );
                }
            }

            // Optional top-edge hover chrome bar GPU pass.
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
            .map_err(|err| format!("OpenGL swap_buffers failed: {err}"))?;
        self.reset.check()?;
        if std::mem::take(&mut self.was_resized) {
            // A driver may hear of a window's size as it swaps, and have drawn this frame into the
            // old one. Where nothing moves no other frame would follow.
            self.window.request_redraw();
        }
        #[cfg(target_os = "linux")]
        if let Some(screen) = self.screen.as_mut().filter(|_| self.whole) {
            screen.drawn();
        }
        Ok(())
    }

    fn ensure_current(&self) -> Result<(), String> {
        if self.context.is_current() {
            return Ok(());
        }
        self.context
            .make_current(&self.surface)
            .map_err(|err| format!("failed to make OpenGL context current: {err}"))
    }

    /// Uploads and draws the rounded-corner zooming video card (or dark accented placeholder card
    /// when no video or preview texture is available yet) during a Hub-to-session zoom transition.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_zoomed_video_card(
        &mut self,
        zoom: VideoZoomState,
        has_video: bool,
        still_overlay: Option<StillSource<'_>>,
        logical_size: (u32, u32),
        fb_size: (u32, u32),
    ) {
        let Some(card) = zoom.card(logical_size, fb_size) else {
            return;
        };
        let ZoomedCard {
            dst_rect,
            corner_radius,
            opacity,
            accent,
            border_width,
        } = card;

        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.enable(glow::BLEND);
            self.gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ZERO,
                glow::ONE,
            );

            if has_video {
                let (width, height) = self.video.target.size;
                let uv_rect = compute_cover_uv(dst_rect[2], dst_rect[3], width, height);
                let has_still = self.prepare_still_texture(still_overlay);
                let video_border_w = if has_still { 0.0 } else { border_width };
                self.draw_quad(
                    Some(self.video.target.texture),
                    dst_rect,
                    fb_size.0,
                    fb_size.1,
                    QuadDrawStyle {
                        uv_rect,
                        force_opaque: true,
                        corner_radius,
                        opacity,
                        border_color: accent,
                        border_width: video_border_w,
                        solid_color: [0.0; 4],
                    },
                );

                if has_still {
                    self.draw_quad(
                        Some(self.still_tex),
                        dst_rect,
                        fb_size.0,
                        fb_size.1,
                        QuadDrawStyle {
                            uv_rect,
                            force_opaque: false,
                            corner_radius,
                            opacity,
                            border_color: accent,
                            border_width,
                            solid_color: [0.0; 4],
                        },
                    );
                }
            } else {
                self.draw_quad(
                    None,
                    dst_rect,
                    fb_size.0,
                    fb_size.1,
                    QuadDrawStyle {
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        force_opaque: true,
                        corner_radius,
                        opacity,
                        border_color: accent,
                        border_width,
                        solid_color: CANVAS_CLEAR_RGBA,
                    },
                );
            }
        }
    }

    /// Brings the session's picture into its texture; returns whether there is one.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn take_video(&mut self, video: VideoSource<'_>) -> bool {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            match video {
                VideoSource::Frame(frame) => self.video.show(&self.gl, frame),
                VideoSource::Preview(small) if has_rgba_bytes(small) => {
                    let (width, height) = (small.width, small.height);
                    self.video.show_rgba(&self.gl, width, height, small.pixels);
                }
                VideoSource::Preview(_) => return false,
            }
        }
        self.video.target.size.0 > 0 && self.video.target.size.1 > 0
    }

    /// Uploads the active lossless PNG still-screen overlay into `self.still_tex` when dirty,
    /// returning `true` if a valid still texture is ready to blend.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn prepare_still_texture(&mut self, still_overlay: Option<StillSource<'_>>) -> bool {
        let still = match still_overlay {
            Some(StillSource::New(still)) => still,
            Some(StillSource::Kept) => return self.still_last_stamp.is_some(),
            None => return false,
        };
        if !still.has_active_overlay() {
            return false;
        }
        let (sw, sh) = still.dimensions();
        if sw == 0 || sh == 0 {
            return false;
        }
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
                // SAFETY: caller guarantees `self.gl` context is current.
                unsafe {
                    upload_rgba_texture(
                        &self.gl,
                        self.still_tex,
                        &mut self.still_tex_size,
                        sw,
                        sh,
                        &self.still_rgba_scratch,
                    );
                }
                self.still_last_stamp = Some(stamp);
                self.still_last_active_count = active_count;
            }
        }
        self.still_tex_size.0 > 0 && self.still_tex_size.1 > 0
    }

    /// Draws the letterboxed video frame and optional still-screen overlay.
    ///
    /// When `chop_mask` is `Some`, only the disjoint Y-X banded rectangles inside the mask are
    /// blitted from the video and still textures so the rest of the transparent window remains
    /// clear (`alpha = 0`).
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_video_and_still(
        &mut self,
        has_video: bool,
        still_overlay: Option<StillSource<'_>>,
        chop_mask: Option<&ChopMask>,
        chop_crop_y: Option<(u32, u32)>,
        fb_width: u32,
        fb_height: u32,
    ) {
        if !has_video {
            return;
        }
        let (width, height) = self.video.target.size;
        let crop = chop_crop_y
            .filter(|&(y0, y1)| y1 > y0 && y0 < height)
            .map(|(y0, y1)| (y0, y1.min(height)));
        let eff_h = crop.map_or(height, |(y0, y1)| y1 - y0).max(1);
        let vp = ViewportRect::fit_aspect(fb_width as f32, fb_height as f32, width, eff_h);
        let dst_rect = [vp.origin_x, vp.origin_y, vp.width, vp.height];

        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            let has_still = self.prepare_still_texture(still_overlay);
            if let Some(mask) = chop_mask {
                let mw = f32::from(mask.width().max(1));
                let mh = f32::from(mask.height().max(1));
                let (cy0, cy1) = crop.map_or((0.0, mh), |(y0, y1)| {
                    let sy = mh / (height.max(1) as f32);
                    ((y0 as f32) * sy, (y1 as f32) * sy)
                });
                let crop_span = (cy1 - cy0).max(1.0);
                self.gl.disable(glow::BLEND);
                for rect in mask.iter_rects() {
                    let ry0 = f32::from(rect.y).max(cy0);
                    let ry1 = f32::from(rect.y.saturating_add(rect.h)).min(cy1);
                    if ry1 <= ry0 {
                        continue;
                    }
                    let u0 = f32::from(rect.x) / mw;
                    let v0 = ry0 / mh;
                    let u1 = f32::from(rect.x.saturating_add(rect.w)) / mw;
                    let v1 = ry1 / mh;
                    let dy0 = (ry0 - cy0) / crop_span;
                    let dy1 = (ry1 - cy0) / crop_span;
                    let sub_dst = [
                        vp.origin_x + u0 * vp.width,
                        vp.origin_y + dy0 * vp.height,
                        (u1 - u0) * vp.width,
                        (dy1 - dy0) * vp.height,
                    ];
                    self.draw_quad(
                        Some(self.video.target.texture),
                        sub_dst,
                        fb_width,
                        fb_height,
                        QuadDrawStyle {
                            uv_rect: [u0, v0, u1, v1],
                            force_opaque: true,
                            ..QuadDrawStyle::default()
                        },
                    );
                }
                if has_still {
                    self.gl.enable(glow::BLEND);
                    self.gl.blend_func_separate(
                        glow::SRC_ALPHA,
                        glow::ONE_MINUS_SRC_ALPHA,
                        glow::ZERO,
                        glow::ONE,
                    );
                    for rect in mask.iter_rects() {
                        let ry0 = f32::from(rect.y).max(cy0);
                        let ry1 = f32::from(rect.y.saturating_add(rect.h)).min(cy1);
                        if ry1 <= ry0 {
                            continue;
                        }
                        let u0 = f32::from(rect.x) / mw;
                        let v0 = ry0 / mh;
                        let u1 = f32::from(rect.x.saturating_add(rect.w)) / mw;
                        let v1 = ry1 / mh;
                        let dy0 = (ry0 - cy0) / crop_span;
                        let dy1 = (ry1 - cy0) / crop_span;
                        let sub_dst = [
                            vp.origin_x + u0 * vp.width,
                            vp.origin_y + dy0 * vp.height,
                            (u1 - u0) * vp.width,
                            (dy1 - dy0) * vp.height,
                        ];
                        self.draw_quad(
                            Some(self.still_tex),
                            sub_dst,
                            fb_width,
                            fb_height,
                            QuadDrawStyle {
                                uv_rect: [u0, v0, u1, v1],
                                force_opaque: false,
                                ..QuadDrawStyle::default()
                            },
                        );
                    }
                }
                return;
            }

            self.gl.disable(glow::BLEND);
            self.draw_textured_quad(
                self.video.target.texture,
                dst_rect,
                fb_width,
                fb_height,
                true,
            );

            if has_still {
                self.gl.enable(glow::BLEND);
                self.gl.blend_func_separate(
                    glow::SRC_ALPHA,
                    glow::ONE_MINUS_SRC_ALPHA,
                    glow::ZERO,
                    glow::ONE,
                );
                self.draw_textured_quad(self.still_tex, dst_rect, fb_width, fb_height, false);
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
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            );
            self.draw_textured_quad(
                self.chrome_tex,
                // The window may have changed since the bar was made for its width, and what is at
                // the bar's end is to stay in sight.
                [0.0, 0.0, fb_width as f32, chrome.height as f32],
                fb_width,
                fb_height,
                false,
            );
        }
    }

    /// Issues one unrounded screen-space textured quad draw call.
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
            self.draw_quad(
                Some(tex),
                dst_rect,
                fb_width,
                fb_height,
                QuadDrawStyle {
                    force_opaque,
                    ..QuadDrawStyle::default()
                },
            );
        }
    }

    /// Issues one screen-space quad draw call with optional texture, UV crop, rounded-corner SDF
    /// clipping, rim highlight, or solid scrim color.
    ///
    /// # Safety
    /// The OpenGL context owned by `self` must be current on the calling thread.
    unsafe fn draw_quad(
        &self,
        tex: Option<glow::Texture>,
        dst_rect: [f32; 4],
        fb_width: u32,
        fb_height: u32,
        style: QuadDrawStyle,
    ) {
        // SAFETY: caller guarantees `self.gl` context is current.
        unsafe {
            self.gl.use_program(Some(self.quad_program));
            self.gl.uniform_2_f32(
                self.quad_uniforms.fb_size.as_ref(),
                fb_width as f32,
                fb_height as f32,
            );
            self.gl.uniform_4_f32(
                self.quad_uniforms.dst_rect.as_ref(),
                dst_rect[0],
                dst_rect[1],
                dst_rect[2],
                dst_rect[3],
            );
            self.gl.uniform_4_f32(
                self.quad_uniforms.uv_rect.as_ref(),
                style.uv_rect[0],
                style.uv_rect[1],
                style.uv_rect[2],
                style.uv_rect[3],
            );
            self.gl.uniform_1_i32(self.quad_uniforms.tex.as_ref(), 0);
            self.gl.uniform_1_f32(
                self.quad_uniforms.force_opaque.as_ref(),
                if style.force_opaque { 1.0 } else { 0.0 },
            );
            self.gl.uniform_2_f32(
                self.quad_uniforms.rect_size.as_ref(),
                dst_rect[2],
                dst_rect[3],
            );
            self.gl.uniform_1_f32(
                self.quad_uniforms.corner_radius.as_ref(),
                style.corner_radius,
            );
            self.gl
                .uniform_1_f32(self.quad_uniforms.opacity.as_ref(), style.opacity);
            self.gl.uniform_4_f32(
                self.quad_uniforms.border_color.as_ref(),
                style.border_color[0],
                style.border_color[1],
                style.border_color[2],
                style.border_color[3],
            );
            self.gl
                .uniform_1_f32(self.quad_uniforms.border_width.as_ref(), style.border_width);
            self.gl.uniform_4_f32(
                self.quad_uniforms.solid_color.as_ref(),
                style.solid_color[0],
                style.solid_color[1],
                style.solid_color[2],
                style.solid_color[3],
            );
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, tex);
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

            lower_over(frame, (logical_w, logical_h), &mut self.lowered);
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
            // UI fragment shader outputs premultiplied RGB (`col.rgb * alpha`); accumulate alpha
            // cleanly over both opaque windows and transparent seamless overlays.
            self.gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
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

// SAFETY: a context that is current nowhere may be made so on any thread, with its surface and with
// what was made in it, and the window may be asked its size from every one. The device context of
// Windows is taken back by the thread that got it, which `canvas` sees to.
unsafe impl Draws for GlPresenter {
    fn size(&self) -> Option<(u32, u32)> {
        crate::surface::known_size(&self.window)
    }

    fn take_textures(&mut self, interface: &UiFrame) -> Result<(), String> {
        self.ensure_current()?;
        // SAFETY: the context is current on this thread.
        unsafe { self.apply_ui_texture_ops(interface) };
        Ok(())
    }

    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        Self::present(self, frame)
    }

    fn read_video_strip_rgba(
        &mut self,
        y_start: u32,
        strip_height: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        Self::read_video_strip_rgba(self, y_start, strip_height, out_rgba)
    }

    fn finish(&mut self) {
        if self.ensure_current().is_ok() {
            // SAFETY: the context is current on this thread.
            unsafe { self.gl.finish() };
        }
    }

    #[cfg(target_os = "linux")]
    fn commit_region(&mut self) {
        // There is nothing to commit on an X server.
        if let Ok(asked) = crate::compositor::Asked::of(&self.window)
            && let Err(why) = asked.commit()
        {
            log::debug!(target: "desktop", "the click region does not count: {why}");
        }
    }

    #[cfg(target_os = "linux")]
    fn keep_whole(&mut self) {
        self.screen = Screen::of(&self.window);
    }

    #[cfg(target_os = "linux")]
    fn await_turn(&mut self, due: crate::canvas::Due) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        let whole = !due.at_once && screen.is_bare();
        if whole {
            screen.sleep_before(due);
        }
        if whole != self.whole && self.ensure_current().is_ok() {
            self.whole = whole;
            let interval = if whole {
                SwapInterval::Wait(NonZeroU32::MIN)
            } else {
                SwapInterval::DontWait
            };
            if let Err(why) = self.surface.set_swap_interval(&self.context, interval) {
                log::info!(target: "desktop", "OpenGL does not wait for the screen: {why}");
            }
        }
    }

    fn leave_thread(&self) {
        if self.context.is_current()
            && let Err(why) = self.context.make_not_current_in_place()
        {
            log::warn!(target: "desktop", "OpenGL does not leave its thread: {why}");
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
            self.video.delete(&self.gl);
            self.gl.delete_texture(self.still_tex);
            self.gl.delete_texture(self.chrome_tex);
            if let Some(fbo) = self.read_fbo.take() {
                self.gl.delete_framebuffer(fbo);
            }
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
    fn an_instance_is_five_vectors() {
        assert_eq!(UI_ATTRIBS, [(0, 0), (1, 16), (2, 32), (3, 48), (4, 64)]);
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
