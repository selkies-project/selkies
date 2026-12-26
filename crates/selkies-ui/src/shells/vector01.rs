/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VECTOR-01 shell: Precision Telemetry & Control HUD for Selkies.
//!
//! Renders an anodized-carbon and phosphor-telemetry instrument deck with 45-degree chamfered
//! floating square modules, procedural dot-grid faces, GPU spring animations, and live
//! oscilloscopes:
//! - **Idle (`!state.dashboard_open && open_t <= 0.01`)**: a subtle, low-glare draggable carbon
//!   precision edge notch (`activator`) positioned via [`crate::state::ActivatorState`] so the
//!   live remote desktop stays completely unobstructed. Top/Bottom edges mount a horizontal
//!   `40x12` px notch and Left/Right edges mount a vertical `12x40` px notch flush to the edge;
//!   hovering expands inward via GPU spring into a `162x26` px chamfered telemetry micro-readout
//!   (`SELKIES | 60fps | 12ms`) with a gentle cyan glow, while preserving a touch-safe `>= 48x48`
//!   target inset `>= 8px` inside `safe_rect()` on touch viewports.
//! - **Open on Desktop / Wide (`!metrics.is_mobile() && safe_w >= 900`)**: GPU-animated floating
//!   chamfered square modules inset cleanly from the viewport edges (`12px` margin) whose Top
//!   Instrument Bar (featuring first-class `APPS`, `FILES`, `+DISP`, and live stream toggles),
//!   content-fitted Left Knob Matrix module (with automatic clipped vertical scrolling when a tab
//!   exceeds viewport height), content-fitted Right Telemetry & Scopes module, and compact
//!   center-bottom display-mode pill slide smoothly in from the edges while leaving the open live
//!   desktop between and beneath the modules completely transparent (`alpha == 0`) and interactive
//!   (`HitResult::PassThrough`).
//! - **Open on Mobile & Narrow (`metrics.is_mobile() || safe_w < 900`)**: a sharp chamfered top
//!   header (`brand_title` + quick action buttons `>= 48px` on touch), a pinned 5-tab strip
//!   (`tab:0..4`), and a clipped scrollable body registered as `"shell"` with kinetic velocity,
//!   rubber-band bounce, and a cyan phosphor scrollbar. Portrait phones render a crisp single
//!   column while `metrics.is_phone_landscape()` lays out controls across 2 balanced chamfered
//!   columns.

use crate::contract::{DisplayMode, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{
    ActivatorEdge, GRAB_SHORTCUT_PRESETS, MediaPlayerInfo, RenderableFlags, StatsOverlayMode,
    TelemetrySample, TelemetryTile, UiState,
};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::{ui_kit, widgets};

/// Minimum interactive hit-target extent on touch viewports.
const TOUCH_MIN_PX: f32 = 48.0;

/// Standard horizontal and vertical gutter between sibling interactive elements.
const GAP: f32 = 6.0;

/// Compact gutter used inside dense instrument ribbons and wing toolbars.
const TIGHT_GAP: f32 = 4.0;

/// Outer screen margin in logical pixels around floating wide-viewport instrument modules.
const OUTER_MARGIN: f32 = 12.0;

/// Snug bottom inset below the last rendered control inside floating square modules.
const MODULE_BOTTOM_PAD: f32 = 10.0;

/// Vertical height consumed by a section kicker (`14px`) plus its bottom gap (`3px`).
const KICKER_STEP: f32 = 17.0;

/// Header height of the Left Floating Square Knob Module.
const LEFT_HEADER_H: f32 = 30.0;

/// Safe-area width threshold separating the wide floating modules HUD from the narrow mobile deck.
const WIDE_BREAKPOINT: f32 = 900.0;

/// Frame-budget reference ceiling in milliseconds for the 60 Hz waterfall history chart.
const WATERFALL_MAX_MS: f32 = 25.0;

/// Target 60 Hz frame budget hairline in milliseconds.
const FRAME_BUDGET_MS: f32 = 16.7;

/// Full category tab titles (`tab:0..4`).
const TAB_TITLES: [&str; 5] = ["VIDEO", "DISPLAY", "AUDIO", "TOOLS", "STATS"];

/// Compact category tab titles for narrow wings and portrait phones.
const TAB_SHORT: [&str; 5] = ["VID", "DSP", "AUD", "TLS", "STS"];

/// Resolved dark or light anodized-carbon and phosphor telemetry color tokens.
#[derive(Clone, Copy, Debug)]
struct VectorTheme {
    dark: bool,
    palette: ShellPalette,
    panel_bg: Color,
    panel_header_bg: Color,
    card_bg: Color,
    well_bg: Color,
    row_bg: Color,
    row_focus_bg: Color,
    border_hairline: Color,
    border_strong: Color,
    dot_grid: Color,
    cyan: Color,
    cyan_soft: Color,
    emerald: Color,
    emerald_soft: Color,
    amber: Color,
    magenta: Color,
    magenta_soft: Color,
    violet: Color,
    violet_soft: Color,
    crimson: Color,
    crimson_soft: Color,
    text_primary: Color,
    text_secondary: Color,
    text_muted: Color,
}

impl VectorTheme {
    /// Builds the VECTOR-01 token set for `dark` mode and `translucency` percentage.
    fn new(dark: bool, translucency: u8) -> Self {
        let mode = if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let palette =
            ShellPalette::for_shell(UiShellId::Vector01, mode, translucency_tier(translucency));
        let ga = palette.glass_alpha;
        if dark {
            let panel_bg = Color::hex(0x0c1017).with_alpha(ga);
            let panel_header_bg = Color::hex(0x090c11).with_alpha(ga.saturating_add(16));
            let card_bg = Color::hex(0x10151e).with_alpha(ga.saturating_add(12));
            let well_bg = Color::hex(0x070a0f).with_alpha(244);
            let row_bg = Color::hex(0x131924).with_alpha(ga.saturating_add(16));
            let row_focus_bg = Color::rgba(0, 229, 255, 42).blend_over(Color::hex(0x151c27));
            Self {
                dark: true,
                palette,
                panel_bg,
                panel_header_bg,
                card_bg,
                well_bg,
                row_bg,
                row_focus_bg,
                border_hairline: Color::rgba(148, 163, 184, 52),
                border_strong: Color::rgba(148, 163, 184, 96),
                dot_grid: Color::rgba(148, 163, 184, 24),
                cyan: Color::hex(0x00e5ff),
                cyan_soft: Color::rgba(0, 229, 255, 40),
                emerald: Color::hex(0x10b981),
                emerald_soft: Color::rgba(16, 185, 129, 44),
                amber: Color::hex(0xf59e0b),
                magenta: Color::hex(0xec4899),
                magenta_soft: Color::rgba(236, 72, 153, 46),
                violet: Color::hex(0xa78bfa),
                violet_soft: Color::rgba(139, 92, 246, 46),
                crimson: Color::hex(0xf87171),
                crimson_soft: Color::rgba(239, 68, 68, 52),
                text_primary: palette.text_primary,
                text_secondary: palette.text_secondary,
                text_muted: palette.text_muted,
            }
        } else {
            let row_focus_bg = palette.accent_soft.blend_over(palette.surface_2);
            Self {
                dark: false,
                palette,
                panel_bg: palette.surface_1,
                panel_header_bg: palette.surface_2,
                card_bg: palette.surface_2,
                well_bg: palette.surface_3,
                row_bg: palette.surface_2,
                row_focus_bg,
                border_hairline: palette.border_subtle,
                border_strong: palette.border_strong,
                dot_grid: Color::rgba(15, 23, 42, 22),
                cyan: palette.accent,
                cyan_soft: palette.accent_soft,
                emerald: palette.success,
                emerald_soft: Color::rgba(10, 112, 68, 34),
                amber: palette.warning,
                magenta: palette.danger,
                magenta_soft: Color::rgba(180, 27, 102, 34),
                violet: Color::hex(0x6d28d9),
                violet_soft: Color::rgba(109, 40, 217, 32),
                crimson: Color::hex(0xb91c1c),
                crimson_soft: Color::rgba(185, 28, 28, 34),
                text_primary: palette.text_primary,
                text_secondary: palette.text_secondary,
                text_muted: palette.text_muted,
            }
        }
    }

    /// Returns the opaque composited color of `surface` over the shell backdrop.
    fn opaque(&self, surface: Color) -> Color {
        surface.blend_over(self.palette.bg_canvas)
    }

    /// Returns a contrast-safe ink color over `bg`.
    fn safe_ink(&self, preferred: Color, bg: Color) -> Color {
        if preferred.contrast_ratio(bg) >= 4.5 {
            preferred
        } else {
            widgets::contrast_ink(bg, &self.palette)
        }
    }
}

/// Shared per-frame drawing context threaded through VECTOR-01 render helpers.
struct DrawCtx<'a> {
    state: &'a UiState,
    renderable: RenderableFlags,
    metrics: &'a DisplayMetrics,
    theme: VectorTheme,
    focused_id: Option<&'a str>,
    cond: ConditionalContext,
    open_t: f32,
}

impl DrawCtx<'_> {
    /// Returns the smooth hover intensity (`0.0..=1.0`) for element `id`.
    fn hover_t(&self, canvas: &Canvas, id: &str) -> f32 {
        if canvas.is_gpu() {
            self.state.motion.hover_value(id)
        } else if self.state.hovered_id.as_deref() == Some(id) {
            1.0
        } else {
            0.0
        }
    }

    /// Returns the uppercase application brand name (`"SELKIES"` by default).
    fn brand_upper(&self) -> String {
        self.state.app_title().to_uppercase()
    }
}

/// Visual tone for an instrument push button, chip, or toggle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ButtonTone {
    /// Neutral carbon button.
    Neutral,
    /// Active or accented cyan instrument button.
    Cyan,
    /// Active emerald stream toggle.
    Emerald,
    /// Crimson danger or active recording button.
    Danger,
}

/// Compact button descriptor for horizontal ribbons, docks, and chip strips.
struct ButtonItem<'a> {
    id: String,
    label: String,
    icon: Option<&'a str>,
    role: ElementRole,
    active: bool,
    tone: ButtonTone,
}

/// Descriptor for a draggable Selkies range slider row.
struct SliderRowSpec<'a> {
    id: &'a str,
    setting_key: &'a str,
    label: &'a str,
    value_text: String,
}

/// Descriptor for an animated boolean toggle switch row.
struct ToggleRowSpec<'a> {
    id: &'a str,
    setting_key: &'a str,
    label: &'a str,
    on: bool,
}

/// Resolved vertical card heights for [`draw_telemetry_body`] shared with [`right_module_height`].
#[derive(Clone, Copy, Debug, Default)]
struct TelemetryLayout {
    waterfall_h: f32,
    scopes_h: f32,
    audit_h: f32,
    host_h: f32,
    tiles_h: f32,
    tile_h: f32,
    total_h: f32,
}

/// Renders one complete VECTOR-01 frame onto `canvas` for `state`, `metrics`, and `focused_id`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let safe = metrics.safe_rect();
    if !safe.iter().all(|v| v.is_finite()) || safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }

    let open_t = if canvas.is_gpu() {
        clamp_f32(state.motion.open_spring.current, 0.0, 1.0)
    } else if state.dashboard_open {
        1.0
    } else {
        0.0
    };

    let ctx = DrawCtx {
        state,
        renderable: state.renderable(),
        metrics,
        theme: VectorTheme::new(state.theme_dark, state.translucency),
        focused_id,
        cond: conditional_context(state),
        open_t,
    };

    if !state.dashboard_open && open_t <= 0.01 {
        draw_idle_activator(canvas, &ctx, safe);
        return;
    }

    if !ctx.metrics.is_mobile() && safe[2] >= WIDE_BREAKPOINT {
        draw_wide_perimeter_hud(canvas, &ctx, safe);
    } else {
        draw_mobile_deck(canvas, &ctx, safe);
    }
}

/// Maps percentage translucency (`0..=100`) to a [`Translucency`] tier.
const fn translucency_tier(pct: u8) -> Translucency {
    if pct >= 96 {
        Translucency::Opaque
    } else if pct >= 86 {
        Translucency::Subtle
    } else if pct >= 70 {
        Translucency::Balanced
    } else {
        Translucency::Airy
    }
}

/// Renders the subtle draggable dark-carbon precision edge notch when idle.
///
/// Desktop resting size adapts to the anchored edge so zero remote desktop area is obstructed:
/// `40x12` px horizontal flush on Top/Bottom/Free edges, and `12x40` px vertical flush on
/// Left/Right edges. At rest it stays low-glare with a thin muted cyan accent line and tiny LED
/// (zero bloom); pointer hover or focus adds a gentle cyan glow and smoothly expands inward via
/// GPU spring into a `162x26` px chamfered micro-readout (`SELKIES | 60fps | 12ms`). Touch
/// viewports always preserve a `>= 48x48` px target inside `safe`.
fn draw_idle_activator(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let focused = ctx.focused_id == Some("activator");
    let hover_t = if is_touch || ctx.state.activator.dragging {
        0.0
    } else if canvas.is_gpu() {
        clamp_f32(ctx.state.motion.activator_hover.current, 0.0, 1.0)
    } else if ctx.state.hovered_id.as_deref() == Some("activator") {
        1.0
    } else {
        0.0
    };

    let (xf, yf, edge) = ctx.state.activator.effective_position(UiShellId::Vector01);
    let vertical_edge = matches!(edge, ActivatorEdge::Left | ActivatorEdge::Right);

    let (w, h) = if is_touch {
        let base_w = TOUCH_MIN_PX.min(safe[2]);
        let base_h = TOUCH_MIN_PX.min(safe[3]);
        let exp_w = 162.0_f32.min(safe[2]).max(base_w);
        (
            clamp_f32(base_w + (exp_w - base_w) * hover_t, base_w, safe[2]),
            base_h,
        )
    } else if vertical_edge {
        let rest_w = 12.0_f32.min(safe[2]);
        let rest_h = 40.0_f32.min(safe[3]);
        let exp_w = 162.0_f32.min(safe[2]);
        let exp_h = 26.0_f32.min(safe[3]);
        (
            clamp_f32(rest_w + (exp_w - rest_w) * hover_t, 1.0, safe[2]),
            clamp_f32(rest_h + (exp_h - rest_h) * hover_t, 1.0, safe[3]),
        )
    } else {
        let rest_w = 40.0_f32.min(safe[2]);
        let rest_h = 12.0_f32.min(safe[3]);
        let exp_w = 162.0_f32.min(safe[2]);
        let exp_h = 26.0_f32.min(safe[3]);
        (
            clamp_f32(rest_w + (exp_w - rest_w) * hover_t, 1.0, safe[2]),
            clamp_f32(rest_h + (exp_h - rest_h) * hover_t, 1.0, safe[3]),
        )
    };

    let margin_x = if is_touch {
        8.0_f32.min(((safe[2] - w) * 0.5).max(0.0))
    } else if vertical_edge {
        0.0
    } else {
        2.0_f32.min(((safe[2] - w) * 0.5).max(0.0))
    };
    let margin_y = if is_touch {
        8.0_f32.min(((safe[3] - h) * 0.5).max(0.0))
    } else if vertical_edge {
        2.0_f32.min(((safe[3] - h) * 0.5).max(0.0))
    } else {
        0.0
    };

    let cx = safe[0] + clamp_f32(xf, 0.0, 1.0) * safe[2];
    let cy = safe[1] + clamp_f32(yf, 0.0, 1.0) * safe[3];
    let min_x = safe[0] + margin_x;
    let max_x = (safe[0] + safe[2] - w - margin_x).max(min_x);
    let min_y = safe[1] + margin_y;
    let max_y = (safe[1] + safe[3] - h - margin_y).max(min_y);

    let (x, y) = match edge {
        ActivatorEdge::Top => (clamp_f32(cx - w * 0.5, min_x, max_x), min_y),
        ActivatorEdge::Bottom => (clamp_f32(cx - w * 0.5, min_x, max_x), max_y),
        ActivatorEdge::Left => (min_x, clamp_f32(cy - h * 0.5, min_y, max_y)),
        ActivatorEdge::Right => (max_x, clamp_f32(cy - h * 0.5, min_y, max_y)),
        ActivatorEdge::Free => (
            clamp_f32(cx - w * 0.5, min_x, max_x),
            clamp_f32(cy - h * 0.5, min_y, max_y),
        ),
    };
    let rect = [x, y, w, h];
    let vis = if ctx.state.activator.auto_hide && !ctx.state.activator.dragging {
        ctx.state.activator.visibility.clamp(0.0, 1.0)
    } else {
        1.0
    };

    let rest_fill = if theme.dark {
        Color::hex(0x0a0d13).with_alpha(228)
    } else {
        theme.panel_header_bg
    };
    let bg_fill_raw = rest_fill.lerp(theme.card_bg, hover_t * 0.55);
    let bg_opaque = theme.opaque(bg_fill_raw);
    let brand = ctx.brand_upper();
    let fps = live_fps(ctx.state);
    let rtt = live_rtt(ctx.state);
    let readout = if ctx.state.recording.active {
        format!("{brand} | REC {}s", ctx.state.recording.elapsed_secs)
    } else {
        format!("{brand} | {fps:.0}fps | {rtt:.0}ms")
    };
    let ink_raw = theme.safe_ink(theme.cyan, bg_opaque);

    canvas.begin_region(RegionKind::Osd, "Selkies Activator", rect);

    if vis > 0.01 {
        let scale_a = |a: u8| ((f32::from(a) * vis).round().clamp(0.0, 255.0)) as u8;
        let paint_rect = if is_touch && hover_t < 0.25 {
            let (pw, ph) = if vertical_edge {
                (22.0_f32.min(rect[2]), 34.0_f32.min(rect[3]))
            } else {
                (34.0_f32.min(rect[2]), 22.0_f32.min(rect[3]))
            };
            let px = match edge {
                ActivatorEdge::Left => rect[0],
                ActivatorEdge::Right => rect[0] + rect[2] - pw,
                _ => rect[0] + (rect[2] - pw) * 0.5,
            };
            let py = match edge {
                ActivatorEdge::Top => rect[1],
                ActivatorEdge::Bottom => rect[1] + rect[3] - ph,
                _ => rect[1] + (rect[3] - ph) * 0.5,
            };
            [px, py, pw, ph]
        } else {
            rect
        };
        let cut = if paint_rect[3] >= 22.0 && paint_rect[2] >= 22.0 {
            4.0
        } else {
            2.5
        };
        let bg_fill = bg_fill_raw.with_alpha(scale_a(bg_fill_raw.a));
        let ink = ink_raw.with_alpha(scale_a(ink_raw.a));

        // Zero bright bloom at rest: gentle cyan glow appears ONLY on hover or keyboard focus.
        if canvas.is_gpu() && (focused || hover_t > 0.05) {
            let glow_alpha = scale_a(if focused {
                92
            } else {
                clamp_f32((58.0 * hover_t).round(), 0.0, 255.0) as u8
            });
            let glow_spread = if focused { 6.0 } else { 3.5 + 3.5 * hover_t };
            canvas.focus_glow(
                paint_rect,
                cut,
                glow_spread,
                theme.cyan.with_alpha(glow_alpha),
            );
        }

        canvas.chamfer_rect(paint_rect, cut, bg_fill);
        let outline_w = if focused { 1.5 } else { 1.0 };
        let rest_outline = if theme.dark {
            Color::rgba(148, 163, 184, 56)
        } else {
            theme.border_hairline
        };
        let outline_col = if focused {
            theme.cyan.with_alpha(210)
        } else if hover_t > 0.05 {
            rest_outline.lerp(theme.cyan.with_alpha(170), hover_t)
        } else {
            rest_outline
        };
        canvas.chamfer_outline(
            paint_rect,
            cut,
            outline_w,
            outline_col.with_alpha(scale_a(outline_col.a)),
        );

        let accent_alpha = scale_a(if focused {
            196
        } else {
            let base = if theme.dark { 86.0 } else { 122.0 };
            clamp_f32((base + 114.0 * hover_t).round(), 0.0, 255.0) as u8
        });
        let accent_line = theme.cyan.with_alpha(accent_alpha);
        match edge {
            ActivatorEdge::Top | ActivatorEdge::Free => {
                canvas.hairline_h(
                    paint_rect[0] + cut,
                    paint_rect[1] + paint_rect[3] - 1.0,
                    (paint_rect[2] - cut * 2.0).max(2.0),
                    accent_line,
                );
            }
            ActivatorEdge::Bottom => {
                canvas.hairline_h(
                    paint_rect[0] + cut,
                    paint_rect[1] + 1.0,
                    (paint_rect[2] - cut * 2.0).max(2.0),
                    accent_line,
                );
            }
            ActivatorEdge::Left => {
                canvas.hairline_v(
                    paint_rect[0] + paint_rect[2] - 1.0,
                    paint_rect[1] + cut,
                    (paint_rect[3] - cut * 2.0).max(2.0),
                    accent_line,
                );
            }
            ActivatorEdge::Right => {
                canvas.hairline_v(
                    paint_rect[0] + 1.0,
                    paint_rect[1] + cut,
                    (paint_rect[3] - cut * 2.0).max(2.0),
                    accent_line,
                );
            }
        }

        let led_base = if ctx.state.recording.active {
            theme.crimson
        } else {
            theme.emerald
        };
        let led_raw = if focused || hover_t > 0.1 || ctx.state.recording.active {
            led_base
        } else {
            led_base.with_alpha(178)
        };
        let led_col = led_raw.with_alpha(scale_a(led_raw.a));

        if paint_rect[2] >= 112.0 {
            let led_pos = [paint_rect[0] + 9.0, paint_rect[1] + paint_rect[3] * 0.5];
            if canvas.is_gpu() && (focused || hover_t > 0.1) {
                let glow_a = scale_a(clamp_f32(
                    (76.0 * hover_t.max(if focused { 0.7 } else { 0.0 })).round(),
                    0.0,
                    255.0,
                ) as u8);
                canvas.radial_glow(led_pos, 6.5, led_col.with_alpha(glow_a));
            }
            canvas.circle(led_pos, 2.8, led_col);
            let text_rect = [
                paint_rect[0] + 16.0,
                paint_rect[1] + 2.0,
                (paint_rect[2] - 21.0).max(0.0),
                (paint_rect[3] - 4.0).max(0.0),
            ];
            let font_sz = if is_touch { 10.5 } else { 9.5 };
            draw_fitted_text_face(
                canvas,
                text_rect,
                font_sz,
                Face::MonoBold,
                ink,
                TextAlign::Left,
                &readout,
            );
        } else if is_touch {
            // Compact chamfered touch tab (`34x22` / `22x34`) inside the `48x48` hit target.
            let led_pos = [paint_rect[0] + paint_rect[2] - 6.5, paint_rect[1] + 6.5];
            canvas.circle(led_pos, 2.2, led_col);
            canvas.icon(paint_rect, 12.5, icons::ui::SLIDERS, ink);
        } else if paint_rect[3] > paint_rect[2] {
            let cx_in = paint_rect[0] + paint_rect[2] * 0.5;
            let led_pos = [cx_in, paint_rect[1] + 8.5];
            canvas.circle(led_pos, 2.0, led_col);
            let bar_h = (paint_rect[3] - 21.0).max(4.0);
            canvas.fill_rect([cx_in - 1.0, paint_rect[1] + 14.5, 2.0, bar_h], accent_line);
        } else {
            let cy_in = paint_rect[1] + paint_rect[3] * 0.5;
            let led_pos = [paint_rect[0] + 8.5, cy_in];
            canvas.circle(led_pos, 2.0, led_col);
            let bar_w = (paint_rect[2] - 21.0).max(4.0);
            canvas.fill_rect([paint_rect[0] + 14.5, cy_in - 1.0, bar_w, 2.0], accent_line);
        }
    }

    canvas.tag_element(
        "activator",
        ElementRole::Button,
        &readout,
        rect,
        focused,
        true,
        Some(ink_raw),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the GPU-animated floating square instrument modules on wide viewports
/// (`safe_w >= 900`), sizing both side modules strictly to their active content so the open live
/// desktop between and beneath them stays completely transparent and pass-through interactive.
fn draw_wide_perimeter_hud(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let is_touch = ctx.metrics.touch;
    let pad = OUTER_MARGIN;
    let gap_v = 8.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let top_h = if is_touch { 56.0 } else { 38.0 };
    let modules_y = inner_y + top_h + gap_v;
    let avail_h = (inner_h - top_h - gap_v).max(0.0);

    let (left_w, right_w) = if safe[2] >= 1600.0 {
        (344.0_f32, 368.0_f32)
    } else if safe[2] >= 1200.0 {
        (328.0_f32, 348.0_f32)
    } else {
        (320.0_f32, 328.0_f32)
    };

    let slide_out = clamp_f32(1.0 - ctx.open_t, 0.0, 1.0);

    // 1. Floating Top Instrument Bar sliding cleanly from top edge (`12px` outer margin).
    let top_rect = [
        inner_x,
        inner_y - (top_h + pad + 8.0) * slide_out,
        inner_w,
        top_h,
    ];
    draw_wide_top_ribbon(canvas, ctx, top_rect);

    // 2. Content-fitted Left Square Knob Module + content-fitted Right Telemetry & Scopes Module.
    // No InspectRegion is ever registered over the open desktop between or beneath the modules so
    // pointer events pass directly through (`HitResult::PassThrough`) to the live remote desktop.
    if avail_h >= 120.0 {
        let left_h = left_module_height_for_tab(ctx, left_w, avail_h, true);
        if left_h >= 64.0 {
            let left_rect = [
                inner_x - (left_w + pad + 12.0) * slide_out,
                modules_y,
                left_w,
                left_h,
            ];
            draw_knob_matrix_wing(canvas, ctx, left_rect, true);
        }

        let right_h = right_module_height(ctx, right_w, avail_h);
        if right_h >= 64.0 {
            let right_rect = [
                inner_x + inner_w - right_w + (right_w + pad + 12.0) * slide_out,
                modules_y,
                right_w,
                right_h,
            ];
            draw_telemetry_scopes_wing(canvas, ctx, right_rect);
        }

        // 3. Compact center-bottom floating display-mode pill strictly clear of both modules.
        let center_x = inner_x + left_w;
        let center_w = (inner_w - left_w - right_w).max(0.0);
        if center_w >= 200.0
            && (ctx.renderable.fullscreen || ctx.state.snapshot.capabilities.supports_seamless)
        {
            draw_center_aperture_bar(
                canvas,
                ctx,
                [center_x, modules_y, center_w, avail_h],
                slide_out,
            );
        }
    }
}

/// Renders the floating chamfered Top Instrument Bar with Selkies branding, live encoder/FPS
/// readout, live stream toggles, first-class `APPS` / `FILES` / `+DISP` launchers, and HUD
/// utility controls.
fn draw_wide_top_ribbon(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let parent_bg = theme.opaque(theme.panel_header_bg);
    let compact_bar = !is_touch && rect[2] < 1180.0;

    canvas.begin_region(RegionKind::Chrome, "Selkies Top Ribbon", rect);
    if canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 138)
        } else {
            Color::rgba(15, 23, 42, 42)
        };
        canvas.shadow(rect, 5.0, 12.0, 3.0, shadow_col);
    }
    ui_kit::chamfer_panel(
        canvas,
        rect,
        5.0,
        theme.panel_header_bg,
        theme.border_strong,
        None,
    );
    canvas.hairline_h(
        rect[0] + 6.0,
        rect[1] + 1.0,
        (rect[2] - 12.0).max(2.0),
        theme.cyan.with_alpha(150),
    );

    let pad_x = 10.0;
    let cy = rect[1] + rect[3] * 0.5;

    // Right group: first-class Workspace launchers (`APPS`, `FILES`, `+DISP`) + utility controls.
    let mut launcher_btns: Vec<(ButtonItem<'_>, f32)> = Vec::with_capacity(3);
    if r.apps {
        launcher_btns.push((
            ButtonItem {
                id: "apps:open".to_owned(),
                label: "APPS".to_owned(),
                icon: if is_touch || compact_bar {
                    None
                } else {
                    Some(icons::ui::GRID)
                },
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if is_touch {
                52.0
            } else if compact_bar {
                50.0
            } else {
                68.0
            },
        ));
    }
    if r.files {
        launcher_btns.push((
            ButtonItem {
                id: "files:open".to_owned(),
                label: "FILES".to_owned(),
                icon: if is_touch || compact_bar {
                    None
                } else {
                    Some(icons::ui::FOLDER)
                },
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if is_touch {
                54.0
            } else if compact_bar {
                52.0
            } else {
                72.0
            },
        ));
    }
    if !r.is_secondary_display && r.second_screen {
        launcher_btns.push((
            ButtonItem {
                id: "display2:open_picker".to_owned(),
                label: if is_touch {
                    "+DSP".to_owned()
                } else {
                    "+DISP".to_owned()
                },
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if is_touch || compact_bar { 48.0 } else { 54.0 },
        ));
    }

    let mut util_btns: Vec<(ButtonItem<'_>, f32)> = Vec::with_capacity(5);
    if r.recording {
        let rec_lbl = if ctx.state.recording.active {
            if is_touch || compact_bar {
                "REC*".to_owned()
            } else {
                format!("REC {}s", ctx.state.recording.elapsed_secs)
            }
        } else {
            "REC".to_owned()
        };
        util_btns.push((
            ButtonItem {
                id: "recording:toggle".to_owned(),
                label: rec_lbl,
                icon: if is_touch || compact_bar {
                    None
                } else {
                    Some(icons::ui::RECORD)
                },
                role: ElementRole::Toggle,
                active: ctx.state.recording.active,
                tone: if ctx.state.recording.active {
                    ButtonTone::Danger
                } else {
                    ButtonTone::Neutral
                },
            },
            if is_touch {
                48.0
            } else if compact_bar {
                42.0
            } else {
                56.0
            },
        ));
    }
    let stats_on = ctx.state.stats_overlay.mode != StatsOverlayMode::Off;
    util_btns.push((
        ButtonItem {
            id: "stats_overlay:cycle".to_owned(),
            label: match ctx.state.stats_overlay.mode {
                StatsOverlayMode::Off => "HUD".to_owned(),
                StatsOverlayMode::CompactStrip => {
                    if is_touch {
                        "HUD1".to_owned()
                    } else {
                        "HUD:1".to_owned()
                    }
                }
                StatsOverlayMode::FullPanel => {
                    if is_touch {
                        "HUD2".to_owned()
                    } else {
                        "HUD:2".to_owned()
                    }
                }
            },
            icon: None,
            role: ElementRole::Toggle,
            active: stats_on,
            tone: if stats_on {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        },
        if is_touch {
            48.0
        } else if compact_bar {
            42.0
        } else {
            48.0
        },
    ));
    if ctx.state.snapshot.capabilities.supports_sealskin_hub {
        util_btns.push((
            ButtonItem {
                id: "session:return_hub".to_owned(),
                label: "HUB".to_owned(),
                icon: if is_touch || compact_bar {
                    None
                } else {
                    Some(icons::ui::LAYERS)
                },
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if is_touch {
                48.0
            } else if compact_bar {
                42.0
            } else {
                56.0
            },
        ));
    }
    util_btns.push((
        ButtonItem {
            id: "modal:palette".to_owned(),
            label: if is_touch || compact_bar {
                "CMD".to_owned()
            } else {
                "CMD ^P".to_owned()
            },
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        },
        if is_touch {
            48.0
        } else if compact_bar {
            44.0
        } else {
            58.0
        },
    ));
    util_btns.push((
        ButtonItem {
            id: "theme:toggle".to_owned(),
            label: if ctx.state.theme_dark {
                "DARK".to_owned()
            } else {
                "LITE".to_owned()
            },
            icon: if is_touch || compact_bar {
                None
            } else if ctx.state.theme_dark {
                Some(icons::ui::MOON)
            } else {
                Some(icons::ui::SUN)
            },
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        },
        if is_touch {
            48.0
        } else if compact_bar {
            44.0
        } else {
            56.0
        },
    ));
    util_btns.push((
        ButtonItem {
            id: "close_dashboard".to_owned(),
            label: if is_touch || compact_bar {
                "HIDE".to_owned()
            } else {
                "HIDE ^M".to_owned()
            },
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        },
        if is_touch {
            48.0
        } else if compact_bar {
            46.0
        } else {
            62.0
        },
    ));

    let group_sum = |grp: &[(ButtonItem<'_>, f32)]| -> f32 {
        grp.iter().map(|(_, w)| *w).sum::<f32>() + (grp.len().saturating_sub(1) as f32) * TIGHT_GAP
    };
    let launchers_w = group_sum(&launcher_btns);
    let utils_w = group_sum(&util_btns);
    let divider_gap = if !launcher_btns.is_empty() && !util_btns.is_empty() {
        if is_touch || compact_bar { 8.0 } else { 11.0 }
    } else {
        0.0
    };
    let right_total_w = launchers_w + divider_gap + utils_w;
    let right_start_x = (rect[0] + rect[2] - pad_x - right_total_w).max(rect[0] + pad_x);
    let btn_font = if is_touch { 10.0 } else { 9.5 };

    let mut rx = right_start_x;
    for (idx, (item, bw)) in launcher_btns.iter().enumerate() {
        if idx > 0 {
            rx += TIGHT_GAP;
        }
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [rx, btn_y, *bw, btn_h],
            item,
            btn_font,
        );
        rx += *bw;
    }
    if divider_gap > 0.0 {
        let div_x = rx + divider_gap * 0.5;
        canvas.hairline_v(
            div_x,
            rect[1] + 8.0,
            (rect[3] - 16.0).max(4.0),
            theme.border_strong,
        );
        rx += divider_gap;
    }
    for (idx, (item, bw)) in util_btns.iter().enumerate() {
        if idx > 0 {
            rx += TIGHT_GAP;
        }
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [rx, btn_y, *bw, btn_h],
            item,
            btn_font,
        );
        rx += *bw;
    }

    // Center live stream toggles gated on `r.*_toggle` and `!r.is_secondary_display`.
    let mut stream_items: Vec<(&'static str, &'static str, &'static str, bool)> =
        Vec::with_capacity(5);
    if !r.is_secondary_display {
        if r.video_toggle {
            stream_items.push(("stream:video", "VID", "video_enabled", true));
        }
        if r.audio_toggle {
            stream_items.push(("stream:audio", "AUD", "audio_enabled", true));
        }
        if r.microphone_toggle {
            stream_items.push(("stream:microphone", "MIC", "microphone_enabled", false));
        }
        if r.webcam_toggle {
            stream_items.push(("stream:webcam", "CAM", "webcam_enabled", false));
        }
        if r.gamepad_toggle {
            stream_items.push(("stream:gamepad", "PAD", "gamepad_enabled", true));
        }
    }

    let stream_w = if is_touch {
        48.0
    } else if compact_bar {
        36.0
    } else {
        40.0
    };
    let streams_total_w = if stream_items.is_empty() {
        0.0
    } else {
        (stream_items.len() as f32) * stream_w
            + (stream_items.len().saturating_sub(1) as f32) * TIGHT_GAP
    };
    let left_brand_min = if rect[2] >= 1220.0 { 220.0 } else { 116.0 };
    let ideal_center_x = rect[0] + (rect[2] - streams_total_w) * 0.5;
    let min_center_x = rect[0] + pad_x + left_brand_min;
    let max_center_x = right_start_x - 10.0 - streams_total_w;
    let streams_x = if stream_items.is_empty() {
        right_start_x - 10.0
    } else {
        clamp_f32(ideal_center_x, min_center_x.min(max_center_x), max_center_x)
    };

    for (idx, &(id, lbl, setting_key, default_on)) in stream_items.iter().enumerate() {
        let on = stream_is_enabled(ctx, setting_key, default_on);
        let sx = streams_x + (idx as f32) * (stream_w + TIGHT_GAP);
        let item = ButtonItem {
            id: id.to_owned(),
            label: lbl.to_owned(),
            icon: None,
            role: ElementRole::Toggle,
            active: on,
            tone: if on {
                ButtonTone::Emerald
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [sx, btn_y, stream_w, btn_h],
            &item,
            if is_touch { 10.5 } else { 9.5 },
        );
    }

    // Left Selkies brand header + live pipeline status (encoder + FPS).
    let mut lx = rect[0] + pad_x;
    let left_limit = (streams_x - 10.0).max(lx);
    let led_col = if ctx.state.recording.active {
        theme.crimson
    } else {
        theme.emerald
    };
    let led_pos = [lx + 4.0, cy];
    if canvas.is_gpu() {
        canvas.radial_glow(led_pos, 10.0, led_col.with_alpha(128));
    }
    canvas.circle(led_pos, 3.5, led_col);
    lx += 13.0;

    if left_limit - lx >= 136.0 {
        let mark_sz = if is_touch { 22.0 } else { 18.0 };
        ui_kit::draw_selkies_mark(
            canvas,
            [lx, cy - mark_sz * 0.5, mark_sz, mark_sz],
            theme.cyan,
            theme.emerald,
            Color::hex(0x070a0f),
        );
        lx += mark_sz + 7.0;
    }

    let brand = ctx.brand_upper();
    let brand_measure = canvas
        .measure_text_face(Face::MonoBold, 12.0, &brand)
        .0
        .ceil()
        + 4.0;
    let brand_w = brand_measure.min((left_limit - lx).max(0.0));
    if brand_w >= 36.0 {
        let brand_rect = [lx, rect[1] + 2.0, brand_w, rect[3] - 4.0];
        let brand_ink = theme.safe_ink(theme.cyan, parent_bg);
        draw_fitted_text_face(
            canvas,
            brand_rect,
            12.0,
            Face::MonoBold,
            brand_ink,
            TextAlign::Left,
            &brand,
        );
        canvas.tag_element(
            "brand_title",
            ElementRole::Label,
            &brand,
            brand_rect,
            false,
            false,
            Some(brand_ink),
            Some(parent_bg),
        );
        lx += brand_w + 6.0;
    }

    if left_limit - lx >= 84.0 {
        canvas.hairline_v(lx, rect[1] + 8.0, rect[3] - 16.0, theme.border_hairline);
        lx += 8.0;
        let enc_label = live_encoder_display(ctx.state, &ctx.cond);
        let fps = live_fps(ctx.state);
        let status_text = format!("{enc_label} | {fps:.0} FPS");
        let status_rect = [lx, rect[1] + 2.0, (left_limit - lx).max(0.0), rect[3] - 4.0];
        let status_ink = theme.safe_ink(theme.text_secondary, parent_bg);
        draw_fitted_text_face(
            canvas,
            status_rect,
            10.0,
            Face::Mono,
            status_ink,
            TextAlign::Left,
            &status_text,
        );
        canvas.tag_element(
            "v01_pipeline_status",
            ElementRole::Label,
            &status_text,
            status_rect,
            false,
            false,
            Some(status_ink),
            Some(parent_bg),
        );
    }

    canvas.end_region();
}

/// Renders the compact center-bottom floating display-mode pill (`WINDOWED | FULLSCREEN |
/// [SEAMLESS] | DISC`) cleanly over the open live desktop when `r.fullscreen` or
/// `capabilities.supports_seamless` is enabled.
fn draw_center_aperture_bar(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    aperture: [f32; 4],
    slide_out: f32,
) {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let tight = aperture[2] < 320.0;
    let pad = if tight { 6.0 } else { 10.0 };

    let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let bar_pad = 4.0;
    let bar_h = btn_h + bar_pad * 2.0;

    let mut items: Vec<ButtonItem<'_>> = Vec::with_capacity(4);
    items.push(ButtonItem {
        id: "mode:windowed".to_owned(),
        label: if is_touch || tight {
            "WIN".to_owned()
        } else {
            "WINDOWED".to_owned()
        },
        icon: None,
        role: ElementRole::Chip,
        active: ctx.state.snapshot.display_mode == DisplayMode::Windowed,
        tone: if ctx.state.snapshot.display_mode == DisplayMode::Windowed {
            ButtonTone::Cyan
        } else {
            ButtonTone::Neutral
        },
    });
    if r.fullscreen {
        items.push(ButtonItem {
            id: "mode:fullscreen".to_owned(),
            label: if is_touch || tight {
                "FULL".to_owned()
            } else {
                "FULLSCREEN".to_owned()
            },
            icon: None,
            role: ElementRole::Chip,
            active: ctx.state.snapshot.display_mode == DisplayMode::Fullscreen,
            tone: if ctx.state.snapshot.display_mode == DisplayMode::Fullscreen {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        });
    }
    if ctx.state.snapshot.capabilities.supports_seamless {
        items.push(ButtonItem {
            id: "mode:seamless".to_owned(),
            label: if is_touch || tight {
                "SEAM".to_owned()
            } else {
                "SEAMLESS".to_owned()
            },
            icon: None,
            role: ElementRole::Chip,
            active: ctx.state.snapshot.display_mode == DisplayMode::Seamless,
            tone: if ctx.state.snapshot.display_mode == DisplayMode::Seamless {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        });
    }
    items.push(ButtonItem {
        id: "disconnect".to_owned(),
        label: "DISC".to_owned(),
        icon: if is_touch || tight {
            None
        } else {
            Some(icons::ui::POWER)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Danger,
    });

    let count = items.len();
    let max_bar_w = (aperture[2] - pad * 2.0).max(0.0);
    let ideal_btn_w = if is_touch { 76.0 } else { 86.0 };
    let ideal_bar_w =
        (count as f32) * ideal_btn_w + (count.saturating_sub(1) as f32) * TIGHT_GAP + bar_pad * 2.0;
    let bar_w = ideal_bar_w.min(max_bar_w);
    let min_needed = (count as f32) * if is_touch { TOUCH_MIN_PX } else { 44.0 }
        + (count.saturating_sub(1) as f32) * TIGHT_GAP
        + bar_pad * 2.0;
    if bar_w < min_needed || aperture[3] < bar_h + pad {
        return;
    }

    let bar_x = aperture[0] + (aperture[2] - bar_w) * 0.5;
    let base_bar_y = aperture[1] + aperture[3] - bar_h;
    let bar_y = base_bar_y + (bar_h + OUTER_MARGIN + 16.0) * slide_out;
    let bar_rect = [bar_x, bar_y, bar_w, bar_h];
    let parent_bg = theme.opaque(theme.panel_header_bg);

    canvas.begin_region(RegionKind::Chrome, "Selkies Aperture Bar", bar_rect);
    if canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 145)
        } else {
            Color::rgba(15, 23, 42, 44)
        };
        canvas.shadow(bar_rect, 5.0, 12.0, 4.0, shadow_col);
    }
    ui_kit::chamfer_panel(
        canvas,
        bar_rect,
        5.0,
        theme.panel_header_bg,
        theme.border_strong,
        None,
    );
    canvas.hairline_h(
        bar_rect[0] + 6.0,
        bar_rect[1] + 1.0,
        (bar_rect[2] - 12.0).max(2.0),
        theme.cyan.with_alpha(140),
    );

    let inner_w = bar_w - bar_pad * 2.0;
    let btn_w = ((inner_w - TIGHT_GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, item) in items.iter().enumerate() {
        let bx = bar_x + bar_pad + (idx as f32) * (btn_w + TIGHT_GAP);
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [bx, bar_y + bar_pad, btn_w, btn_h],
            item,
            if is_touch { 10.0 } else { 9.5 },
        );
    }
    canvas.end_region();
}

/// Renders the Left Floating Square Knob Module (shared with the narrow tabbed deck body).
fn draw_knob_matrix_wing(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4], is_wide: bool) {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let parent_bg = theme.opaque(theme.panel_bg);

    canvas.begin_region(RegionKind::Content, "Selkies Knob Matrix", rect);
    let show_header = is_wide || rect[3] >= 360.0;
    let cut = 5.0;
    if is_wide && canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 145)
        } else {
            Color::rgba(15, 23, 42, 44)
        };
        canvas.shadow(rect, cut, 14.0, 4.0, shadow_col);
    }
    ui_kit::chamfer_panel(canvas, rect, cut, theme.panel_bg, theme.border_strong, None);
    let grid_top = if show_header {
        rect[1] + LEFT_HEADER_H
    } else {
        rect[1] + 2.0
    };
    let grid_h = (rect[1] + rect[3] - grid_top - 2.0).max(0.0);
    if grid_h >= 12.0 && rect[2] > 4.0 {
        canvas.dot_grid(
            [rect[0] + 2.0, grid_top, rect[2] - 4.0, grid_h],
            16.0,
            theme.dot_grid,
        );
    }

    let pad = 8.0;
    let bottom_pad = if is_wide { MODULE_BOTTOM_PAD } else { pad };
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - bottom_pad;
    let mut y = rect[1];

    let active_tab = ctx.state.active_tab % TAB_TITLES.len();

    // Header strip (`KNOB MATRIX` + active transport and display pills).
    if show_header {
        let head_rect = [
            rect[0] + 1.0,
            y + 1.0,
            (rect[2] - 2.0).max(0.0),
            LEFT_HEADER_H - 1.0,
        ];
        canvas.chamfer_rect(head_rect, 4.0, theme.panel_header_bg);
        canvas.hairline_h(
            rect[0] + 6.0,
            rect[1] + 1.0,
            (rect[2] - 12.0).max(2.0),
            theme.cyan.with_alpha(165),
        );
        canvas.hairline_h(
            rect[0] + 1.0,
            y + LEFT_HEADER_H - 1.0,
            (rect[2] - 2.0).max(0.0),
            theme.border_hairline,
        );
        canvas.chamfer_outline(rect, cut, 1.0, theme.border_strong);

        let disp_label = if r.is_secondary_display {
            "#display2"
        } else {
            "#display1"
        };
        let disp_w = 66.0;
        let pill_h = 18.0;
        let pill_y = y + (LEFT_HEADER_H - pill_h) * 0.5;
        let disp_x = x + w - disp_w;
        ui_kit::badge_pill(
            canvas,
            [disp_x, pill_y, disp_w, pill_h],
            disp_label,
            theme.cyan,
            theme.cyan_soft,
            theme.cyan.with_alpha(150),
        );

        let (tp_text, tp_fg, tp_bg) = transport_pill_style(ctx.state.snapshot.transport, theme);
        let tp_w = 28.0;
        let tp_x = disp_x - 6.0 - tp_w;
        if tp_x > x + 92.0 {
            ui_kit::badge_pill(
                canvas,
                [tp_x, pill_y, tp_w, pill_h],
                tp_text,
                tp_fg,
                tp_bg,
                tp_fg.with_alpha(120),
            );
        }

        let title_max_w = (tp_x - x - 6.0).max(48.0);
        draw_fitted_text_face(
            canvas,
            [x, y + 2.0, title_max_w, LEFT_HEADER_H - 4.0],
            10.5,
            Face::MonoBold,
            theme.text_primary,
            TextAlign::Left,
            "KNOB MATRIX",
        );
        y += LEFT_HEADER_H + GAP;
    } else {
        y += pad;
    }

    let tab_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    if y + tab_h > max_y + 0.5 || w < 48.0 {
        canvas.end_region();
        return;
    }

    // Category tabs (`tab:0..4`) with GPU-animated sliding highlight bar.
    let tab_gap = TIGHT_GAP;
    let tab_w = ((w - tab_gap * 4.0) / 5.0).floor();
    if tab_w < 12.0 {
        canvas.end_region();
        return;
    }
    let tab_labels = if tab_w < 54.0 { TAB_SHORT } else { TAB_TITLES };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];

    let slide_idx = if canvas.is_gpu() {
        clamp_f32(ctx.state.motion.tab_spring.current, 0.0, 4.0)
    } else {
        active_tab as f32
    };
    let indicator_x = x + slide_idx * (tab_w + tab_gap);
    if canvas.is_gpu() {
        canvas.focus_glow(
            [indicator_x, y, tab_w, tab_h],
            3.0,
            6.0,
            theme.cyan.with_alpha(64),
        );
    }

    for idx in 0..5 {
        let tx = x + (idx as f32) * (tab_w + tab_gap);
        let item = ButtonItem {
            id: tab_ids[idx].to_owned(),
            label: tab_labels[idx].to_owned(),
            icon: None,
            role: ElementRole::Tab,
            active: active_tab == idx,
            tone: if active_tab == idx {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [tx, y, tab_w, tab_h],
            &item,
            if is_touch { 10.5 } else { 9.5 },
        );
    }

    // Crisp sliding cyan underline following `tab_spring`.
    canvas.fill_rect(
        [
            indicator_x + 4.0,
            y + tab_h - 2.5,
            (tab_w - 8.0).max(4.0),
            2.5,
        ],
        theme.cyan,
    );
    y += tab_h + GAP;

    let body_viewport = [
        rect[0] + 2.0,
        y,
        (rect[2] - 4.0).max(0.0),
        (max_y - y).max(0.0),
    ];
    if body_viewport[3] >= 12.0 && body_viewport[2] >= 24.0 {
        let natural_h = natural_tab_height(ctx, w, active_tab, is_wide);
        let needs_scroll = natural_h > body_viewport[3] + 0.5;
        let content_w = if needs_scroll { (w - 8.0).max(40.0) } else { w };
        let scroll_y = if needs_scroll {
            ctx.state.shell_scroll.visual_offset()
        } else {
            0.0
        };
        let start_y = y - scroll_y;

        canvas.push_clip(body_viewport);
        let end_y = match active_tab {
            0 => draw_video_tab(canvas, ctx, parent_bg, x, start_y, content_w),
            1 => draw_display_tab(canvas, ctx, parent_bg, x, start_y, content_w),
            2 => draw_audio_tab(canvas, ctx, parent_bg, x, start_y, content_w, !is_wide),
            3 => draw_tools_tab(canvas, ctx, parent_bg, x, start_y, content_w, is_wide),
            _ => draw_stats_tab(canvas, ctx, parent_bg, x, start_y, content_w, is_wide),
        };
        let content_height = (end_y - start_y).max(0.0);
        canvas.register_scroll_area("shell", body_viewport, content_height);
        canvas.pop_clip();

        if content_height > body_viewport[3] + 1.0 {
            ui_kit::draw_scrollbar(
                canvas,
                body_viewport,
                ctx.state.shell_scroll.pos,
                ctx.state.shell_scroll.overscroll.offset,
                content_height,
                theme.cyan.with_alpha(190),
                theme.well_bg.with_alpha(120),
            );
        }
    }

    canvas.end_region();
}

/// Computes the tight vertical height for the Left Floating Square Knob Module within `avail_h`
/// so its bottom border ends snugly `10px` below the last rendered control of the active tab,
/// capping cleanly at `avail_h` (with clipped vertical scroll enabled) when content exceeds it.
fn left_module_height_for_tab(ctx: &DrawCtx<'_>, width: f32, avail_h: f32, is_wide: bool) -> f32 {
    let is_touch = ctx.metrics.touch;
    let pad = 8.0;
    let tab_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let chrome_top = LEFT_HEADER_H + GAP + tab_h + GAP;
    let w = (width - pad * 2.0).max(0.0);
    let avail_body = (avail_h - chrome_top - MODULE_BOTTOM_PAD).max(0.0);
    if avail_body <= 0.0 || w < 48.0 {
        return (chrome_top + MODULE_BOTTOM_PAD).min(avail_h);
    }

    let active_tab = ctx.state.active_tab % TAB_TITLES.len();
    let body_h = natural_tab_height(ctx, w, active_tab, is_wide);
    (chrome_top + body_h.min(avail_body) + MODULE_BOTTOM_PAD).min(avail_h)
}

/// Computes the full natural (unclipped) content height of `active_tab` at column width `w`.
fn natural_tab_height(ctx: &DrawCtx<'_>, w: f32, active_tab: usize, is_wide: bool) -> f32 {
    match active_tab {
        0 => video_tab_natural_height(ctx, w),
        1 => display_tab_natural_height(ctx, w),
        2 => audio_tab_natural_height(ctx, !is_wide),
        3 => tools_tab_natural_height(ctx, w, is_wide),
        _ => stats_tab_natural_height(ctx),
    }
}

/// Computes the `(last_row_end, next_y_offset)` for an unbounded wrapped grid of `count` buttons.
fn wrapped_grid_natural_metrics(count: usize, w: f32, row_h: f32, min_w: f32) -> (f32, f32) {
    if count == 0 || min_w <= 0.0 || row_h <= 0.0 || w < min_w {
        return (0.0, 0.0);
    }
    let denom = (min_w + TIGHT_GAP).max(1.0);
    let raw_cols = ((w + TIGHT_GAP) / denom).floor().max(1.0) as usize;
    let cols = clamp_usize(raw_cols, 1, count);
    let total_rows = count.div_ceil(cols);
    let last_end = (total_rows as f32) * row_h + (total_rows.saturating_sub(1) as f32) * TIGHT_GAP;
    (last_end, last_end + TIGHT_GAP + 2.0)
}

/// Computes the full natural body height of Tab 0 (`VIDEO`) without dropping controls.
fn video_tab_natural_height(ctx: &DrawCtx<'_>, w: f32) -> f32 {
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 23.0 };
    let slider_h = if is_touch { TOUCH_MIN_PX } else { 38.0 };
    let toggle_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let row_gap = if is_touch { TIGHT_GAP } else { 3.0 };
    let sec_gap = if is_touch { GAP } else { 5.0 };
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;

    if !ctx.state.presets.presets.is_empty() {
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    if r.enable_dual_mode {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + sec_gap;
    }

    if !r.video_settings {
        return last_end;
    }

    let current_enc = active_encoder_raw(ctx.state, &ctx.cond);
    y += KICKER_STEP;
    last_end = y + chip_h;
    y = last_end + row_gap;

    let allowed_encs = ctx.state.allowed_encoders();
    if !allowed_encs.is_empty() {
        let min_chip_w = if is_touch { TOUCH_MIN_PX } else { 44.0 };
        let (used_end, next_dy) =
            wrapped_grid_natural_metrics(allowed_encs.len(), w, chip_h, min_chip_w);
        if used_end > 0.0 {
            last_end = y + used_end;
            y += next_dy;
        }
    }

    let is_jpeg = current_enc.eq_ignore_ascii_case("jpeg");

    if r.enable_rate_control && !is_jpeg && !ctx.state.allowed_rate_controls().is_empty() {
        last_end = y + chip_h;
        y = last_end + sec_gap;
    }

    let slider_visible = [
        if is_jpeg {
            ctx.state.is_setting_visible("jpeg_quality")
        } else {
            ctx.state.is_setting_visible("video_bitrate")
        },
        ctx.state.is_setting_visible("framerate"),
        !is_jpeg && ctx.state.is_setting_visible("video_crf"),
        if is_jpeg {
            ctx.state.is_setting_visible("paint_over_jpeg_quality")
        } else {
            ctx.state.is_setting_visible("video_paintover_crf")
        },
    ];
    for vis in slider_visible {
        if vis {
            last_end = y + slider_h;
            y = last_end + row_gap;
        }
    }

    let toggle_checks = [
        ("video_fullcolor", !is_jpeg),
        ("video_10bit", !is_jpeg),
        ("video_streaming_mode", true),
        ("use_paint_over_quality", true),
        ("video_lossless_still", !is_jpeg),
        ("use_cpu", true),
        ("cpu_encode_threading", true),
    ];
    for (key, codec_ok) in toggle_checks {
        if !codec_ok || !ctx.state.is_setting_visible(key) {
            continue;
        }
        last_end = y + toggle_h;
        y = last_end + row_gap;
    }

    if r.screen_settings && ctx.state.is_setting_visible("scaling_dpi") {
        y += 2.0 + KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + row_gap;
    }

    if r.screen_settings && ctx.state.is_setting_visible("use_css_scaling") {
        last_end = y + toggle_h;
    }

    last_end
}

/// Returns the visible Display & Input toggles for Tab 1 (`DISPLAY`).
fn display_toggles_for(ctx: &DrawCtx<'_>) -> Vec<(&'static str, &'static str, &'static str)> {
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let mut toggles: Vec<(&'static str, &'static str, &'static str)> = Vec::with_capacity(8);
    if ctx.state.is_setting_visible("use_css_scaling") {
        toggles.push(("control:display.hidpi", "use_css_scaling", "HiDPI Scaling"));
    }
    if ctx.state.is_setting_visible("scaleLocallyManual") {
        toggles.push((
            "control:display.scale_locally",
            "scaleLocallyManual",
            "Scale Locally",
        ));
    }
    if ctx.state.is_setting_visible("anti_aliasing") {
        toggles.push((
            "control:display.anti_aliasing",
            "anti_aliasing",
            "Anti-Aliasing",
        ));
    }
    if ctx.state.is_setting_visible("force_aligned_resolution") {
        toggles.push((
            "control:display.force_aligned_resolution",
            "force_aligned_resolution",
            "Aligned Resolution",
        ));
    }
    if r.gaming_mode && !is_touch {
        toggles.push((
            "control:input.gaming_mode",
            "input.gaming_mode",
            "Gaming Mode",
        ));
    }
    if ctx.state.is_setting_visible("raw_pointer_motion") && !is_touch {
        toggles.push((
            "control:input.raw_pointer_motion",
            "raw_pointer_motion",
            "Raw Pointer Motion",
        ));
    }
    if ctx.state.is_setting_visible("use_browser_cursors") {
        toggles.push((
            "control:input.browser_cursors",
            "use_browser_cursors",
            "Native Cursors",
        ));
    }
    if r.trackpad {
        toggles.push((
            "control:input.trackpad_mode",
            "input.trackpad_mode",
            "Trackpad Mode",
        ));
    }
    toggles
}

/// Computes the full natural body height of Tab 1 (`DISPLAY`) without dropping controls.
fn display_tab_natural_height(ctx: &DrawCtx<'_>, w: f32) -> f32 {
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 28.0 };
    let toggle_h = if is_touch { TOUCH_MIN_PX } else { 30.0 };
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;

    if !r.is_secondary_display && r.second_screen {
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    if !r.screen_settings {
        if ctx.state.show_grab_shortcut_selector() {
            let min_w = (if is_touch { 108.0_f32 } else { 104.0_f32 }).min(w.max(1.0));
            let (grid_end, grid_next) =
                wrapped_grid_natural_metrics(GRAB_SHORTCUT_PRESETS.len(), w, chip_h, min_w);
            if grid_end > 0.0 {
                y += KICKER_STEP;
                last_end = y + grid_end;
                let _ = grid_next;
            }
        }
        return last_end;
    }

    if ctx.state.is_setting_visible("scaling_dpi") {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + TIGHT_GAP;
    }

    if ctx.state.is_setting_visible("manual_resolution") {
        if !ctx.state.is_setting_visible("scaling_dpi") {
            y += KICKER_STEP;
        }
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    if ctx.state.show_grab_shortcut_selector() {
        let min_w = (if is_touch { 108.0_f32 } else { 104.0_f32 }).min(w.max(1.0));
        let (grid_end, grid_next) =
            wrapped_grid_natural_metrics(GRAB_SHORTCUT_PRESETS.len(), w, chip_h, min_w);
        if grid_end > 0.0 {
            y += KICKER_STEP;
            last_end = y + grid_end;
            y += grid_next;
        }
    }

    let toggles = display_toggles_for(ctx);
    if !toggles.is_empty() {
        y += KICKER_STEP;
        for _ in toggles {
            last_end = y + toggle_h;
            y = last_end + TIGHT_GAP;
        }
    }

    last_end
}

/// Returns whether any live stream toggle is permitted by `r`.
const fn has_any_stream_toggle(r: &RenderableFlags) -> bool {
    r.video_toggle || r.audio_toggle || r.microphone_toggle || r.webcam_toggle || r.gamepad_toggle
}

/// Computes the full natural body height of Tab 2 (`AUDIO`) without dropping controls.
fn audio_tab_natural_height(ctx: &DrawCtx<'_>, include_streams: bool) -> f32 {
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let slider_h = if is_touch { TOUCH_MIN_PX } else { 42.0 };
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;

    if include_streams && !r.is_secondary_display && has_any_stream_toggle(r) {
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    if r.audio_settings {
        y += KICKER_STEP;
        if ctx.state.is_setting_visible("audio_bitrate") {
            last_end = y + slider_h;
            y = last_end + TIGHT_GAP;
        }
        last_end = y + slider_h;
        y = last_end + GAP;
        last_end = y + chip_h;
        y = last_end + TIGHT_GAP;
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    if r.media && ctx.state.media_player.is_some() {
        let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
        last_end = y + btn_h + 74.0;
    }

    last_end
}

/// Builds the capability-gated `WORKSPACE` action strip rendered inside Tab 3 (`TOOLS`).
///
/// When `include_session_actions` is `false` (mobile deck, which renders `HUB` and `DISC` inside
/// its scrollable bottom session strip), those session controls are omitted here so no element ID
/// is duplicated.
fn build_workspace_items(
    ctx: &DrawCtx<'_>,
    include_session_actions: bool,
) -> Vec<ButtonItem<'static>> {
    let r = &ctx.renderable;
    let caps = ctx.state.snapshot.capabilities;
    let is_touch = ctx.metrics.touch;
    let mut items: Vec<ButtonItem<'static>> = Vec::with_capacity(6);
    items.push(ButtonItem {
        id: "modal:presets".to_owned(),
        label: "PRESETS".to_owned(),
        icon: if is_touch {
            None
        } else {
            Some(icons::ui::SPARKLE)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    if r.files && r.file_upload {
        items.push(ButtonItem {
            id: "files:upload".to_owned(),
            label: "UPLOAD".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        });
    }
    if r.pelorus {
        items.push(ButtonItem {
            id: "modal:pelorus".to_owned(),
            label: "PELORUS".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        });
    }
    if caps.supports_sealskin_hub {
        if include_session_actions {
            items.push(ButtonItem {
                id: "hub:open".to_owned(),
                label: "HUB".to_owned(),
                icon: if is_touch {
                    None
                } else {
                    Some(icons::ui::LAYERS)
                },
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            });
        }
        items.push(ButtonItem {
            id: "modal:pair".to_owned(),
            label: "PAIR".to_owned(),
            icon: if is_touch { None } else { Some(icons::ui::QR) },
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        });
    }
    if include_session_actions {
        items.push(ButtonItem {
            id: "disconnect".to_owned(),
            label: "DISC".to_owned(),
            icon: if is_touch {
                None
            } else {
                Some(icons::ui::POWER)
            },
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Danger,
        });
    }
    items
}

/// Returns whether any session share link is enabled.
const fn has_any_share(r: &RenderableFlags) -> bool {
    r.enable_shared || r.enable_player2 || r.enable_player3 || r.enable_player4
}

/// Computes the full natural body height of Tab 3 (`TOOLS`) without dropping controls.
fn tools_tab_natural_height(ctx: &DrawCtx<'_>, w: f32, is_wide: bool) -> f32 {
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 24.0 };
    let mut y = 0.0_f32;
    // 1. Compact WORKSPACE action strip.
    let ws_items = build_workspace_items(ctx, is_wide);
    if !ws_items.is_empty() {
        y += KICKER_STEP;
        let min_ws_w = if is_touch { TOUCH_MIN_PX } else { 56.0 };
        let (used_end, next_dy) = wrapped_grid_natural_metrics(ws_items.len(), w, chip_h, min_ws_w);
        if used_end > 0.0 {
            y += next_dy;
        }
    }

    // 2. Surface Opacity.
    y += KICKER_STEP;
    let mut last_end = y + chip_h;
    y = last_end + GAP;

    // 3. Floating Stats HUD (narrow only).
    if !is_wide {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    // 4. Theme / Style Switcher.
    if ctx.state.shell_policy.can_switch() {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    // 5. Gamepad toggles + live visualizer.
    if r.gamepads {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + TIGHT_GAP;

        if !ctx.state.live_gamepads.is_empty() {
            last_end = y + 88.0;
            y = last_end + GAP;
        }
    }

    // 6. Clipboard.
    if r.clipboard {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    // 7. Share Links.
    if r.sharing && has_any_share(r) {
        y += KICKER_STEP;
        last_end = y + chip_h;
        y = last_end + GAP;
    }

    // 8. Viewer Grants.
    if !ctx.state.viewer_grants.is_empty() {
        y += 19.0;
        for _ in ctx.state.viewer_grants.iter().take(2) {
            last_end = y + chip_h;
            y = last_end + TIGHT_GAP;
        }
    }

    last_end
}

/// Computes the full natural body height of Tab 4 (`STATS`) on wide desktop.
fn stats_tab_natural_height(ctx: &DrawCtx<'_>) -> f32 {
    let chip_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        26.0
    };
    184.0 + GAP + chip_h
}

/// Computes the exact vertical card layout shared by [`right_module_height`] and
/// [`draw_telemetry_body`].
fn compute_telemetry_layout(ctx: &DrawCtx<'_>, body_w: f32, avail_body: f32) -> TelemetryLayout {
    let mut layout = TelemetryLayout::default();
    if body_w < 100.0 || avail_body < 64.0 {
        return layout;
    }

    let card_gap = 6.0;
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;
    let sample_count = ctx.state.telemetry.samples().len();

    // 1. Pipeline Latency Waterfall (full height only when samples exist; compact bar otherwise).
    let wf_h = if sample_count == 0 {
        82.0_f32.min(avail_body)
    } else if sample_count < 6 {
        112.0_f32.min(avail_body)
    } else if avail_body >= 520.0 {
        136.0
    } else if avail_body >= 360.0 {
        124.0
    } else {
        clamp_f32(avail_body * 0.34, 82.0, 118.0)
    };
    if wf_h >= 60.0 && y + wf_h <= avail_body + 0.5 {
        layout.waterfall_h = wf_h;
        last_end = y + wf_h;
        y = last_end + card_gap;
    }

    // 2. Three Live Area Sparkline Scopes (`FPS`, `BITRATE`, `RTT LATENCY`).
    let rem_scopes = (avail_body - y).max(0.0);
    let scopes_h = if rem_scopes >= 400.0 {
        172.0
    } else if rem_scopes >= 240.0 {
        152.0
    } else if rem_scopes >= 84.0 {
        rem_scopes.min(140.0)
    } else {
        0.0
    };
    if scopes_h >= 84.0 {
        layout.scopes_h = scopes_h;
        last_end = y + scopes_h;
        y = last_end + card_gap;
    }

    // 3. Pipeline Audit (`ENCODER`, `CAPTURE`, `DECODER`, `GPU/HOST`).
    let rem_audit = (avail_body - y).max(0.0);
    let audit_h = if rem_audit >= 220.0 {
        110.0
    } else if rem_audit >= 100.0 {
        100.0
    } else if rem_audit >= 74.0 {
        rem_audit
    } else {
        0.0
    };
    if audit_h >= 74.0 {
        layout.audit_h = audit_h;
        last_end = y + audit_h;
        y = last_end + card_gap;
    }

    // 4. Host Resources (`CPU`, `GPU`, `MEM`).
    let rem_host = (avail_body - y).max(0.0);
    if rem_host >= 48.0 {
        let host_h = if rem_host >= 140.0 { 52.0 } else { 48.0 };
        layout.host_h = host_h;
        last_end = y + host_h;
        y = last_end + card_gap;
    }

    // 5. Dynamic WebSockets (12) / WebRTC (16) telemetry metric tiles.
    let rem_tiles = (avail_body - y).max(0.0);
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    if !tiles.is_empty() && body_w >= 80.0 && rem_tiles >= 30.0 {
        let cols: usize = if body_w >= 340.0 {
            4
        } else if body_w >= 240.0 {
            3
        } else {
            2
        };
        let tile_gap = 4.0;
        let total_rows = tiles.len().div_ceil(cols).max(1);
        let full_at_34 =
            (total_rows as f32) * 34.0 + (total_rows.saturating_sub(1) as f32) * tile_gap;
        let tile_h = if rem_tiles + 0.5 >= full_at_34 {
            34.0
        } else {
            let ideal_all = ((rem_tiles - tile_gap * (total_rows.saturating_sub(1) as f32))
                / (total_rows as f32))
                .floor();
            if ideal_all >= 30.0 {
                ideal_all.min(34.0)
            } else {
                32.0
            }
        };
        let fit_rows =
            (((rem_tiles + tile_gap + 0.5) / (tile_h + tile_gap)).floor() as usize).min(total_rows);
        if fit_rows >= 1 {
            let tiles_h =
                (fit_rows as f32) * tile_h + (fit_rows.saturating_sub(1) as f32) * tile_gap;
            layout.tile_h = tile_h;
            layout.tiles_h = tiles_h;
            last_end = y + tiles_h;
        }
    }

    layout.total_h = last_end;
    layout
}

/// Computes the tight vertical height for the Right Floating Square Telemetry & Scopes Module
/// within `avail_h` so its bottom border ends snugly `10px` below the last rendered card or tile.
fn right_module_height(ctx: &DrawCtx<'_>, width: f32, avail_h: f32) -> f32 {
    let is_touch = ctx.metrics.touch;
    let pad = 8.0;
    let header_h = if is_touch { 56.0 } else { 32.0 };
    let hud_h = if is_touch { TOUCH_MIN_PX } else { 22.0 };
    let body_w = (width - pad * 2.0).max(0.0);
    let top_chrome = header_h + pad + hud_h + GAP;
    let avail_body = (avail_h - top_chrome - MODULE_BOTTOM_PAD).max(0.0);
    if avail_body <= 0.0 {
        return (header_h + pad + hud_h + MODULE_BOTTOM_PAD).min(avail_h);
    }
    let layout = compute_telemetry_layout(ctx, body_w, avail_body);
    if layout.total_h > 0.0 {
        (top_chrome + layout.total_h + MODULE_BOTTOM_PAD).min(avail_h)
    } else {
        (header_h + pad + hud_h + MODULE_BOTTOM_PAD).min(avail_h)
    }
}

/// Tab 0 (`VIDEO`): presets, dual-mode transport, encoder dropdown + direct encoder chips,
/// rate control pills, draggable sliders, visibility-gated conditional knobs, and quick scaling.
///
/// Renders every visible control unconditionally (clipping is enforced by the enclosing scroll
/// viewport) and returns the bottom `y` coordinate of the last rendered element.
fn draw_video_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = draw_video_primary_controls(canvas, ctx, parent_bg, x, start_y, w);
    y = draw_video_sliders_and_toggles(canvas, ctx, parent_bg, x, y, w);
    draw_video_quick_scaling(canvas, ctx, parent_bg, x, y, w)
}

/// Renders the primary Video selection controls (presets, dual-mode transport, encoder dropdown,
/// direct encoder chips, and rate control pills) and returns the next `y` cursor.
fn draw_video_primary_controls(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 23.0 };
    let row_gap = if is_touch { TIGHT_GAP } else { 3.0 };
    let sec_gap = if is_touch { GAP } else { 5.0 };
    let mut y = start_y;

    // 1. File-driven Presets strip (`preset:<id>`).
    y = draw_presets_strip(canvas, ctx, parent_bg, [x, y, w, chip_h], f32::INFINITY);

    // 2. Transport direct pills (`ONLY when r.enable_dual_mode`).
    if r.enable_dual_mode {
        y = draw_kicker(canvas, theme, x, y, w, "TRANSPORT", None);
        let ws_active = ctx.state.snapshot.transport == TransportKind::WebSockets;
        let tp_items = [
            ButtonItem {
                id: "set:transport:websockets".to_owned(),
                label: "WEBSOCKETS".to_owned(),
                icon: None,
                role: ElementRole::Chip,
                active: ws_active,
                tone: if ws_active {
                    ButtonTone::Cyan
                } else {
                    ButtonTone::Neutral
                },
            },
            ButtonItem {
                id: "set:transport:webrtc".to_owned(),
                label: "WEBRTC".to_owned(),
                icon: None,
                role: ElementRole::Chip,
                active: !ws_active,
                tone: if !ws_active {
                    ButtonTone::Cyan
                } else {
                    ButtonTone::Neutral
                },
            },
        ];
        draw_uniform_button_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            &tp_items,
            if is_touch { 10.5 } else { 9.5 },
        );
        y += chip_h + sec_gap;
    }

    if !r.video_settings {
        return y;
    }

    // 3. Real Encoder dropdown trigger + direct-select encoder chips from `allowed_encoders()`.
    let current_enc = active_encoder_raw(ctx.state, &ctx.cond);
    let enc_locked = ctx
        .state
        .settings
        .server_setting("encoder")
        .is_some_and(|s| s.locked);

    let tag = if enc_locked {
        Some(("LOCKED", theme.crimson))
    } else {
        None
    };
    y = draw_kicker(canvas, theme, x, y, w, "VIDEO ENCODER", tag);
    let enc_label = format!("ENCODER: {}", friendly_encoder_name(&current_enc));
    draw_dropdown_trigger(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, chip_h],
        "dropdown:open:encoder",
        &enc_label,
    );
    y += chip_h + row_gap;

    // Direct-select encoder pills (`set:encoder:*`) from `state.allowed_encoders()`.
    let allowed_encs = ctx.state.allowed_encoders();
    if !allowed_encs.is_empty() {
        let enc_items: Vec<ButtonItem<'_>> = allowed_encs
            .iter()
            .map(|enc| {
                let is_active = current_enc.eq_ignore_ascii_case(enc)
                    || (current_enc == "x264enc" && enc == "h264enc");
                ButtonItem {
                    id: format!("set:encoder:{enc}"),
                    label: short_encoder_chip(enc),
                    icon: None,
                    role: ElementRole::Chip,
                    active: is_active,
                    tone: if is_active {
                        ButtonTone::Cyan
                    } else {
                        ButtonTone::Neutral
                    },
                }
            })
            .collect();
        let min_chip_w = if is_touch { TOUCH_MIN_PX } else { 44.0 };
        y = draw_wrapped_button_grid(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, 100_000.0],
            &enc_items,
            chip_h,
            min_chip_w,
            if is_touch { 10.0 } else { 9.0 },
        );
    }

    let is_jpeg = current_enc.eq_ignore_ascii_case("jpeg");

    // 4. Rate Control direct pills (`set:rate_control_mode:cbr` / `crf`) when enabled and not JPEG.
    if r.enable_rate_control && !is_jpeg {
        let allowed_rc = ctx.state.allowed_rate_controls();
        let cur_rc = ctx
            .state
            .settings
            .resolve("rate_control_mode", &ctx.cond)
            .value
            .as_str()
            .unwrap_or("cbr")
            .to_ascii_lowercase();
        let rc_items: Vec<ButtonItem<'_>> = allowed_rc
            .iter()
            .map(|mode| {
                let lower = mode.to_ascii_lowercase();
                let active = cur_rc == lower;
                ButtonItem {
                    id: format!("set:rate_control_mode:{lower}"),
                    label: match lower.as_str() {
                        "cbr" => "RATE: CBR".to_owned(),
                        "crf" => "RATE: CRF".to_owned(),
                        "vbr" => "RATE: VBR".to_owned(),
                        _ => format!("RATE: {}", lower.to_uppercase()),
                    },
                    icon: None,
                    role: ElementRole::Chip,
                    active,
                    tone: if active {
                        ButtonTone::Cyan
                    } else {
                        ButtonTone::Neutral
                    },
                }
            })
            .collect();
        if !rc_items.is_empty() {
            draw_uniform_button_row(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, chip_h],
                &rc_items,
                if is_touch { 10.0 } else { 9.0 },
            );
            y += chip_h + sec_gap;
        }
    }

    y
}

/// Renders all visible Video draggable sliders and conditional boolean toggles unconditionally
/// and returns the next `y` cursor.
fn draw_video_sliders_and_toggles(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    if !ctx.renderable.video_settings {
        return start_y;
    }
    let is_touch = ctx.metrics.touch;
    let slider_h = if is_touch { TOUCH_MIN_PX } else { 38.0 };
    let toggle_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let row_gap = if is_touch { TIGHT_GAP } else { 3.0 };
    let current_enc = active_encoder_raw(ctx.state, &ctx.cond);
    let is_jpeg = current_enc.eq_ignore_ascii_case("jpeg");
    let mut y = start_y;

    // 5. Draggable range sliders (`ElementRole::Slider`).
    if is_jpeg {
        if ctx.state.is_setting_visible("jpeg_quality") {
            let q = resolved_u32(ctx, "jpeg_quality", 40);
            draw_slider_row(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, slider_h],
                &SliderRowSpec {
                    id: "control:video.jpeg_quality",
                    setting_key: "jpeg_quality",
                    label: "JPEG QUALITY",
                    value_text: format!("{q}%"),
                },
            );
            y += slider_h + row_gap;
        }
    } else if ctx.state.is_setting_visible("video_bitrate") {
        let kbps = resolved_u32(ctx, "video_bitrate", 8_000);
        let val_text = if kbps >= 1_000 {
            format!("{:.1} Mbps", kbps as f32 / 1000.0)
        } else {
            format!("{kbps} kbps")
        };
        draw_slider_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, slider_h],
            &SliderRowSpec {
                id: "control:video.bitrate",
                setting_key: "video_bitrate",
                label: "VIDEO BITRATE",
                value_text: val_text,
            },
        );
        y += slider_h + row_gap;
    }

    if ctx.state.is_setting_visible("framerate") {
        let fps = resolved_u32(ctx, "framerate", 60);
        draw_slider_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, slider_h],
            &SliderRowSpec {
                id: "control:video.framerate",
                setting_key: "framerate",
                label: "FRAMERATE",
                value_text: format!("{fps} fps"),
            },
        );
        y += slider_h + row_gap;
    }

    if !is_jpeg && ctx.state.is_setting_visible("video_crf") {
        let crf = resolved_u32(ctx, "video_crf", 25);
        draw_slider_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, slider_h],
            &SliderRowSpec {
                id: "control:video.crf",
                setting_key: "video_crf",
                label: "VIDEO CRF",
                value_text: format!("CRF {crf}"),
            },
        );
        y += slider_h + row_gap;
    }

    if is_jpeg {
        if ctx.state.is_setting_visible("paint_over_jpeg_quality") {
            let pq = resolved_u32(ctx, "paint_over_jpeg_quality", 90);
            draw_slider_row(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, slider_h],
                &SliderRowSpec {
                    id: "control:video.paint_over_jpeg_quality",
                    setting_key: "paint_over_jpeg_quality",
                    label: "PAINT-OVER JPEG",
                    value_text: format!("{pq}%"),
                },
            );
            y += slider_h + row_gap;
        }
    } else if ctx.state.is_setting_visible("video_paintover_crf") {
        let pcrf = resolved_u32(ctx, "video_paintover_crf", 20);
        draw_slider_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, slider_h],
            &SliderRowSpec {
                id: "control:video.paintover_crf",
                setting_key: "video_paintover_crf",
                label: "PAINT-OVER CRF",
                value_text: format!("CRF {pcrf}"),
            },
        );
        y += slider_h + row_gap;
    }

    // 6. Conditional GPU-animated toggle switches gated strictly on `state.is_setting_visible`.
    let video_toggles = [
        (
            "control:video.chroma_444",
            "video_fullcolor",
            "FullColor 4:4:4",
            !is_jpeg,
        ),
        ("control:video.ten_bit", "video_10bit", "10-bit", !is_jpeg),
        (
            "control:video.streaming_mode",
            "video_streaming_mode",
            "Turbo",
            true,
        ),
        (
            "control:video.paint_over",
            "use_paint_over_quality",
            "Paint-Overs",
            true,
        ),
        (
            "control:video.lossless_still",
            "video_lossless_still",
            "Lossless Still",
            !is_jpeg,
        ),
        ("control:video.use_cpu", "use_cpu", "Use CPU", true),
        (
            "control:video.cpu_encode_threading",
            "cpu_encode_threading",
            "CPU Threading",
            true,
        ),
    ];
    for (id, key, label, codec_ok) in video_toggles {
        if !codec_ok || !ctx.state.is_setting_visible(key) {
            continue;
        }
        let on = resolved_bool(ctx, key, false);
        draw_toggle_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, toggle_h],
            &ToggleRowSpec {
                id,
                setting_key: key,
                label,
                on,
            },
        );
        y += toggle_h + row_gap;
    }

    y
}

/// Renders quick Display Scaling controls (DPI dropdown + HiDPI toggle) inside Tab 0 (`VIDEO`)
/// and returns the bottom `y` coordinate.
fn draw_video_quick_scaling(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    if !r.screen_settings {
        return start_y;
    }
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 23.0 };
    let toggle_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let row_gap = if is_touch { TIGHT_GAP } else { 3.0 };
    let mut y = start_y;

    if ctx.state.is_setting_visible("scaling_dpi") {
        y += 2.0;
        y = draw_kicker(canvas, theme, x, y, w, "DISPLAY SCALING", None);
        let dpi = resolved_u32(ctx, "scaling_dpi", 96);
        let pct = ((f64::from(dpi) / 96.0) * 100.0).round() as u32;
        let label = format!("DPI SCALING: {pct}% ({dpi} DPI)");
        draw_dropdown_trigger(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            "dropdown:open:scaling_dpi",
            &label,
        );
        y += chip_h + row_gap;
    }

    if ctx.state.is_setting_visible("use_css_scaling") {
        let on = resolved_bool(ctx, "use_css_scaling", false);
        draw_toggle_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, toggle_h],
            &ToggleRowSpec {
                id: "control:display.hidpi",
                setting_key: "use_css_scaling",
                label: "HiDPI Scaling",
                on,
            },
        );
        y += toggle_h;
    }

    y
}

/// Tab 1 (`DISPLAY`): second-display launch button, DPI & resolution dropdowns, native desktop
/// grab/release hotkey selector, and visibility-gated display/input toggle switches.
fn draw_display_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = draw_display_primary_controls(canvas, ctx, parent_bg, x, start_y, w);
    y = draw_grab_shortcut_selector(canvas, ctx, parent_bg, x, y, w);
    draw_display_toggle_list(canvas, ctx, parent_bg, x, y, w)
}

/// Renders the native desktop Grab / Release Hotkey selector (omitted on web and mobile) and
/// returns the next `y` cursor.
fn draw_grab_shortcut_selector(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    if !ctx.state.show_grab_shortcut_selector() {
        return start_y;
    }
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 28.0 };
    let min_w = (if is_touch { 108.0_f32 } else { 104.0_f32 }).min(w.max(1.0));
    let badge = ctx.state.grab_shortcut_badge();
    let y = draw_kicker(
        canvas,
        theme,
        x,
        start_y,
        w,
        "GRAB / RELEASE HOTKEY",
        Some((&badge, theme.cyan)),
    );
    let items: Vec<ButtonItem<'_>> = GRAB_SHORTCUT_PRESETS
        .iter()
        .map(|&preset| ButtonItem {
            id: format!("set:grab_shortcut:{preset}"),
            label: preset.to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: ctx.state.is_grab_shortcut_preset_active(preset),
            tone: ButtonTone::Cyan,
        })
        .collect();
    draw_wrapped_button_grid(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, 100_000.0],
        &items,
        chip_h,
        min_w,
        if is_touch { 10.5 } else { 9.5 },
    )
}

/// Renders the primary Display controls (`ADD DISPLAY`, DPI scaling, and manual resolution)
/// and returns the next `y` cursor.
fn draw_display_primary_controls(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 28.0 };
    let mut y = start_y;

    // 1. Prominent `ADD DISPLAY (#display2)` CTA when permitted.
    if !r.is_secondary_display && r.second_screen {
        let add_btn = ButtonItem {
            id: "display2:open_picker".to_owned(),
            label: "ADD DISPLAY (#display2)".to_owned(),
            icon: if is_touch {
                None
            } else {
                Some(icons::ui::MONITOR)
            },
            role: ElementRole::Button,
            active: true,
            tone: ButtonTone::Cyan,
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            &add_btn,
            if is_touch { 10.5 } else { 10.0 },
        );
        y += chip_h + GAP;
    }

    if !r.screen_settings {
        return y;
    }

    // 2. Real Scaling DPI & Resolution dropdowns.
    let show_dpi = ctx.state.is_setting_visible("scaling_dpi");
    let show_res = ctx.state.is_setting_visible("manual_resolution");
    if show_dpi || show_res {
        y = draw_kicker(canvas, theme, x, y, w, "SCALING & RESOLUTION", None);
    }
    if show_dpi {
        let dpi = resolved_u32(ctx, "scaling_dpi", 96);
        let pct = ((f64::from(dpi) / 96.0) * 100.0).round() as u32;
        let label = format!("DPI SCALING: {pct}% ({dpi} DPI)");
        draw_dropdown_trigger(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            "dropdown:open:scaling_dpi",
            &label,
        );
        y += chip_h + TIGHT_GAP;
    }

    if show_res {
        let manual = resolved_bool(ctx, "manual_resolution", false);
        let res_label = if manual {
            let mw = resolved_u32(ctx, "manual_width", 1920);
            let mh = resolved_u32(ctx, "manual_height", 1080);
            format!("RESOLUTION: {mw}x{mh}")
        } else {
            "RESOLUTION: MATCH WINDOW".to_owned()
        };
        draw_dropdown_trigger(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            "dropdown:open:resolution",
            &res_label,
        );
        y += chip_h + GAP;
    }

    y
}

/// Renders all visible Display & Input animated toggle rows and returns the bottom `y`.
fn draw_display_toggle_list(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    if !ctx.renderable.screen_settings {
        return start_y;
    }
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let toggle_h = if is_touch { TOUCH_MIN_PX } else { 30.0 };
    let toggles = display_toggles_for(ctx);
    if toggles.is_empty() {
        return start_y;
    }
    let mut y = draw_kicker(canvas, theme, x, start_y, w, "DISPLAY & INPUT", None);
    for (id, key, label) in toggles {
        let on = resolved_bool(ctx, key, false);
        draw_toggle_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, toggle_h],
            &ToggleRowSpec {
                id,
                setting_key: key,
                label,
                on,
            },
        );
        y += toggle_h + TIGHT_GAP;
    }
    y
}

/// Tab 2 (`AUDIO`): draggable bitrate & volume sliders, real audio input/output device dropdowns,
/// and live MPRIS media controls (rendered ONLY when `state.media_player.is_some()`).
fn draw_audio_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    include_streams: bool,
) -> f32 {
    let y = draw_audio_sliders_section(canvas, ctx, parent_bg, x, start_y, w, include_streams);
    draw_audio_devices_and_mpris(canvas, ctx, parent_bg, x, y, w, false)
}

/// Renders live stream toggles (on mobile/narrow) plus Audio Bitrate and Playback Volume sliders,
/// returning the next `y` cursor.
fn draw_audio_sliders_section(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    include_streams: bool,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let slider_h = if is_touch { TOUCH_MIN_PX } else { 42.0 };
    let mut y = start_y;

    if include_streams && !r.is_secondary_display {
        let mut streams: Vec<ButtonItem<'_>> = Vec::with_capacity(5);
        for (enabled, id, lbl, key, def_on) in [
            (r.video_toggle, "stream:video", "VID", "video_enabled", true),
            (r.audio_toggle, "stream:audio", "AUD", "audio_enabled", true),
            (
                r.microphone_toggle,
                "stream:microphone",
                "MIC",
                "microphone_enabled",
                false,
            ),
            (
                r.webcam_toggle,
                "stream:webcam",
                "CAM",
                "webcam_enabled",
                false,
            ),
            (
                r.gamepad_toggle,
                "stream:gamepad",
                "PAD",
                "gamepad_enabled",
                true,
            ),
        ] {
            if enabled {
                let on = stream_is_enabled(ctx, key, def_on);
                streams.push(ButtonItem {
                    id: id.to_owned(),
                    label: lbl.to_owned(),
                    icon: None,
                    role: ElementRole::Toggle,
                    active: on,
                    tone: if on {
                        ButtonTone::Emerald
                    } else {
                        ButtonTone::Neutral
                    },
                });
            }
        }
        if !streams.is_empty() {
            let min_sw = if is_touch { TOUCH_MIN_PX } else { 38.0 };
            y = draw_wrapped_button_grid(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, 100_000.0],
                &streams,
                chip_h,
                min_sw,
                if is_touch { 10.0 } else { 9.5 },
            );
        }
    }

    if r.audio_settings {
        y = draw_kicker(canvas, theme, x, y, w, "AUDIO PIPELINE", None);

        if ctx.state.is_setting_visible("audio_bitrate") {
            let bps = resolved_u32(ctx, "audio_bitrate", 128_000);
            let kbps = if bps >= 1_000 { bps / 1_000 } else { bps };
            draw_slider_row(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, slider_h],
                &SliderRowSpec {
                    id: "control:audio.bitrate",
                    setting_key: "audio_bitrate",
                    label: "OPUS BITRATE",
                    value_text: format!("{kbps} kbps"),
                },
            );
            y += slider_h + TIGHT_GAP;
        }

        let vol = resolved_u32(ctx, "audio_volume", 100).min(100);
        draw_slider_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, slider_h],
            &SliderRowSpec {
                id: "control:audio.volume",
                setting_key: "audio_volume",
                label: "PLAYBACK VOLUME",
                value_text: format!("{vol}%"),
            },
        );
        y += slider_h + GAP;
    }

    y
}

/// Renders Audio Input/Output device dropdowns and the live MPRIS media player card (when active),
/// returning the bottom `y` coordinate.
fn draw_audio_devices_and_mpris(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    show_devices_kicker: bool,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let mut y = start_y;

    if r.audio_settings {
        if show_devices_kicker {
            y = draw_kicker(canvas, theme, x, y, w, "AUDIO DEVICES", None);
        }
        let input_name = selected_audio_device_label(
            &ctx.state.audio_devices.inputs,
            &ctx.state.audio_devices.selected_input,
        );
        draw_dropdown_trigger(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            "dropdown:open:audio_input",
            &format!("INPUT: {input_name}"),
        );
        y += chip_h + TIGHT_GAP;

        let output_name = selected_audio_device_label(
            &ctx.state.audio_devices.outputs,
            &ctx.state.audio_devices.selected_output,
        );
        draw_dropdown_trigger(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            "dropdown:open:audio_output",
            &format!("OUTPUT: {output_name}"),
        );
        y += chip_h + GAP;
    }

    // REAL MPRIS Media Controls: ONLY rendered when `r.media && state.media_player.is_some()`.
    if r.media
        && let Some(ref media) = ctx.state.media_player
    {
        let card_h = chip_h + 74.0;
        draw_mpris_card(canvas, ctx, parent_bg, [x, y, w, card_h], media);
        y += card_h + GAP;
    }

    y
}

/// Renders the live remote MPRIS media player card wired to `media:*` commands.
fn draw_mpris_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    media: &MediaPlayerInfo,
) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let min_card_h = btn_h + 52.0;
    if rect[3] < min_card_h || rect[2] < 120.0 {
        return;
    }

    let card_h = rect[3].min(btn_h + 74.0);
    let card_rect = [rect[0], rect[1], rect[2], card_h];
    let card_bg = theme.card_bg.blend_over(parent_bg);

    ui_kit::chamfer_panel(
        canvas,
        card_rect,
        4.0,
        theme.card_bg,
        theme.border_strong,
        Some(theme.emerald),
    );

    let pad = 8.0;
    let inner_x = card_rect[0] + pad + 2.0;
    let inner_w = (card_rect[2] - pad * 2.0 - 2.0).max(0.0);
    let mut y = card_rect[1] + 6.0;

    let playing = media.state.eq_ignore_ascii_case("playing");
    let state_tag = if playing { "PLAYING" } else { "PAUSED" };
    ui_kit::section_kicker(
        canvas,
        [inner_x, y, inner_w, 14.0],
        "NOW PLAYING (MPRIS)",
        Some((state_tag, if playing { theme.emerald } else { theme.amber })),
        theme.cyan,
    );
    y += 16.0;

    let title = if media.title.trim().is_empty() {
        "Active Media Session"
    } else {
        media.title.trim()
    };
    let subtitle = if media.artist.trim().is_empty() {
        media.album.trim()
    } else {
        media.artist.trim()
    };
    let track_line = if subtitle.is_empty() {
        title.to_owned()
    } else {
        format!("{title} - {subtitle}")
    };
    draw_fitted_text_face(
        canvas,
        [inner_x, y, inner_w, 16.0],
        10.5,
        Face::Bold,
        theme.text_primary,
        TextAlign::Left,
        &track_line,
    );
    y += 18.0;

    // Optional playback progress bar when track length is reported.
    if media.length_secs > 0.0 && y + 10.0 + btn_h <= card_rect[1] + card_h - 6.0 {
        let frac = clamp_f32(media.position_secs / media.length_secs, 0.0, 1.0);
        let prog_rect = [inner_x, y + 2.0, inner_w, 4.0];
        canvas.rounded_rect(prog_rect, 2.0, theme.well_bg);
        let fill_w = (inner_w * frac).max(2.0);
        canvas.grad_h(
            [prog_rect[0], prog_rect[1], fill_w, prog_rect[3]],
            2.0,
            theme.cyan,
            theme.emerald,
        );
        y += 10.0;
    }

    let play_pause_id = if playing { "media:pause" } else { "media:play" };
    let play_pause_lbl = if playing { "PAUSE" } else { "PLAY" };
    let btns = [
        ButtonItem {
            id: "media:previous".to_owned(),
            label: "PREV".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        },
        ButtonItem {
            id: play_pause_id.to_owned(),
            label: play_pause_lbl.to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: playing,
            tone: if playing {
                ButtonTone::Emerald
            } else {
                ButtonTone::Cyan
            },
        },
        ButtonItem {
            id: "media:next".to_owned(),
            label: "NEXT".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        },
        ButtonItem {
            id: "media:stop".to_owned(),
            label: "STOP".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Danger,
        },
    ];
    let btn_y = (card_rect[1] + card_h - pad - btn_h).max(y);
    draw_uniform_button_row(
        canvas,
        ctx,
        card_bg,
        [inner_x, btn_y, inner_w, btn_h],
        &btns,
        if is_touch { 10.0 } else { 9.0 },
    );
}

/// Tab 3 (`TOOLS`): compact `WORKSPACE` action strip, direct translucency, direct stats overlay
/// (on narrow/mobile), policy-gated theme switcher, live gamepad toggles + visualizer, clipboard,
/// sharing links, and viewer grants.
fn draw_tools_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    is_wide: bool,
) -> f32 {
    let y = draw_tools_primary_section(canvas, ctx, parent_bg, x, start_y, w, is_wide);
    draw_tools_secondary_section(canvas, ctx, parent_bg, x, y, w)
}

/// Renders the primary Tools controls (Workspace strip, Surface Opacity, narrow Stats HUD mode,
/// and policy-gated Theme / Style switcher) and returns the next `y` cursor.
fn draw_tools_primary_section(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    is_wide: bool,
) -> f32 {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 24.0 };
    let mut y = start_y;

    // 1. Compact `WORKSPACE` action strip.
    let ws_items = build_workspace_items(ctx, is_wide);
    if !ws_items.is_empty() {
        y = draw_kicker(canvas, theme, x, y, w, "WORKSPACE", None);
        let min_ws_w = if is_touch { TOUCH_MIN_PX } else { 56.0 };
        y = draw_wrapped_button_grid(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, 100_000.0],
            &ws_items,
            chip_h,
            min_ws_w,
            if is_touch { 10.0 } else { 9.0 },
        );
    }

    // 2. Direct Translucency strip (`set:translucency:0..3`).
    let pct_str = format!("{}%", ctx.state.translucency);
    y = draw_kicker(
        canvas,
        theme,
        x,
        y,
        w,
        "SURFACE OPACITY",
        Some((&pct_str, theme.cyan)),
    );
    let active_tier = translucency_index(ctx.state.translucency);
    let tr_labels = ["100%", "88%", "76%", "64%"];
    let tr_items: Vec<ButtonItem<'_>> = (0..4_usize)
        .map(|idx| ButtonItem {
            id: format!("set:translucency:{idx}"),
            label: tr_labels[idx].to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: active_tier == idx,
            tone: if active_tier == idx {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        })
        .collect();
    draw_uniform_button_row(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, chip_h],
        &tr_items,
        if is_touch { 10.0 } else { 9.0 },
    );
    y += chip_h + GAP;

    // 2b. Auto-Hide Activator Pill toggle (`activator:auto_hide`).
    let auto_hide_items = [ButtonItem {
        id: "activator:auto_hide".to_owned(),
        label: if ctx.state.activator.auto_hide {
            "AUTO-HIDE PILL: ON".to_owned()
        } else {
            "AUTO-HIDE PILL: OFF".to_owned()
        },
        icon: None,
        role: ElementRole::Toggle,
        active: ctx.state.activator.auto_hide,
        tone: if ctx.state.activator.auto_hide {
            ButtonTone::Cyan
        } else {
            ButtonTone::Neutral
        },
    }];
    draw_uniform_button_row(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, chip_h],
        &auto_hide_items,
        if is_touch { 10.0 } else { 9.0 },
    );
    y += chip_h + GAP;

    // 3. Direct Floating Stats Overlay selector (`set:stats_overlay:0..2`) on narrow/mobile.
    if !is_wide {
        y = draw_kicker(canvas, theme, x, y, w, "FLOATING STATS HUD", None);
        y = draw_stats_overlay_selector(canvas, ctx, parent_bg, [x, y, w, chip_h]);
    }

    // 4. Theme / Style Switcher (`shell:*`, ONLY when `state.shell_policy.can_switch()`).
    if ctx.state.shell_policy.can_switch() {
        y = draw_kicker(canvas, theme, x, y, w, "THEME / STYLE", None);
        y = draw_shell_switcher_strip(canvas, ctx, parent_bg, [x, y, w, chip_h], f32::INFINITY);
    }

    y
}

/// Renders the secondary Tools controls (Gamepad toggles + visualizer, Clipboard, Share Links,
/// and Viewer Grants) and returns the bottom `y` coordinate.
fn draw_tools_secondary_section(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 24.0 };
    let mut y = start_y;

    // 5. Live Gamepad section (`r.gamepads`): toggles + `ui_kit::live_gamepad_visualizer`.
    if r.gamepads {
        let pad_count = ctx.state.live_gamepads.len();
        let pad_tag = if pad_count == 0 {
            "IDLE".to_owned()
        } else {
            format!("{pad_count} LIVE")
        };
        y = draw_kicker(
            canvas,
            theme,
            x,
            y,
            w,
            "GAMEPAD",
            Some((
                &pad_tag,
                if pad_count > 0 {
                    theme.emerald
                } else {
                    theme.text_muted
                },
            )),
        );
        let pad_btns = [
            ButtonItem {
                id: "gamepad:touch_toggle".to_owned(),
                label: if ctx.state.touch_gamepad_open {
                    "TOUCH: ON".to_owned()
                } else {
                    "TOUCH: OFF".to_owned()
                },
                icon: None,
                role: ElementRole::Toggle,
                active: ctx.state.touch_gamepad_open,
                tone: if ctx.state.touch_gamepad_open {
                    ButtonTone::Emerald
                } else {
                    ButtonTone::Neutral
                },
            },
            ButtonItem {
                id: "gamepad:rumble_toggle".to_owned(),
                label: if ctx.state.gamepad_rumble {
                    "RUMBLE: ON".to_owned()
                } else {
                    "RUMBLE: OFF".to_owned()
                },
                icon: None,
                role: ElementRole::Toggle,
                active: ctx.state.gamepad_rumble,
                tone: if ctx.state.gamepad_rumble {
                    ButtonTone::Cyan
                } else {
                    ButtonTone::Neutral
                },
            },
        ];
        draw_uniform_button_row(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            &pad_btns,
            if is_touch { 10.0 } else { 9.0 },
        );
        y += chip_h + TIGHT_GAP;

        if let Some(pad) = ctx.state.live_gamepads.first() {
            let vis_h = 88.0;
            let vis_rect = [x, y, w, vis_h];
            ui_kit::chamfer_panel(
                canvas,
                vis_rect,
                4.0,
                theme.well_bg,
                theme.border_hairline,
                None,
            );
            let pad_title = if pad.name.trim().is_empty() {
                format!("PAD #{}", pad.index + 1)
            } else {
                pad.name.clone()
            };
            draw_fitted_text_face(
                canvas,
                [x + 6.0, y + 3.0, (w - 12.0).max(0.0), 12.0],
                8.5,
                Face::MonoBold,
                theme.cyan,
                TextAlign::Left,
                &pad_title,
            );
            ui_kit::live_gamepad_visualizer(
                canvas,
                [x + 6.0, y + 16.0, (w - 12.0).max(0.0), vis_h - 20.0],
                pad,
                &theme.palette,
            );
            y += vis_h + GAP;
        }
    }

    // 6. Real Clipboard section (`r.clipboard`).
    if r.clipboard {
        let clip_tag = if ctx.state.clipboard.secret {
            "SECRET"
        } else if ctx.state.clipboard.text.is_empty() {
            "EMPTY"
        } else {
            "SYNCED"
        };
        y = draw_kicker(
            canvas,
            theme,
            x,
            y,
            w,
            "CLIPBOARD",
            Some((clip_tag, theme.text_muted)),
        );
        let clip_btn = ButtonItem {
            id: "clipboard:copy_local".to_owned(),
            label: if ctx.state.clipboard.secret {
                "COPY PROTECTED SECRET".to_owned()
            } else {
                "COPY REMOTE CLIPBOARD".to_owned()
            },
            icon: if is_touch {
                None
            } else {
                Some(icons::ui::CLIPBOARD)
            },
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            &clip_btn,
            if is_touch { 10.0 } else { 9.0 },
        );
        y += chip_h + GAP;
    }

    // 7. Real Sharing Links (`r.sharing`).
    if r.sharing {
        let mut share_btns: Vec<ButtonItem<'_>> = Vec::with_capacity(4);
        if r.enable_shared {
            share_btns.push(ButtonItem {
                id: "share:copy:shared".to_owned(),
                label: "SHARED".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            });
        }
        if r.enable_player2 {
            share_btns.push(ButtonItem {
                id: "share:copy:player2".to_owned(),
                label: "P2".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Neutral,
            });
        }
        if r.enable_player3 {
            share_btns.push(ButtonItem {
                id: "share:copy:player3".to_owned(),
                label: "P3".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Neutral,
            });
        }
        if r.enable_player4 {
            share_btns.push(ButtonItem {
                id: "share:copy:player4".to_owned(),
                label: "P4".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Neutral,
            });
        }
        if !share_btns.is_empty() {
            y = draw_kicker(canvas, theme, x, y, w, "SHARE LINKS", None);
            draw_uniform_button_row(
                canvas,
                ctx,
                parent_bg,
                [x, y, w, chip_h],
                &share_btns,
                if is_touch { 10.0 } else { 9.0 },
            );
            y += chip_h + GAP;
        }
    }

    // 8. Viewer Grants (`grant_input:*`, `grant_pad:*`).
    draw_viewer_grants_section(canvas, ctx, parent_bg, [x, y, w, chip_h], f32::INFINITY)
}

/// Tab 4 (`STATS`): full scrollable telemetry scopes, waterfall, audit, host resources, and all
/// dynamic metric tiles on mobile/narrow, or session pipeline summary beside the Right Telemetry
/// Module on wide viewports.
fn draw_stats_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    is_wide: bool,
) -> f32 {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let mut y = start_y;

    if !is_wide {
        y = draw_stats_overlay_selector(canvas, ctx, parent_bg, [x, y, w, chip_h]);
        y = draw_full_telemetry_column(canvas, ctx, parent_bg, x, y, w);
        let diag = ButtonItem {
            id: "control:telemetry.export_diagnostics".to_owned(),
            label: "EXPORT SESSION DIAGNOSTICS".to_owned(),
            icon: if is_touch {
                None
            } else {
                Some(icons::ui::TERMINAL)
            },
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [x, y, w, chip_h],
            &diag,
            if is_touch { 10.0 } else { 9.5 },
        );
        return y + chip_h;
    }

    // Wide desktop: Right Module already renders live scopes & waterfall; surface live pipeline
    // metadata summary and direct diagnostics export in Tab 4.
    let info = &ctx.state.stream_info;
    let latest = ctx.state.telemetry.latest().copied().unwrap_or_default();
    let card_h = 184.0;
    let card_rect = [x, y, w, card_h];
    ui_kit::chamfer_panel(
        canvas,
        card_rect,
        4.0,
        theme.card_bg,
        theme.border_hairline,
        Some(theme.cyan),
    );
    let pad = 8.0;
    let ix = x + pad + 2.0;
    let iw = (w - pad * 2.0 - 2.0).max(0.0);
    let mut cy = y + 7.0;
    ui_kit::section_kicker(
        canvas,
        [ix, cy, iw, 14.0],
        "STREAM PIPELINE SUMMARY",
        Some((transport_tag(ctx.state.snapshot.transport), theme.cyan)),
        theme.text_secondary,
    );
    cy += 18.0;

    let backend = non_empty_or(&info.backend, "auto");
    let capture = non_empty_or(&info.capture, "default");
    let encoder = live_encoder_display(ctx.state, &ctx.cond);
    let decoder = non_empty_or(&info.decoder_name, "auto");
    let gpu = non_empty_or(&info.gpu_name, "host");
    let rows = [
        ("BACKEND", format!("{backend} / {capture}")),
        (
            "ENCODE",
            format!(
                "{encoder} ({})",
                if info.hardware_encode { "HW" } else { "SW" }
            ),
        ),
        (
            "DECODE",
            format!(
                "{decoder} ({})",
                if info.hardware_decode { "HW" } else { "SW" }
            ),
        ),
        (
            "ZERO-COPY",
            if info.zero_copy {
                "ENABLED"
            } else {
                "DISABLED"
            }
            .to_owned(),
        ),
        ("GPU ADAPTER", gpu.to_owned()),
        (
            "HOST LOAD",
            format!(
                "GPU {:.0}%  CPU {:.0}%  MEM {:.0}%",
                latest.gpu_pct, latest.cpu_pct, latest.mem_pct
            ),
        ),
    ];

    let row_h = 22.0;
    for (key, val) in rows {
        if cy + row_h > card_rect[1] + card_h - 6.0 {
            break;
        }
        canvas.fill_rect([ix, cy, iw, row_h], theme.well_bg);
        canvas.outline([ix, cy, iw, row_h], 2.0, 1.0, theme.border_hairline);
        draw_fitted_text_face(
            canvas,
            [ix + 6.0, cy + 2.0, 76.0, row_h - 4.0],
            9.0,
            Face::MonoBold,
            theme.text_muted,
            TextAlign::Left,
            key,
        );
        draw_fitted_text_face(
            canvas,
            [ix + 84.0, cy + 2.0, (iw - 90.0).max(0.0), row_h - 4.0],
            9.5,
            Face::Mono,
            theme.text_primary,
            TextAlign::Right,
            &val,
        );
        cy += row_h + 4.0;
    }
    y += card_h + GAP;

    let diag = ButtonItem {
        id: "control:telemetry.export_diagnostics".to_owned(),
        label: "EXPORT SESSION DIAGNOSTICS".to_owned(),
        icon: if is_touch {
            None
        } else {
            Some(icons::ui::TERMINAL)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Cyan,
    };
    draw_instrument_button(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, chip_h],
        &diag,
        if is_touch { 10.0 } else { 9.5 },
    );
    y + chip_h
}

/// Renders the full unclipped telemetry stack (waterfall, 3 live scopes, 4-stage audit, host
/// resource meters, and all transport metric tiles) for scrollable single-column mobile views.
fn draw_full_telemetry_column(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    if w < 100.0 {
        return start_y;
    }
    let card_gap = 6.0;
    let mut y = start_y;

    let wf_h = if ctx.state.telemetry.samples().is_empty() {
        86.0
    } else {
        134.0
    };
    draw_waterfall_card(canvas, ctx, parent_bg, [x, y, w, wf_h]);
    y += wf_h + card_gap;

    let scopes_h = 168.0;
    draw_three_scopes_card(canvas, ctx, parent_bg, [x, y, w, scopes_h]);
    y += scopes_h + card_gap;

    let audit_h = 110.0;
    draw_pipeline_audit_card(canvas, ctx, parent_bg, [x, y, w, audit_h]);
    y += audit_h + card_gap;

    let host_h = 54.0;
    draw_host_resources_card(canvas, ctx, parent_bg, [x, y, w, host_h]);
    y += host_h + card_gap;

    y = draw_metric_tiles_grid_full(canvas, ctx, parent_bg, x, y, w);
    y + card_gap
}

/// Renders every transport telemetry tile without clipping rows and returns the bottom `y`.
fn draw_metric_tiles_grid_full(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    if tiles.is_empty() || w < 80.0 {
        return start_y;
    }
    let cols: usize = if w >= 340.0 {
        4
    } else if w >= 240.0 {
        3
    } else {
        2
    };
    let tile_h = 36.0;
    let tile_gap = 4.0;
    let total_rows = tiles.len().div_ceil(cols).max(1);
    let tiles_h = (total_rows as f32) * tile_h + (total_rows.saturating_sub(1) as f32) * tile_gap;
    draw_metric_tiles_grid(canvas, ctx, parent_bg, [x, start_y, w, tiles_h], tile_h);
    start_y + tiles_h
}

/// Renders the Right Floating Square Telemetry & Scopes Module on wide viewports.
fn draw_telemetry_scopes_wing(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let parent_bg = theme.opaque(theme.panel_bg);
    let cut = 5.0;

    canvas.begin_region(RegionKind::Content, "Selkies Telemetry & Scopes", rect);
    if canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 145)
        } else {
            Color::rgba(15, 23, 42, 44)
        };
        canvas.shadow(rect, cut, 14.0, 4.0, shadow_col);
    }
    ui_kit::chamfer_panel(canvas, rect, cut, theme.panel_bg, theme.border_strong, None);

    let pad = 8.0;
    let header_h = if is_touch { 56.0 } else { 32.0 };
    let grid_h = (rect[3] - header_h - 2.0).max(0.0);
    if grid_h >= 12.0 && rect[2] > 4.0 {
        canvas.dot_grid(
            [rect[0] + 2.0, rect[1] + header_h, rect[2] - 4.0, grid_h],
            16.0,
            theme.dot_grid,
        );
    }

    let head_rect = [
        rect[0] + 1.0,
        rect[1] + 1.0,
        (rect[2] - 2.0).max(0.0),
        header_h - 1.0,
    ];
    canvas.chamfer_rect(head_rect, 4.0, theme.panel_header_bg);
    canvas.hairline_h(
        rect[0] + 6.0,
        rect[1] + 1.0,
        (rect[2] - 12.0).max(2.0),
        theme.cyan.with_alpha(165),
    );
    canvas.hairline_h(
        rect[0] + 1.0,
        rect[1] + header_h - 1.0,
        (rect[2] - 2.0).max(0.0),
        theme.border_hairline,
    );
    canvas.chamfer_outline(rect, cut, 1.0, theme.border_strong);

    let header_bg = theme.opaque(theme.panel_header_bg);
    let diag_h = if is_touch { TOUCH_MIN_PX } else { 22.0 };
    let diag_w = if is_touch { 64.0 } else { 76.0 };
    let diag_x = rect[0] + rect[2] - pad - diag_w;
    let diag_y = rect[1] + (header_h - diag_h) * 0.5;
    let diag_btn = ButtonItem {
        id: "modal:diagnostics".to_owned(),
        label: if is_touch {
            "DIAG".to_owned()
        } else {
            "DIAG JSON".to_owned()
        },
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Cyan,
    };
    draw_instrument_button(
        canvas,
        ctx,
        header_bg,
        [diag_x, diag_y, diag_w, diag_h],
        &diag_btn,
        if is_touch { 10.5 } else { 9.5 },
    );

    let live_w = 64.0;
    let live_h = 18.0;
    let live_x = diag_x - 6.0 - live_w;
    let live_y = rect[1] + (header_h - live_h) * 0.5;
    let title_x = rect[0] + pad;
    let title_w = (live_x - title_x - 6.0).max(40.0);
    draw_fitted_text_face(
        canvas,
        [title_x, rect[1] + 2.0, title_w, header_h - 4.0],
        10.5,
        Face::MonoBold,
        theme.text_primary,
        TextAlign::Left,
        "TELEMETRY & SCOPES",
    );
    if live_x > title_x + 60.0 {
        ui_kit::badge_pill(
            canvas,
            [live_x, live_y, live_w, live_h],
            "60HZ LIVE",
            theme.emerald,
            theme.emerald_soft,
            theme.emerald.with_alpha(140),
        );
    }

    let mut body_y = rect[1] + header_h + pad;
    let body_x = rect[0] + pad;
    let body_w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - MODULE_BOTTOM_PAD;

    // Direct Floating Stats HUD selector (`set:stats_overlay:0..2`).
    let hud_h = if is_touch { TOUCH_MIN_PX } else { 22.0 };
    if body_y + hud_h <= max_y + 0.5 {
        body_y =
            draw_stats_overlay_selector(canvas, ctx, parent_bg, [body_x, body_y, body_w, hud_h]);
    }

    let body_rect = [body_x, body_y, body_w, (max_y - body_y).max(0.0)];
    draw_telemetry_body(canvas, ctx, parent_bg, body_rect);

    canvas.end_region();
}

/// Renders the direct 3-mode Floating Stats HUD selector (`set:stats_overlay:0..2`).
fn draw_stats_overlay_selector(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) -> f32 {
    let mode = ctx.state.stats_overlay.mode;
    let is_touch = ctx.metrics.touch;
    let items = [
        ButtonItem {
            id: "set:stats_overlay:0".to_owned(),
            label: "HUD OFF".to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: mode == StatsOverlayMode::Off,
            tone: if mode == StatsOverlayMode::Off {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        },
        ButtonItem {
            id: "set:stats_overlay:1".to_owned(),
            label: "STRIP".to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: mode == StatsOverlayMode::CompactStrip,
            tone: if mode == StatsOverlayMode::CompactStrip {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        },
        ButtonItem {
            id: "set:stats_overlay:2".to_owned(),
            label: "FULL HUD".to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: mode == StatsOverlayMode::FullPanel,
            tone: if mode == StatsOverlayMode::FullPanel {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        },
    ];
    draw_uniform_button_row(
        canvas,
        ctx,
        parent_bg,
        rect,
        &items,
        if is_touch { 10.0 } else { 9.0 },
    );
    rect[1] + rect[3] + GAP
}

/// Renders the Pipeline Latency Waterfall, 3 live Area Sparkline Scopes, real 4-stage Pipeline
/// Audit, live Host Resource Bars (`CPU`, `GPU`, `MEM`), and dynamic WebSockets (12) /
/// WebRTC (16) metric tiles inside `rect`.
fn draw_telemetry_body(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    if rect[2] < 100.0 || rect[3] < 64.0 {
        return;
    }

    // Compact horizontal split for short landscape mobile viewports (e.g. 844x390).
    if rect[3] < 240.0 && rect[2] >= 360.0 {
        let gap = 8.0;
        let left_w = ((rect[2] - gap) * 0.50).floor();
        let right_w = (rect[2] - gap - left_w).max(0.0);
        draw_waterfall_card(canvas, ctx, parent_bg, [rect[0], rect[1], left_w, rect[3]]);
        draw_three_scopes_card(
            canvas,
            ctx,
            parent_bg,
            [rect[0] + left_w + gap, rect[1], right_w, rect[3]],
        );
        return;
    }

    let layout = compute_telemetry_layout(ctx, rect[2], rect[3]);
    let mut y = rect[1];
    let card_gap = 6.0;

    if layout.waterfall_h > 0.0 {
        draw_waterfall_card(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], layout.waterfall_h],
        );
        y += layout.waterfall_h + card_gap;
    }

    if layout.scopes_h > 0.0 {
        draw_three_scopes_card(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], layout.scopes_h],
        );
        y += layout.scopes_h + card_gap;
    }

    if layout.audit_h > 0.0 {
        draw_pipeline_audit_card(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], layout.audit_h],
        );
        y += layout.audit_h + card_gap;
    }

    if layout.host_h > 0.0 {
        draw_host_resources_card(canvas, ctx, parent_bg, [rect[0], y, rect[2], layout.host_h]);
        y += layout.host_h + card_gap;
    }

    if layout.tiles_h > 0.0 {
        draw_metric_tiles_grid(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], layout.tiles_h],
            layout.tile_h,
        );
    }
}

/// Renders the Pipeline Latency Waterfall card: `stacked_waterfall_bar`, 5-column numeric legend,
/// and multi-frame stacked vertical bar history with a dashed `16.7ms budget` line.
fn draw_waterfall_card(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let card_opaque = theme.card_bg.blend_over(parent_bg);

    ui_kit::chamfer_panel(
        canvas,
        rect,
        4.0,
        theme.card_bg,
        theme.border_hairline,
        None,
    );

    let pad = 7.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let mut y = rect[1] + pad;
    let max_y = rect[1] + rect[3] - pad;
    if w < 60.0 || max_y - y < 36.0 {
        return;
    }

    let stages = ctx.state.telemetry.pipeline_waterfall();
    let stage_colors = [
        theme.cyan,
        theme.emerald,
        theme.magenta,
        theme.amber,
        theme.violet,
    ];
    let stage_tags = ["CAP", "ENC", "WIRE", "DEC", "PRES"];
    let total_ms: f32 = stages.iter().map(|s| s.duration_ms.max(0.0)).sum();

    let kicker_h = 15.0;
    let total_tag = format!("TOTAL {total_ms:.1} ms");
    ui_kit::section_kicker(
        canvas,
        [x, y, w, kicker_h],
        "PIPELINE LATENCY WATERFALL",
        Some((&total_tag, theme.cyan)),
        theme.text_secondary,
    );
    y += kicker_h + 5.0;

    // Horizontal stacked bar with 16.7ms frame-budget marker.
    let bar_h = 14.0;
    if y + bar_h <= max_y {
        let bar_rect = [x, y, w, bar_h];
        canvas.fill_rect(bar_rect, theme.well_bg);
        let segs: [(f32, Color); 5] = [
            (stages[0].duration_ms.max(0.1), stage_colors[0]),
            (stages[1].duration_ms.max(0.1), stage_colors[1]),
            (stages[2].duration_ms.max(0.1), stage_colors[2]),
            (stages[3].duration_ms.max(0.1), stage_colors[3]),
            (stages[4].duration_ms.max(0.1), stage_colors[4]),
        ];
        ui_kit::stacked_waterfall_bar(canvas, bar_rect, &segs, 2.0);
        let scale_max = total_ms.max(WATERFALL_MAX_MS);
        let mark_x = x + clamp_f32(FRAME_BUDGET_MS / scale_max, 0.0, 1.0) * w;
        canvas.hairline_v(mark_x, y, bar_h, Color::rgba(255, 255, 255, 190));
        canvas.outline(bar_rect, 2.0, 1.0, theme.border_hairline);
        y += bar_h + 5.0;
    }

    // 5-column numeric stage legend (`CAP | ENC | WIRE | DEC | PRES`).
    let leg_h = 28.0;
    if y + leg_h <= max_y {
        let gap = 3.0;
        let col_w = ((w - gap * 4.0) / 5.0).floor();
        if col_w >= 16.0 {
            for idx in 0..5 {
                let cx = x + (idx as f32) * (col_w + gap);
                let cell = [cx, y, col_w, leg_h];
                canvas.fill_rect(cell, theme.well_bg);
                canvas.outline(cell, 2.0, 1.0, theme.border_hairline);
                canvas.fill_rect([cx + 4.0, y + 5.0, 4.0, 4.0], stage_colors[idx]);
                draw_fitted_text_face(
                    canvas,
                    [cx + 10.0, y + 2.0, (col_w - 12.0).max(0.0), 11.0],
                    8.5,
                    Face::Mono,
                    theme.text_muted,
                    TextAlign::Left,
                    stage_tags[idx],
                );
                let val_str = format!("{:.1}", stages[idx].duration_ms.max(0.0));
                draw_fitted_text_face(
                    canvas,
                    [cx + 4.0, y + 13.0, (col_w - 8.0).max(0.0), 13.0],
                    10.0,
                    Face::MonoBold,
                    theme.text_primary,
                    TextAlign::Left,
                    &val_str,
                );
            }
        }
        y += leg_h + 5.0;
    }

    // Multi-frame stacked vertical bar history with dashed `16.7ms budget` hairline.
    let hist_h = (max_y - y).max(0.0);
    let history = build_waterfall_history(ctx.state);
    if !history.is_empty() && hist_h >= 20.0 {
        let hist_rect = [x, y, w, hist_h];
        canvas.fill_rect(hist_rect, theme.well_bg);
        canvas.outline(hist_rect, 2.0, 1.0, theme.border_hairline);

        let inner_pad = 3.0;
        let chart = [
            hist_rect[0] + inner_pad,
            hist_rect[1] + inner_pad,
            (hist_rect[2] - inner_pad * 2.0).max(0.0),
            (hist_rect[3] - inner_pad * 2.0).max(0.0),
        ];

        let n = history.len().max(1);
        let bar_slot = chart[2] / (n as f32);
        let draw_w = (bar_slot - 1.0).max(1.5).min(bar_slot);
        let chart_bottom = chart[1] + chart[3];

        for (idx, sample) in history.iter().enumerate() {
            let bx = chart[0] + (idx as f32) * bar_slot;
            let vals = [
                sample.capture_ms.max(0.0),
                sample.encode_ms.max(0.0),
                sample.wire_ms.max(0.0),
                sample.decode_ms.max(0.0),
                sample.present_ms.max(0.0),
            ];
            let mut cursor_y = chart_bottom;
            for (s_idx, &ms) in vals.iter().enumerate() {
                let seg_h = ((ms / WATERFALL_MAX_MS) * chart[3]).max(0.0);
                let top_y = (cursor_y - seg_h).max(chart[1]);
                let actual_h = (cursor_y - top_y).max(0.0);
                if actual_h >= 0.5 {
                    canvas.fill_rect([bx, top_y, draw_w, actual_h], stage_colors[s_idx]);
                }
                cursor_y = top_y;
            }
        }

        let budget_y = chart_bottom - (FRAME_BUDGET_MS / WATERFALL_MAX_MS) * chart[3];
        let budget_col = if theme.dark {
            Color::rgba(226, 232, 240, 140)
        } else {
            Color::rgba(15, 23, 42, 120)
        };
        let mut dash_x = chart[0];
        let dash_end = chart[0] + chart[2];
        while dash_x < dash_end {
            let seg = 4.0_f32.min(dash_end - dash_x);
            canvas.hairline_h(dash_x, budget_y, seg, budget_col);
            dash_x += 7.0;
        }
        if chart[3] >= 28.0 {
            draw_fitted_text_face(
                canvas,
                [chart[0] + 3.0, (budget_y - 11.0).max(chart[1]), 92.0, 10.0],
                8.5,
                Face::Mono,
                theme.text_muted,
                TextAlign::Left,
                "16.7ms budget",
            );
            draw_fitted_text_face(
                canvas,
                [chart[0] + chart[2] - 54.0, chart[1], 52.0, 10.0],
                8.5,
                Face::Mono,
                theme.text_muted,
                TextAlign::Right,
                "0..25ms",
            );
        }
    }

    canvas.tag_element(
        "v01_pipeline_waterfall",
        ElementRole::Chart,
        "Pipeline Latency Waterfall",
        rect,
        false,
        false,
        Some(theme.text_primary),
        Some(card_opaque),
    );
}

/// Renders the three live area sparkline oscilloscopes: `FPS` (cyan), `BITRATE` (emerald), and
/// `RTT LATENCY` (amber).
fn draw_three_scopes_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let theme = &ctx.theme;
    let card_opaque = theme.card_bg.blend_over(parent_bg);

    ui_kit::chamfer_panel(
        canvas,
        rect,
        4.0,
        theme.card_bg,
        theme.border_hairline,
        None,
    );

    let pad = 7.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let mut y = rect[1] + pad;
    let max_y = rect[1] + rect[3] - pad;
    if w < 60.0 || max_y - y < 48.0 {
        return;
    }

    let kicker_h = 14.0;
    if rect[3] >= 120.0 {
        ui_kit::section_kicker(
            canvas,
            [x, y, w, kicker_h],
            "LIVE SCOPES",
            Some(("600S RING", theme.text_muted)),
            theme.text_secondary,
        );
        y += kicker_h + 5.0;
    }

    let scope_gap = 5.0;
    let avail_h = (max_y - y).max(0.0);
    let scope_h = ((avail_h - scope_gap * 2.0) / 3.0).floor().max(24.0);

    let fps_series = build_fps_series(ctx.state);
    let mbps_series = build_mbps_series(ctx.state);
    let rtt_series = build_rtt_series(ctx.state);

    let fps_max = fps_series
        .iter()
        .copied()
        .fold(65.0_f32, f32::max)
        .max(65.0);
    let mbps_max = (mbps_series.iter().copied().fold(10.0_f32, f32::max) * 1.25).max(12.0);
    let rtt_max = (rtt_series.iter().copied().fold(16.0_f32, f32::max) * 1.35).max(20.0);

    let scopes = [
        (
            "v01_fps_sparkline",
            "FPS",
            format!("{:.1} fps", live_fps(ctx.state)),
            &fps_series[..],
            fps_max,
            theme.cyan,
        ),
        (
            "v01_bitrate_sparkline",
            "BITRATE",
            format!("{:.1} Mbps", live_mbps(ctx.state)),
            &mbps_series[..],
            mbps_max,
            theme.emerald,
        ),
        (
            "v01_rtt_sparkline",
            "RTT LATENCY",
            format!("{:.1} ms", live_rtt(ctx.state)),
            &rtt_series[..],
            rtt_max,
            theme.amber,
        ),
    ];

    let well_opaque = theme.well_bg.blend_over(card_opaque);
    for (idx, (id, title, val_str, series, max_val, col)) in scopes.iter().enumerate() {
        let sy = y + (idx as f32) * (scope_h + scope_gap);
        if sy + scope_h > max_y + 0.5 {
            break;
        }
        let s_rect = [x, sy, w, scope_h];
        canvas.fill_rect(s_rect, theme.well_bg);
        canvas.outline(s_rect, 2.0, 1.0, theme.border_hairline);

        let head_h = 13.0;
        let head_rect = [s_rect[0] + 5.0, s_rect[1] + 2.0, s_rect[2] - 10.0, head_h];
        let ink = theme.safe_ink(*col, well_opaque);
        draw_fitted_text_face(
            canvas,
            [head_rect[0], head_rect[1], head_rect[2] * 0.52, head_h],
            9.0,
            Face::MonoBold,
            ink,
            TextAlign::Left,
            title,
        );
        draw_fitted_text_face(
            canvas,
            [
                head_rect[0] + head_rect[2] * 0.48,
                head_rect[1],
                head_rect[2] * 0.52,
                head_h,
            ],
            9.5,
            Face::MonoBold,
            ink,
            TextAlign::Right,
            val_str,
        );

        let chart_y = s_rect[1] + head_h + 3.0;
        let chart_h = (s_rect[1] + s_rect[3] - 3.0 - chart_y).max(0.0);
        if chart_h >= 6.0 && s_rect[2] > 10.0 {
            let chart_rect = [s_rect[0] + 4.0, chart_y, s_rect[2] - 8.0, chart_h];
            canvas.hairline_h(
                chart_rect[0],
                chart_rect[1] + chart_rect[3] * 0.5,
                chart_rect[2],
                theme.border_hairline.with_alpha(32),
            );
            canvas.area_sparkline(chart_rect, series, *max_val, *col, col.with_alpha(78));
        }

        canvas.tag_element(
            id,
            ElementRole::Chart,
            title,
            s_rect,
            false,
            false,
            Some(ink),
            Some(well_opaque),
        );
    }
}

/// Renders the real 4-stage Pipeline Audit populated from `state.stream_info`
/// (`ENCODER`, `CAPTURE`, `DECODER`, `GPU/HOST`).
fn draw_pipeline_audit_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let theme = &ctx.theme;
    ui_kit::chamfer_panel(
        canvas,
        rect,
        4.0,
        theme.card_bg,
        theme.border_hairline,
        None,
    );

    let pad = 7.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let mut y = rect[1] + pad;
    let max_y = rect[1] + rect[3] - pad;
    if w < 80.0 || max_y - y < 32.0 {
        return;
    }

    let info = &ctx.state.stream_info;
    let latest = ctx.state.telemetry.latest().copied().unwrap_or_default();

    let head_h = 15.0;
    let health_label = if info.zero_copy {
        "ZERO-COPY"
    } else if info.hardware_encode {
        "HW PIPELINE"
    } else {
        "PIPELINE LIVE"
    };
    ui_kit::section_kicker(
        canvas,
        [x, y, w, head_h],
        "PIPELINE AUDIT",
        Some((health_label, theme.emerald)),
        theme.text_secondary,
    );
    y += head_h + 4.0;

    let enc_name = live_encoder_display(ctx.state, &ctx.cond);
    let cap_detail = if !info.capture.is_empty() && !info.backend.is_empty() {
        format!("{} ({})", info.capture, info.backend)
    } else if !info.capture.is_empty() {
        info.capture.clone()
    } else {
        format!(
            "{}x{}",
            ctx.state.snapshot.telemetry.width.max(1920),
            ctx.state.snapshot.telemetry.height.max(1080)
        )
    };
    let dec_name = if !info.decoder_name.is_empty() {
        format!("{} | {:.1}ms", info.decoder_name, latest.decode_ms)
    } else {
        format!("Decode | {:.1}ms", latest.decode_ms)
    };
    let host_detail = if !info.gpu_name.is_empty() {
        format!("{} | {:.0}%", info.gpu_name, latest.gpu_pct)
    } else {
        format!("GPU {:.0}% | CPU {:.0}%", latest.gpu_pct, latest.cpu_pct)
    };

    let rows = [
        (
            "ENCODER",
            format!("{enc_name} | {:.0}fps", live_fps(ctx.state)),
            if info.hardware_encode { "HW" } else { "SW" },
            if info.hardware_encode {
                theme.emerald
            } else {
                theme.amber
            },
        ),
        (
            "CAPTURE",
            cap_detail,
            if info.zero_copy { "0-CP" } else { "COPY" },
            if info.zero_copy {
                theme.cyan
            } else {
                theme.text_secondary
            },
        ),
        (
            "DECODER",
            dec_name,
            if info.hardware_decode { "HW" } else { "SW" },
            if info.hardware_decode {
                theme.emerald
            } else {
                theme.amber
            },
        ),
        (
            "GPU/HOST",
            host_detail,
            if latest.gpu_pct > 90.0 || latest.cpu_pct > 90.0 {
                "HIGH"
            } else {
                "OK"
            },
            if latest.gpu_pct > 90.0 || latest.cpu_pct > 90.0 {
                theme.amber
            } else {
                theme.emerald
            },
        ),
    ];

    let gap = 3.0;
    let avail_h = (max_y - y).max(0.0);
    let row_h = clamp_f32(((avail_h - gap * 3.0) / 4.0).floor(), 15.0, 21.0);
    let role_w = 56.0;
    let pill_w = 38.0;
    let detail_w = (w - role_w - pill_w - 14.0).max(24.0);

    for (idx, (role, detail, badge, badge_col)) in rows.iter().enumerate() {
        let ry = y + (idx as f32) * (row_h + gap);
        if ry + row_h > max_y + 0.5 {
            break;
        }
        let r_rect = [x, ry, w, row_h];
        canvas.fill_rect(r_rect, theme.well_bg);
        canvas.outline(r_rect, 2.0, 1.0, theme.border_hairline);

        let font_sz = clamp_f32(row_h - 6.0, 8.5, 9.5);
        draw_fitted_text_face(
            canvas,
            [x + 5.0, ry + 1.0, role_w, row_h - 2.0],
            font_sz,
            Face::MonoBold,
            theme.text_muted,
            TextAlign::Left,
            role,
        );
        draw_fitted_text_face(
            canvas,
            [x + 5.0 + role_w + 2.0, ry + 1.0, detail_w, row_h - 2.0],
            font_sz,
            Face::Mono,
            theme.text_primary,
            TextAlign::Left,
            detail,
        );

        let pill_h = clamp_f32(row_h - 4.0, 12.0, 16.0);
        let pill_y = ry + (row_h - pill_h) * 0.5;
        let pill_x = x + w - pill_w - 3.0;
        let pill_bg = badge_col.with_alpha(38).blend_over(theme.well_bg);
        canvas.rounded_rect([pill_x, pill_y, pill_w, pill_h], 2.0, pill_bg);
        canvas.outline(
            [pill_x, pill_y, pill_w, pill_h],
            2.0,
            1.0,
            badge_col.with_alpha(140),
        );
        draw_fitted_text_face(
            canvas,
            [pill_x + 2.0, pill_y + 1.0, pill_w - 4.0, pill_h - 2.0],
            clamp_f32(pill_h - 4.0, 8.0, 9.0),
            Face::MonoBold,
            theme.safe_ink(*badge_col, pill_bg),
            TextAlign::Center,
            badge,
        );
    }
    let _ = parent_bg;
}

/// Renders crisp live Host Resource Bars (`CPU`, `GPU`, `MEM`) right above the metric tiles.
fn draw_host_resources_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let theme = &ctx.theme;
    let card_opaque = theme.card_bg.blend_over(parent_bg);

    ui_kit::chamfer_panel(
        canvas,
        rect,
        4.0,
        theme.card_bg,
        theme.border_hairline,
        None,
    );

    let pad = 6.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let mut y = rect[1] + pad;
    let max_y = rect[1] + rect[3] - pad;
    if w < 84.0 || max_y - y < 28.0 {
        return;
    }

    let latest = ctx.state.telemetry.latest().copied().unwrap_or_default();
    let cpu = clamp_f32(latest.cpu_pct, 0.0, 100.0);
    let gpu = clamp_f32(latest.gpu_pct, 0.0, 100.0);
    let mem = clamp_f32(latest.mem_pct, 0.0, 100.0);
    let peak = cpu.max(gpu).max(mem);
    let (load_tag, load_col) = if peak >= 92.0 {
        ("HIGH LOAD", theme.crimson)
    } else if peak >= 78.0 {
        ("ELEVATED", theme.amber)
    } else {
        ("NOMINAL", theme.emerald)
    };

    let kicker_h = 13.0;
    ui_kit::section_kicker(
        canvas,
        [x, y, w, kicker_h],
        "HOST RESOURCES",
        Some((load_tag, load_col)),
        theme.text_secondary,
    );
    y += kicker_h + 4.0;

    let meter_h = (max_y - y).max(0.0);
    if meter_h < 16.0 {
        return;
    }

    let gap = 4.0;
    let col_w = ((w - gap * 2.0) / 3.0).floor();
    if col_w < 24.0 {
        return;
    }

    let well_opaque = theme.well_bg.blend_over(card_opaque);
    let meters = [
        ("CPU", cpu, theme.cyan),
        ("GPU", gpu, theme.emerald),
        ("MEM", mem, theme.violet),
    ];

    for (idx, (label, pct, base_col)) in meters.iter().enumerate() {
        let cx = x + (idx as f32) * (col_w + gap);
        let cell = [cx, y, col_w, meter_h];
        canvas.fill_rect(cell, theme.well_bg);
        canvas.outline(cell, 2.0, 1.0, theme.border_hairline);

        let bar_col = if *pct >= 92.0 {
            theme.crimson
        } else if *pct >= 80.0 {
            theme.amber
        } else {
            *base_col
        };
        let pct_text = format!("{pct:.0}%");
        let inner_w = (col_w - 8.0).max(0.0);
        let text_h = (meter_h - 8.0).max(9.0);
        draw_fitted_text_face(
            canvas,
            [cx + 4.0, y + 1.0, inner_w * 0.48, text_h],
            8.5,
            Face::MonoBold,
            theme.safe_ink(theme.text_muted, well_opaque),
            TextAlign::Left,
            label,
        );
        draw_fitted_text_face(
            canvas,
            [cx + 4.0 + inner_w * 0.45, y + 1.0, inner_w * 0.55, text_h],
            8.5,
            Face::MonoBold,
            theme.safe_ink(bar_col, well_opaque),
            TextAlign::Right,
            &pct_text,
        );

        let bar_h = 4.0;
        let bar_y = (y + meter_h - bar_h - 3.0).max(y + 1.0);
        let track = [cx + 4.0, bar_y, inner_w, bar_h];
        canvas.rounded_rect(track, 2.0, theme.border_hairline.with_alpha(48));
        let fill_w = (inner_w * (*pct / 100.0)).min(inner_w);
        if fill_w >= 1.5 {
            canvas.rounded_rect([track[0], bar_y, fill_w, bar_h], 2.0, bar_col);
        }
    }

    canvas.tag_element(
        "v01_host_resources",
        ElementRole::Chart,
        "Host Resources",
        rect,
        false,
        false,
        Some(theme.safe_ink(theme.text_primary, card_opaque)),
        Some(card_opaque),
    );
}

/// Renders the dynamic WebSockets (12) or WebRTC (16) telemetry metric tile grid.
fn draw_metric_tiles_grid(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    tile_h: f32,
) {
    let theme = &ctx.theme;
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    if tiles.is_empty() || rect[2] < 80.0 || rect[3] < 30.0 || tile_h < 24.0 {
        return;
    }

    let cols: usize = if rect[2] >= 340.0 {
        4
    } else if rect[2] >= 240.0 {
        3
    } else {
        2
    };
    let tile_gap = 4.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    if tile_w < 16.0 {
        return;
    }
    let well_opaque = theme.well_bg.blend_over(parent_bg);
    let max_y = rect[1] + rect[3];

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = rect[0] + (col as f32) * (tile_w + tile_gap);
        let ty = rect[1] + (row as f32) * (tile_h + tile_gap);
        if ty + tile_h > max_y + 0.5 {
            break;
        }
        draw_telemetry_tile(canvas, theme, well_opaque, [tx, ty, tile_w, tile_h], tile);
    }
}

/// Renders one compact recessed metric tile (`tile:<key>`).
fn draw_telemetry_tile(
    canvas: &mut Canvas,
    theme: &VectorTheme,
    bg_opaque: Color,
    rect: [f32; 4],
    tile: &TelemetryTile,
) {
    canvas.fill_rect(rect, theme.well_bg);
    let border = if tile.warn {
        theme.amber
    } else {
        theme.border_hairline
    };
    canvas.outline(rect, 2.0, 1.0, border);

    let key_label = short_tile_label(tile.key);
    let val_label = if tile.unit.is_empty() {
        tile.value.clone()
    } else {
        format!("{} {}", tile.value, tile.unit)
    };
    let val_color = theme.safe_ink(
        if tile.warn {
            theme.amber
        } else {
            theme.text_primary
        },
        bg_opaque,
    );

    let pad = 4.0;
    let half_h = ((rect[3] - pad * 2.0) * 0.5).floor().max(8.0);
    draw_fitted_text_face(
        canvas,
        [rect[0] + pad, rect[1] + pad, rect[2] - pad * 2.0, half_h],
        8.5,
        Face::Mono,
        theme.text_muted,
        TextAlign::Left,
        key_label,
    );
    draw_fitted_text_face(
        canvas,
        [
            rect[0] + pad,
            rect[1] + pad + half_h,
            rect[2] - pad * 2.0,
            half_h,
        ],
        9.5,
        Face::MonoBold,
        val_color,
        TextAlign::Left,
        &val_label,
    );

    canvas.tag_element(
        &format!("tile:{}", tile.key),
        ElementRole::Label,
        key_label,
        rect,
        false,
        false,
        Some(val_color),
        Some(bg_opaque),
    );
}

/// Renders the chamfered mobile and narrow-viewport instrument deck with a pinned brand/action
/// header, pinned 5-tab strip, clipped scrollable content body (`"shell"` scroll area with kinetic
/// velocity + rubber-band bounce), and cyan phosphor scrollbar.
///
/// Portrait viewports (`360x740`, `390x844`, `412x915`) use a crisp single-column layout; phone
/// landscape viewports (`metrics.is_phone_landscape()`, such as `844x390` and `915x412`) lay out
/// every tab across 2 balanced chamfered columns inside the scrollable viewport.
fn draw_mobile_deck(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let is_touch = ctx.metrics.touch;
    let is_landscape = ctx.metrics.is_phone_landscape();
    let pad =
        (if safe[2] < 380.0 { 4.0_f32 } else { 6.0_f32 }).min((safe[2] * 0.1).min(safe[3] * 0.1));
    let slide_y = clamp_f32(1.0 - ctx.open_t, 0.0, 1.0) * 42.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad + slide_y;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);
    let btn_h = if is_touch {
        TOUCH_MIN_PX.min(inner_h)
    } else {
        30.0_f32.min(inner_h)
    };
    let tab_h = if is_touch {
        TOUCH_MIN_PX.min(inner_h)
    } else {
        26.0_f32.min(inner_h)
    };
    let font_sz = if is_touch { 10.0 } else { 9.5 };
    let header_bg = theme.opaque(theme.panel_header_bg);

    let chrome_pad_y = if is_landscape { 4.0 } else { 6.0 };
    let div_gap = if is_landscape { 5.0 } else { 6.0 };
    let chrome_h = chrome_pad_y + btn_h + div_gap + tab_h + chrome_pad_y;
    let min_bar_w = if is_touch { 256.0 } else { 200.0 };
    let min_body_h = if is_touch { TOUCH_MIN_PX + 16.0 } else { 52.0 };

    // Ultra-tiny viewports (e.g. 64x64 or 200x120 PiP windows): mount a single non-overlapping
    // HIDE control safely inside `safe` rather than squishing chrome bars.
    if inner_w < min_bar_w || inner_h < chrome_h + GAP + min_body_h {
        let single_h = btn_h.min(inner_h).max(1.0);
        let single_y = safe[1] + ((safe[3] - single_h) * 0.5).max(0.0);
        let single_rect = [inner_x, single_y, inner_w.max(1.0), single_h];
        canvas.begin_region(RegionKind::Chrome, "Selkies Compact Bar", single_rect);
        let hide_btn = ButtonItem {
            id: "close_dashboard".to_owned(),
            label: "HIDE".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        };
        draw_instrument_button(canvas, ctx, header_bg, single_rect, &hide_btn, font_sz);
        canvas.end_region();
        return;
    }

    // 1. Pinned Chamfered Top Chrome: Brand + Quick Actions row and 5-Tab Strip.
    let chrome_rect = [inner_x, inner_y, inner_w, chrome_h];
    let chrome_pad_x = if inner_w < 368.0 { 6.0 } else { 8.0 };
    let row_x = inner_x + chrome_pad_x;
    let row_w = (inner_w - chrome_pad_x * 2.0).max(0.0);
    let row1_y = inner_y + chrome_pad_y;

    canvas.begin_region(RegionKind::Chrome, "Selkies Mobile Header", chrome_rect);
    if canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 138)
        } else {
            Color::rgba(15, 23, 42, 42)
        };
        canvas.shadow(chrome_rect, 5.0, 12.0, 3.0, shadow_col);
    }
    ui_kit::chamfer_panel(
        canvas,
        chrome_rect,
        5.0,
        theme.panel_header_bg,
        theme.border_strong,
        None,
    );
    canvas.hairline_h(
        chrome_rect[0] + 6.0,
        chrome_rect[1] + 1.0,
        (chrome_rect[2] - 12.0).max(2.0),
        theme.cyan.with_alpha(165),
    );

    // Quick action buttons on the right of the header (`>= 48px` on touch).
    let stats_on = ctx.state.stats_overlay.mode != StatsOverlayMode::Off;
    let wide_header = is_landscape && row_w >= 580.0;
    let mut header_btns: Vec<(ButtonItem<'_>, f32)> = Vec::with_capacity(6);
    if r.apps {
        header_btns.push((
            ButtonItem {
                id: "apps:open".to_owned(),
                label: "APPS".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if wide_header {
                56.0
            } else if is_touch {
                TOUCH_MIN_PX
            } else {
                44.0
            },
        ));
    }
    if r.files {
        header_btns.push((
            ButtonItem {
                id: "files:open".to_owned(),
                label: "FILES".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if wide_header {
                58.0
            } else if is_touch {
                50.0
            } else {
                46.0
            },
        ));
    }
    if wide_header && r.recording {
        header_btns.push((
            ButtonItem {
                id: "recording:toggle".to_owned(),
                label: if ctx.state.recording.active {
                    "REC*".to_owned()
                } else {
                    "REC".to_owned()
                },
                icon: None,
                role: ElementRole::Toggle,
                active: ctx.state.recording.active,
                tone: if ctx.state.recording.active {
                    ButtonTone::Danger
                } else {
                    ButtonTone::Neutral
                },
            },
            if is_touch { 52.0 } else { 44.0 },
        ));
    }
    header_btns.push((
        ButtonItem {
            id: "stats_overlay:cycle".to_owned(),
            label: "HUD".to_owned(),
            icon: None,
            role: ElementRole::Toggle,
            active: stats_on,
            tone: if stats_on {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        },
        if wide_header {
            52.0
        } else if is_touch {
            TOUCH_MIN_PX
        } else {
            42.0
        },
    ));
    if wide_header {
        header_btns.push((
            ButtonItem {
                id: "theme:toggle".to_owned(),
                label: if ctx.state.theme_dark {
                    "DARK".to_owned()
                } else {
                    "LITE".to_owned()
                },
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Neutral,
            },
            if is_touch { 54.0 } else { 44.0 },
        ));
    }
    if ctx.state.snapshot.capabilities.supports_sealskin_hub {
        header_btns.push((
            ButtonItem {
                id: "session:return_hub".to_owned(),
                label: "HUB".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            },
            if wide_header {
                54.0
            } else if is_touch {
                TOUCH_MIN_PX
            } else {
                44.0
            },
        ));
    }
    header_btns.push((
        ButtonItem {
            id: "close_dashboard".to_owned(),
            label: "HIDE".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        },
        if wide_header {
            54.0
        } else if is_touch {
            TOUCH_MIN_PX
        } else {
            46.0
        },
    ));

    // Preserve space for the Selkies mark + brand title on the left by shedding middle buttons
    // before colliding, always keeping the trailing `HIDE` button intact.
    let min_brand_space = 96.0;
    let calc_btns_w = |btns: &[(ButtonItem<'_>, f32)]| -> f32 {
        btns.iter().map(|(_, bw)| *bw).sum::<f32>()
            + (btns.len().saturating_sub(1) as f32) * TIGHT_GAP
    };
    while header_btns.len() > 1 && calc_btns_w(&header_btns) + min_brand_space + 8.0 > row_w {
        let drop_idx = header_btns.len().saturating_sub(2);
        header_btns.remove(drop_idx);
    }

    let header_has_rec = header_btns.iter().any(|(b, _)| b.id == "recording:toggle");
    let header_has_theme = header_btns.iter().any(|(b, _)| b.id == "theme:toggle");

    let btns_total_w = calc_btns_w(&header_btns);
    let btns_start_x = (row_x + row_w - btns_total_w).max(row_x);
    let mut rx = btns_start_x;
    for (idx, (item, bw)) in header_btns.iter().enumerate() {
        if idx > 0 {
            rx += TIGHT_GAP;
        }
        draw_instrument_button(
            canvas,
            ctx,
            header_bg,
            [rx, row1_y, *bw, btn_h],
            item,
            font_sz,
        );
        rx += *bw;
    }

    // Left brand block: status LED, Selkies mark, `state.app_title()`, and landscape status line.
    let mut lx = row_x;
    let left_limit = (btns_start_x - 8.0).max(lx);
    let cy = row1_y + btn_h * 0.5;
    let led_col = if ctx.state.recording.active {
        theme.crimson
    } else {
        theme.emerald
    };
    if left_limit - lx >= 122.0 {
        let led_pos = [lx + 4.0, cy];
        if canvas.is_gpu() {
            canvas.radial_glow(led_pos, 9.0, led_col.with_alpha(128));
        }
        canvas.circle(led_pos, 3.2, led_col);
        lx += 12.0;
    }
    if left_limit - lx >= 84.0 {
        let mark_sz = (if is_landscape { 24.0_f32 } else { 22.0_f32 }).min(btn_h - 4.0);
        ui_kit::draw_selkies_mark(
            canvas,
            [lx, cy - mark_sz * 0.5, mark_sz, mark_sz],
            theme.cyan,
            theme.emerald,
            Color::hex(0x070a0f),
        );
        lx += mark_sz + 6.0;
    }

    let brand = ctx.brand_upper();
    let brand_font = if is_landscape { 12.0 } else { 11.5 };
    let brand_measure = canvas
        .measure_text_face(Face::MonoBold, brand_font, &brand)
        .0
        .ceil()
        + 4.0;
    let brand_w = brand_measure.min((left_limit - lx).max(0.0));
    if brand_w >= 28.0 {
        let brand_rect = [lx, row1_y + 2.0, brand_w, btn_h - 4.0];
        let brand_ink = theme.safe_ink(theme.cyan, header_bg);
        draw_fitted_text_face(
            canvas,
            brand_rect,
            brand_font,
            Face::MonoBold,
            brand_ink,
            TextAlign::Left,
            &brand,
        );
        canvas.tag_element(
            "brand_title",
            ElementRole::Label,
            &brand,
            brand_rect,
            false,
            false,
            Some(brand_ink),
            Some(header_bg),
        );
        lx += brand_w + 6.0;
    }

    if is_landscape && left_limit - lx >= 96.0 {
        canvas.hairline_v(
            lx,
            row1_y + 8.0,
            (btn_h - 16.0).max(8.0),
            theme.border_hairline,
        );
        lx += 8.0;
        let enc_label = live_encoder_display(ctx.state, &ctx.cond);
        let fps = live_fps(ctx.state);
        let rtt = live_rtt(ctx.state);
        let status_text = format!("{enc_label} | {fps:.0} FPS | {rtt:.0}ms");
        let status_rect = [lx, row1_y + 2.0, (left_limit - lx).max(0.0), btn_h - 4.0];
        let status_ink = theme.safe_ink(theme.text_secondary, header_bg);
        draw_fitted_text_face(
            canvas,
            status_rect,
            10.0,
            Face::Mono,
            status_ink,
            TextAlign::Left,
            &status_text,
        );
        canvas.tag_element(
            "v01_pipeline_status",
            ElementRole::Label,
            &status_text,
            status_rect,
            false,
            false,
            Some(status_ink),
            Some(header_bg),
        );
    }

    // Crisp hairline between brand row and pinned 5-tab strip.
    canvas.hairline_h(
        chrome_rect[0] + 6.0,
        row1_y + btn_h + div_gap * 0.5,
        (chrome_rect[2] - 12.0).max(2.0),
        theme.border_hairline,
    );

    // Pinned 5-tab strip (`VIDEO`, `DISPLAY`, `AUDIO`, `TOOLS`, `STATS`).
    let tab_y = row1_y + btn_h + div_gap;
    let active_tab = ctx.state.active_tab % TAB_TITLES.len();
    let tab_gap = TIGHT_GAP;
    let tab_w = ((row_w - tab_gap * 4.0) / 5.0).floor();
    let tab_labels = if tab_w < 58.0 { TAB_SHORT } else { TAB_TITLES };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];

    let slide_idx = if canvas.is_gpu() {
        clamp_f32(ctx.state.motion.tab_spring.current, 0.0, 4.0)
    } else {
        active_tab as f32
    };
    let indicator_x = row_x + slide_idx * (tab_w + tab_gap);
    if canvas.is_gpu() {
        canvas.focus_glow(
            [indicator_x, tab_y, tab_w, tab_h],
            3.0,
            6.0,
            theme.cyan.with_alpha(64),
        );
    }
    for idx in 0..5 {
        let tx = row_x + (idx as f32) * (tab_w + tab_gap);
        let item = ButtonItem {
            id: tab_ids[idx].to_owned(),
            label: tab_labels[idx].to_owned(),
            icon: None,
            role: ElementRole::Tab,
            active: active_tab == idx,
            tone: if active_tab == idx {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            header_bg,
            [tx, tab_y, tab_w, tab_h],
            &item,
            if is_touch { 10.0 } else { 9.5 },
        );
    }
    canvas.fill_rect(
        [
            indicator_x + 4.0,
            tab_y + tab_h - 2.5,
            (tab_w - 8.0).max(4.0),
            2.5,
        ],
        theme.cyan,
    );
    canvas.end_region();

    // 2. Scrollable Chamfered Body Panel (`RegionKind::Content`).
    let body_panel_y = inner_y + chrome_h + GAP;
    let body_panel_h = (inner_y + inner_h - body_panel_y).max(0.0);
    if body_panel_h < 24.0 {
        return;
    }
    let body_panel_rect = [inner_x, body_panel_y, inner_w, body_panel_h];
    let body_bg = theme.opaque(theme.panel_bg);

    canvas.begin_region(RegionKind::Content, "Selkies Mobile Deck", body_panel_rect);
    if canvas.is_gpu() {
        let shadow_col = if theme.dark {
            Color::rgba(0, 0, 0, 140)
        } else {
            Color::rgba(15, 23, 42, 42)
        };
        canvas.shadow(body_panel_rect, 5.0, 12.0, 3.0, shadow_col);
    }
    ui_kit::chamfer_panel(
        canvas,
        body_panel_rect,
        5.0,
        theme.panel_bg,
        theme.border_strong,
        None,
    );
    canvas.hairline_h(
        body_panel_rect[0] + 6.0,
        body_panel_rect[1] + 1.0,
        (body_panel_rect[2] - 12.0).max(2.0),
        theme.cyan.with_alpha(135),
    );
    if body_panel_rect[2] > 6.0 && body_panel_rect[3] > 12.0 {
        canvas.dot_grid(
            [
                body_panel_rect[0] + 2.0,
                body_panel_rect[1] + 3.0,
                body_panel_rect[2] - 4.0,
                body_panel_rect[3] - 6.0,
            ],
            16.0,
            theme.dot_grid,
        );
    }

    let vp_pad_y = 4.0;
    let body_viewport = [
        body_panel_rect[0] + 2.0,
        body_panel_rect[1] + vp_pad_y,
        (body_panel_rect[2] - 4.0).max(0.0),
        (body_panel_rect[3] - vp_pad_y * 2.0).max(0.0),
    ];
    let content_pad_l = if inner_w < 368.0 { 5.0 } else { 7.0 };
    let content_pad_r = 12.0;
    let content_x = body_viewport[0] + content_pad_l;
    let content_w = (body_viewport[2] - content_pad_l - content_pad_r).max(40.0);
    let top_pad = if is_landscape { 4.0 } else { 6.0 };
    let bottom_pad = 8.0;
    let scroll_y = ctx.state.shell_scroll.visual_offset();
    let start_y = body_viewport[1] + top_pad - scroll_y;

    canvas.push_clip(body_viewport);
    let tab_end_y = if is_landscape && content_w >= 420.0 {
        draw_mobile_landscape_tab(
            canvas, ctx, body_bg, content_x, start_y, content_w, active_tab,
        )
    } else {
        match active_tab {
            0 => draw_video_tab(canvas, ctx, body_bg, content_x, start_y, content_w),
            1 => draw_display_tab(canvas, ctx, body_bg, content_x, start_y, content_w),
            2 => draw_audio_tab(canvas, ctx, body_bg, content_x, start_y, content_w, true),
            3 => draw_tools_tab(canvas, ctx, body_bg, content_x, start_y, content_w, false),
            _ => draw_stats_tab(canvas, ctx, body_bg, content_x, start_y, content_w, false),
        }
    };

    let end_y = draw_mobile_session_bar(
        canvas,
        ctx,
        body_bg,
        content_x,
        tab_end_y + 8.0,
        content_w,
        header_has_rec,
        header_has_theme,
    );
    let content_height = (end_y - start_y).max(0.0) + top_pad + bottom_pad;
    canvas.register_scroll_area("shell", body_viewport, content_height);
    canvas.pop_clip();

    ui_kit::draw_scrollbar(
        canvas,
        body_viewport,
        ctx.state.shell_scroll.pos,
        ctx.state.shell_scroll.overscroll.offset,
        content_height,
        theme.cyan.with_alpha(200),
        theme.well_bg.with_alpha(120),
    );

    canvas.end_region();
}

/// Renders the active tab across 2 balanced chamfered columns inside the scrollable viewport on
/// `metrics.is_phone_landscape()` viewports (`844x390`, `915x412`), returning the bottom `y`.
fn draw_mobile_landscape_tab(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    active_tab: usize,
) -> f32 {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let col_gap = 12.0;
    let col_w = ((w - col_gap) * 0.5).floor();
    let left_x = x;
    let right_x = x + col_w + col_gap;

    let (left_end, right_end) = match active_tab {
        0 => {
            let mut ly =
                draw_video_primary_controls(canvas, ctx, parent_bg, left_x, start_y, col_w);
            ly = draw_video_quick_scaling(canvas, ctx, parent_bg, left_x, ly, col_w);
            let ry =
                draw_video_sliders_and_toggles(canvas, ctx, parent_bg, right_x, start_y, col_w);
            (ly, ry)
        }
        1 => {
            let mut ly =
                draw_display_primary_controls(canvas, ctx, parent_bg, left_x, start_y, col_w);
            ly = draw_grab_shortcut_selector(canvas, ctx, parent_bg, left_x, ly, col_w);
            let ry = draw_display_toggle_list(canvas, ctx, parent_bg, right_x, start_y, col_w);
            (ly, ry)
        }
        2 => {
            let ly =
                draw_audio_sliders_section(canvas, ctx, parent_bg, left_x, start_y, col_w, true);
            let ry =
                draw_audio_devices_and_mpris(canvas, ctx, parent_bg, right_x, start_y, col_w, true);
            (ly, ry)
        }
        3 => {
            let ly =
                draw_tools_primary_section(canvas, ctx, parent_bg, left_x, start_y, col_w, false);
            let ry = draw_tools_secondary_section(canvas, ctx, parent_bg, right_x, start_y, col_w);
            (ly, ry)
        }
        _ => {
            let card_gap = 6.0;
            let mut ly = draw_stats_overlay_selector(
                canvas,
                ctx,
                parent_bg,
                [left_x, start_y, col_w, chip_h],
            );
            let wf_h = if ctx.state.telemetry.samples().is_empty() {
                86.0
            } else {
                134.0
            };
            draw_waterfall_card(canvas, ctx, parent_bg, [left_x, ly, col_w, wf_h]);
            ly += wf_h + card_gap;
            let audit_h = 110.0;
            draw_pipeline_audit_card(canvas, ctx, parent_bg, [left_x, ly, col_w, audit_h]);
            ly += audit_h + card_gap;
            let diag = ButtonItem {
                id: "control:telemetry.export_diagnostics".to_owned(),
                label: "EXPORT SESSION DIAGNOSTICS".to_owned(),
                icon: None,
                role: ElementRole::Button,
                active: false,
                tone: ButtonTone::Cyan,
            };
            draw_instrument_button(
                canvas,
                ctx,
                parent_bg,
                [left_x, ly, col_w, chip_h],
                &diag,
                if is_touch { 10.0 } else { 9.5 },
            );
            ly += chip_h;

            let mut ry = start_y;
            let scopes_h = 168.0;
            draw_three_scopes_card(canvas, ctx, parent_bg, [right_x, ry, col_w, scopes_h]);
            ry += scopes_h + card_gap;
            let host_h = 54.0;
            draw_host_resources_card(canvas, ctx, parent_bg, [right_x, ry, col_w, host_h]);
            ry += host_h + card_gap;
            ry = draw_metric_tiles_grid_full(canvas, ctx, parent_bg, right_x, ry, col_w);
            (ly, ry)
        }
    };

    let max_end = left_end.max(right_end);
    let div_h = (max_end - start_y).max(0.0);
    if div_h >= 24.0 {
        canvas.hairline_v(
            left_x + col_w + col_gap * 0.5,
            start_y + 2.0,
            (div_h - 4.0).max(0.0),
            theme.border_hairline,
        );
    }
    max_end
}

/// Renders the capability-gated `SESSION & DISPLAY MODE` quick action bar at the bottom of the
/// scrollable mobile deck body (`WIN`, `FULL`, `SEAM`, `REC`, `CMD`, `DIAG`, `DARK/LITE`, `HUB`,
/// `DISC`) without duplicating buttons already mounted in the pinned header.
#[expect(
    clippy::too_many_arguments,
    reason = "mobile session footer takes canvas, context, backing fill, layout bounds, and header deduplication flags"
)]
fn draw_mobile_session_bar(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    header_has_rec: bool,
    header_has_theme: bool,
) -> f32 {
    let theme = &ctx.theme;
    let r = &ctx.renderable;
    let caps = ctx.state.snapshot.capabilities;
    let is_touch = ctx.metrics.touch;
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 28.0 };

    canvas.hairline_h(x, start_y, w, theme.border_hairline);
    let y = draw_kicker(canvas, theme, x, start_y + 6.0, w, "SESSION & MODE", None);

    let mut items: Vec<ButtonItem<'_>> = Vec::with_capacity(9);
    items.push(ButtonItem {
        id: "mode:windowed".to_owned(),
        label: "WIN".to_owned(),
        icon: None,
        role: ElementRole::Chip,
        active: ctx.state.snapshot.display_mode == DisplayMode::Windowed,
        tone: if ctx.state.snapshot.display_mode == DisplayMode::Windowed {
            ButtonTone::Cyan
        } else {
            ButtonTone::Neutral
        },
    });
    if r.fullscreen {
        items.push(ButtonItem {
            id: "mode:fullscreen".to_owned(),
            label: "FULL".to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: ctx.state.snapshot.display_mode == DisplayMode::Fullscreen,
            tone: if ctx.state.snapshot.display_mode == DisplayMode::Fullscreen {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        });
    }
    if caps.supports_seamless {
        items.push(ButtonItem {
            id: "mode:seamless".to_owned(),
            label: "SEAM".to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active: ctx.state.snapshot.display_mode == DisplayMode::Seamless,
            tone: if ctx.state.snapshot.display_mode == DisplayMode::Seamless {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        });
    }
    if r.recording && !header_has_rec {
        items.push(ButtonItem {
            id: "recording:toggle".to_owned(),
            label: if ctx.state.recording.active {
                "REC*".to_owned()
            } else {
                "REC".to_owned()
            },
            icon: None,
            role: ElementRole::Toggle,
            active: ctx.state.recording.active,
            tone: if ctx.state.recording.active {
                ButtonTone::Danger
            } else {
                ButtonTone::Neutral
            },
        });
    }
    items.push(ButtonItem {
        id: "modal:palette".to_owned(),
        label: "CMD".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Cyan,
    });
    items.push(ButtonItem {
        id: "modal:diagnostics".to_owned(),
        label: "DIAG".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    if !header_has_theme {
        items.push(ButtonItem {
            id: "theme:toggle".to_owned(),
            label: if ctx.state.theme_dark {
                "DARK".to_owned()
            } else {
                "LITE".to_owned()
            },
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        });
    }
    if caps.supports_sealskin_hub {
        items.push(ButtonItem {
            id: "hub:open".to_owned(),
            label: "HUB".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        });
    }
    items.push(ButtonItem {
        id: "disconnect".to_owned(),
        label: "DISC".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Danger,
    });

    let min_w = if is_touch { 68.0 } else { 52.0 };
    draw_wrapped_button_grid(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, 100_000.0],
        &items,
        chip_h,
        min_w,
        if is_touch { 10.0 } else { 9.0 },
    )
}

/// Renders the file-driven quality presets selector strip (`preset:<id>`).
fn draw_presets_strip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if ctx.state.presets.presets.is_empty() || rect[1] + rect[3] > max_y + 0.5 {
        return rect[1];
    }
    let min_item = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        56.0
    };
    let raw_fit = ((rect[2] + TIGHT_GAP) / (min_item + TIGHT_GAP))
        .floor()
        .max(1.0) as usize;
    let max_fit = clamp_usize(raw_fit, 1, 4);
    let count = ctx.state.presets.presets.len().min(max_fit);
    if count == 0 {
        return rect[1];
    }
    let item_w =
        ((rect[2] - TIGHT_GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    if item_w < 8.0 {
        return rect[1];
    }
    for (idx, preset) in ctx.state.presets.presets.iter().take(count).enumerate() {
        let active = ctx.state.active_preset_id.as_deref() == Some(preset.id.as_str());
        let font_sz = if ctx.metrics.touch { 10.0 } else { 9.0 };
        let upper = preset.label.to_uppercase();
        let label = if canvas.measure_text_face(Face::MonoBold, font_sz, &upper).0 > (item_w - 10.0)
        {
            compact_preset_label(&upper)
        } else {
            upper
        };
        let item = ButtonItem {
            id: format!("preset:{}", preset.id),
            label,
            icon: None,
            role: ElementRole::Chip,
            active,
            tone: if active {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [
                rect[0] + (idx as f32) * (item_w + TIGHT_GAP),
                rect[1],
                item_w,
                rect[3],
            ],
            &item,
            font_sz,
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders the policy-gated Theme / Style switcher strip (`shell:*`) ONLY inside Tools.
fn draw_shell_switcher_strip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if !ctx.state.shell_policy.can_switch() || rect[1] + rect[3] > max_y + 0.5 {
        return rect[1];
    }
    let policy = ctx.state.shell_policy.normalized();
    let count = policy.allowed.len();
    if count == 0 {
        return rect[1];
    }
    let item_w =
        ((rect[2] - TIGHT_GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    if item_w < 8.0 {
        return rect[1];
    }
    for (idx, shell) in policy.allowed.iter().copied().enumerate() {
        let active = ctx.state.active_shell == shell;
        let item = ButtonItem {
            id: format!("shell:{}", shell.as_str()),
            label: shell_theme_label(shell).to_owned(),
            icon: None,
            role: ElementRole::Chip,
            active,
            tone: if active {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [
                rect[0] + (idx as f32) * (item_w + TIGHT_GAP),
                rect[1],
                item_w,
                rect[3],
            ],
            &item,
            if ctx.metrics.touch { 9.5 } else { 9.0 },
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders Viewer Grants toggle rows (`grant_input:*`, `grant_pad:*`) inside Tools.
fn draw_viewer_grants_section(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if ctx.state.viewer_grants.is_empty() || rect[1] + rect[3] + 19.0 > max_y + 0.5 {
        return rect[1];
    }
    let theme = &ctx.theme;
    let mut y = rect[1];
    let kicker_h = 15.0;
    let count_str = format!("{}", ctx.state.viewer_grants.len());
    ui_kit::section_kicker(
        canvas,
        [rect[0], y, rect[2], kicker_h],
        "VIEWER GRANTS",
        Some((&count_str, theme.text_muted)),
        theme.cyan,
    );
    y += kicker_h + 4.0;

    let col_w = ((rect[2] - TIGHT_GAP) * 0.5).floor();
    for entry in ctx.state.viewer_grants.iter().take(2) {
        if y + rect[3] > max_y + 0.5 {
            break;
        }
        let short_name = entry
            .label
            .split_whitespace()
            .next()
            .unwrap_or(&entry.label);
        let in_item = ButtonItem {
            id: format!("grant_input:{}", entry.client_id),
            label: format!(
                "{short_name} IN:{}",
                if entry.has_input { "ON" } else { "OFF" }
            ),
            icon: None,
            role: ElementRole::Toggle,
            active: entry.has_input,
            tone: if entry.has_input {
                ButtonTone::Emerald
            } else {
                ButtonTone::Neutral
            },
        };
        let pad_lbl = match entry.pad_slot {
            Some(slot) if entry.has_pad => format!("{short_name} P{slot}"),
            _ => format!(
                "{short_name} PAD:{}",
                if entry.has_pad { "ON" } else { "OFF" }
            ),
        };
        let pad_item = ButtonItem {
            id: format!("grant_pad:{}", entry.client_id),
            label: pad_lbl,
            icon: None,
            role: ElementRole::Toggle,
            active: entry.has_pad,
            tone: if entry.has_pad {
                ButtonTone::Cyan
            } else {
                ButtonTone::Neutral
            },
        };
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, col_w, rect[3]],
            &in_item,
            if ctx.metrics.touch { 10.0 } else { 9.0 },
        );
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [
                rect[0] + col_w + TIGHT_GAP,
                y,
                rect[2] - col_w - TIGHT_GAP,
                rect[3],
            ],
            &pad_item,
            if ctx.metrics.touch { 10.0 } else { 9.0 },
        );
        y += rect[3] + TIGHT_GAP;
    }
    y + 2.0
}

/// Renders a real floating dropdown trigger (`dropdown:open:*`) with chevron indicator.
fn draw_dropdown_trigger(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(id);
    let hover_t = ctx.hover_t(canvas, id);
    let is_open = ctx
        .state
        .open_dropdown
        .as_ref()
        .is_some_and(|dd| id == format!("dropdown:open:{}", dd.setting_key));

    let base = theme.row_bg.blend_over(parent_bg);
    let fill = if focused || is_open {
        theme.cyan_soft.blend_over(base)
    } else if hover_t > 0.01 {
        base.lerp(theme.palette.surface_3.blend_over(base), hover_t * 0.7)
    } else {
        base
    };
    let cut = if rect[3] >= 40.0 { 4.0 } else { 3.0 };

    if (focused || hover_t > 0.05) && canvas.is_gpu() {
        let alpha = if focused {
            128
        } else {
            clamp_f32((72.0 * hover_t).round(), 0.0, 255.0) as u8
        };
        canvas.focus_glow(rect, 3.0, 7.0, theme.cyan.with_alpha(alpha));
    }

    canvas.chamfer_rect(rect, cut, fill);
    canvas.chamfer_outline(
        rect,
        cut,
        if focused || is_open { 2.0 } else { 1.0 },
        if focused || is_open {
            theme.cyan
        } else if hover_t > 0.1 {
            theme.cyan.with_alpha(150)
        } else {
            theme.border_strong
        },
    );

    let ink = theme.safe_ink(theme.text_primary, fill);
    let chev_w = 18.0;
    let pad_x = 8.0;
    let font_sz = if ctx.metrics.touch { 10.5 } else { 9.5 };
    draw_fitted_text_face(
        canvas,
        [
            rect[0] + pad_x,
            rect[1] + 2.0,
            (rect[2] - pad_x * 2.0 - chev_w).max(0.0),
            rect[3] - 4.0,
        ],
        font_sz,
        Face::MonoBold,
        ink,
        TextAlign::Left,
        label,
    );
    canvas.icon(
        [
            rect[0] + rect[2] - pad_x - chev_w + 2.0,
            rect[1] + 2.0,
            chev_w - 2.0,
            rect[3] - 4.0,
        ],
        12.0,
        icons::ui::CHEVRON_DOWN,
        theme.safe_ink(theme.cyan, fill),
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(ink),
        Some(fill),
    );
}

/// Renders one draggable Selkies range slider row (`ElementRole::Slider`) using
/// [`widgets::slider_fraction_for_setting`] and [`ui_kit::slider_bar`].
fn draw_slider_row(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &SliderRowSpec<'_>,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(spec.id);
    let hover_t = ctx.hover_t(canvas, spec.id);
    let base = theme.row_bg.blend_over(parent_bg);
    let fill = if focused {
        theme.row_focus_bg.blend_over(parent_bg)
    } else if hover_t > 0.01 {
        base.lerp(theme.palette.surface_3.blend_over(base), hover_t * 0.65)
    } else {
        base
    };

    if (focused || hover_t > 0.05) && canvas.is_gpu() {
        let alpha = if focused {
            128
        } else {
            clamp_f32((68.0 * hover_t).round(), 0.0, 255.0) as u8
        };
        canvas.focus_glow(rect, 3.0, 7.0, theme.cyan.with_alpha(alpha));
    }

    let border = if focused {
        theme.cyan
    } else if hover_t > 0.1 {
        theme.cyan.with_alpha(140)
    } else {
        theme.border_hairline
    };
    ui_kit::chamfer_panel(canvas, rect, 3.0, fill, border, Some(theme.cyan));
    if focused {
        canvas.chamfer_outline(rect, 3.0, 2.0, theme.cyan);
    }

    let pad_x = 9.0;
    let inner_w = (rect[2] - pad_x * 2.0).max(0.0);
    let top_y = rect[1] + 4.0;
    let top_h = ((rect[3] - 8.0) * 0.44).floor().max(13.0);

    let val_w = 78.0_f32.min(inner_w * 0.45);
    let lbl_w = (inner_w - val_w - 6.0).max(20.0);
    let lbl_ink = theme.safe_ink(theme.text_primary, fill);
    let val_ink = theme.safe_ink(theme.cyan, fill);

    draw_fitted_text_face(
        canvas,
        [rect[0] + pad_x, top_y, lbl_w, top_h],
        9.5,
        Face::MonoBold,
        lbl_ink,
        TextAlign::Left,
        spec.label,
    );
    draw_fitted_text_face(
        canvas,
        [rect[0] + pad_x + inner_w - val_w, top_y, val_w, top_h],
        9.5,
        Face::MonoBold,
        val_ink,
        TextAlign::Right,
        &spec.value_text,
    );

    let bar_y = top_y + top_h + 2.0;
    let bar_h = (rect[1] + rect[3] - 4.0 - bar_y).max(12.0);
    let frac = widgets::slider_fraction_for_setting(spec.setting_key, ctx.state);
    ui_kit::slider_bar(
        canvas,
        [rect[0] + pad_x, bar_y, inner_w, bar_h],
        frac,
        theme.cyan,
        theme.emerald,
        theme.well_bg,
        Color::WHITE,
        focused || hover_t > 0.25,
    );

    canvas.tag_element(
        spec.id,
        ElementRole::Slider,
        spec.label,
        rect,
        focused,
        true,
        Some(lbl_ink),
        Some(fill),
    );
}

/// Renders one animated boolean toggle row using [`ui_kit::toggle_switch_animated`].
fn draw_toggle_row(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &ToggleRowSpec<'_>,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(spec.id);
    let hover_t = ctx.hover_t(canvas, spec.id);
    let base = theme.row_bg.blend_over(parent_bg);
    let fill = if focused {
        theme.row_focus_bg.blend_over(parent_bg)
    } else if hover_t > 0.01 {
        base.lerp(theme.palette.surface_3.blend_over(base), hover_t * 0.65)
    } else {
        base
    };

    if (focused || hover_t > 0.05) && canvas.is_gpu() {
        let alpha = if focused {
            128
        } else {
            clamp_f32((64.0 * hover_t).round(), 0.0, 255.0) as u8
        };
        canvas.focus_glow(rect, 3.0, 6.0, theme.cyan.with_alpha(alpha));
    }

    let accent_bar = if spec.on {
        Some(theme.emerald)
    } else {
        Some(theme.border_strong)
    };
    let border = if focused {
        theme.cyan
    } else if hover_t > 0.1 {
        theme.cyan.with_alpha(140)
    } else {
        theme.border_hairline
    };
    ui_kit::chamfer_panel(canvas, rect, 3.0, fill, border, accent_bar);
    if focused {
        canvas.chamfer_outline(rect, 3.0, 2.0, theme.cyan);
    }

    let sw_w = 34.0;
    let sw_h = if rect[3] < 28.0 {
        16.0_f32.min((rect[3] - 6.0).max(12.0))
    } else {
        18.0_f32.min((rect[3] - 6.0).max(12.0))
    };
    let sw_x = rect[0] + rect[2] - 8.0 - sw_w;
    let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;
    let slide_t = ctx.state.motion.toggle_value(spec.setting_key, spec.on);
    ui_kit::toggle_switch_animated(
        canvas,
        [sw_x, sw_y, sw_w, sw_h],
        slide_t,
        theme.cyan,
        theme.emerald,
        theme.well_bg,
        focused,
        hover_t > 0.25,
    );

    let lbl_ink = theme.safe_ink(theme.text_primary, fill);
    let left_x = rect[0] + 10.0;
    let lbl_w = (sw_x - left_x - 8.0).max(20.0);
    draw_fitted_text_face(
        canvas,
        [left_x, rect[1] + 2.0, lbl_w, rect[3] - 4.0],
        if ctx.metrics.touch { 10.5 } else { 9.5 },
        Face::Bold,
        lbl_ink,
        TextAlign::Left,
        spec.label,
    );

    canvas.tag_element(
        spec.id,
        ElementRole::Toggle,
        spec.label,
        rect,
        focused,
        true,
        Some(lbl_ink),
        Some(fill),
    );
}

/// Draws a section kicker unconditionally and returns the next vertical cursor (`y + 17.0`).
fn draw_kicker(
    canvas: &mut Canvas,
    theme: &VectorTheme,
    x: f32,
    y: f32,
    w: f32,
    title: &str,
    right_tag: Option<(&str, Color)>,
) -> f32 {
    let kicker_h = 14.0;
    ui_kit::section_kicker(canvas, [x, y, w, kicker_h], title, right_tag, theme.cyan);
    y + kicker_h + 3.0
}

/// Draws a multi-row wrapped grid of buttons ensuring every button meets `min_w` (touch-safe).
#[expect(
    clippy::too_many_arguments,
    reason = "wrapped chip grid takes canvas, draw context, backing fill, bounds, items, row height, minimum width, and font size"
)]
fn draw_wrapped_button_grid(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[ButtonItem<'_>],
    row_h: f32,
    min_w: f32,
    font_size: f32,
) -> f32 {
    if items.is_empty() || min_w <= 0.0 || row_h <= 0.0 || rect[2] < min_w || rect[3] + 0.5 < row_h
    {
        return rect[1];
    }
    let denom = (min_w + TIGHT_GAP).max(1.0);
    let raw_cols = ((rect[2] + TIGHT_GAP) / denom).floor().max(1.0) as usize;
    let cols = clamp_usize(raw_cols, 1, items.len().max(1));
    let max_y = rect[1] + rect[3];
    let mut y = rect[1];

    for chunk in items.chunks(cols) {
        if chunk.is_empty() || y + row_h > max_y + 0.5 {
            break;
        }
        let n = chunk.len();
        let item_w = ((rect[2] - TIGHT_GAP * (n.saturating_sub(1) as f32)) / (n as f32)).floor();
        if item_w < 8.0 {
            break;
        }
        for (idx, item) in chunk.iter().enumerate() {
            let bx = rect[0] + (idx as f32) * (item_w + TIGHT_GAP);
            draw_instrument_button(
                canvas,
                ctx,
                parent_bg,
                [bx, y, item_w, row_h],
                item,
                font_size,
            );
        }
        y += row_h + TIGHT_GAP;
    }
    y + 2.0
}

/// Draws a uniform single-row group of VECTOR-01 instrument buttons across `rect`.
fn draw_uniform_button_row(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[ButtonItem<'_>],
    font_size: f32,
) {
    let count = items.len();
    if count == 0 || rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let gap = if count >= 5 { TIGHT_GAP } else { GAP };
    let total_gap = gap * (count.saturating_sub(1) as f32);
    let item_w = ((rect[2] - total_gap) / (count as f32)).floor();
    if item_w < 8.0 {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + gap);
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [x, rect[1], item_w, rect[3]],
            item,
            font_size,
        );
    }
}

/// Draws one chamfered VECTOR-01 instrument button, toggle, or tab with GPU hover interpolation
/// and WCAG-safe composited ink.
fn draw_instrument_button(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    item: &ButtonItem<'_>,
    font_size: f32,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(item.id.as_str());
    let hover_t = ctx.hover_t(canvas, &item.id);
    let base = theme.card_bg.blend_over(parent_bg);

    let (mut fill, border, raw_fg, glow_col) = match item.tone {
        ButtonTone::Cyan => {
            let f = theme.cyan_soft.blend_over(base);
            let ink = if theme.dark {
                theme.cyan
            } else {
                theme.text_primary
            };
            (f, theme.cyan, ink, theme.cyan)
        }
        ButtonTone::Emerald => {
            let f = theme.emerald_soft.blend_over(base);
            let ink = if theme.dark {
                theme.emerald
            } else {
                theme.text_primary
            };
            (f, theme.emerald, ink, theme.emerald)
        }
        ButtonTone::Danger => {
            let f = if item.active {
                theme.crimson_soft.blend_over(base)
            } else {
                base
            };
            let ink = if item.active && !theme.dark {
                theme.text_primary
            } else {
                theme.crimson
            };
            (f, theme.crimson, ink, theme.crimson)
        }
        ButtonTone::Neutral => {
            let f = if focused {
                theme.palette.surface_3.blend_over(base)
            } else {
                base
            };
            let b = if focused {
                theme.cyan
            } else {
                theme.border_hairline
            };
            (f, b, theme.text_primary, theme.cyan)
        }
    };

    if hover_t > 0.01 && !focused {
        let lift = if theme.dark { Color::WHITE } else { theme.cyan };
        fill = fill.lerp(lift, hover_t * 0.08);
    }
    let fg = theme.safe_ink(raw_fg, fill);

    let cut = if rect[3] >= 40.0 { 4.0 } else { 2.5 };
    if canvas.is_gpu() {
        if focused {
            canvas.focus_glow(rect, 3.0, 8.0, theme.cyan.with_alpha(128));
        } else if hover_t > 0.05 {
            let a = clamp_f32((82.0 * hover_t).round(), 0.0, 255.0) as u8;
            canvas.focus_glow(rect, 3.0, 6.0, glow_col.with_alpha(a));
        } else if item.active {
            canvas.focus_glow(rect, 3.0, 5.0, glow_col.with_alpha(64));
        }
    }

    canvas.chamfer_rect(rect, cut, fill);
    let stroke_w = if focused { 2.0 } else { 1.0 };
    let stroke_col = if focused {
        theme.cyan
    } else if hover_t > 0.1 {
        border.lerp(theme.cyan, hover_t * 0.7)
    } else {
        border
    };
    canvas.chamfer_outline(rect, cut, stroke_w, stroke_col);

    let pad_x = 5.0;
    let inner_w = (rect[2] - pad_x * 2.0).max(0.0);
    let inner_h = (rect[3] - 4.0).max(0.0);
    if let Some(glyph) = item.icon
        && inner_w >= 46.0
    {
        let icon_sz = (font_size + 2.0).min(inner_h - 2.0).max(10.0);
        let icon_w = icon_sz + 2.0;
        let text_w = (inner_w - icon_w - 3.0).max(0.0);
        let fitted = canvas.fit_text_face(Face::MonoBold, font_size, &item.label, text_w);
        let measured_tw = canvas
            .measure_text_face(Face::MonoBold, font_size, &fitted)
            .0;
        let group_w = (icon_w + 3.0 + measured_tw).min(inner_w);
        let start_x = rect[0] + (rect[2] - group_w) * 0.5;
        canvas.icon(
            [start_x, rect[1] + 2.0, icon_w, inner_h],
            icon_sz,
            glyph,
            fg,
        );
        draw_fitted_text_face(
            canvas,
            [
                start_x + icon_w + 3.0,
                rect[1] + 2.0,
                (rect[0] + rect[2] - pad_x - (start_x + icon_w + 3.0)).max(0.0),
                inner_h,
            ],
            font_size,
            Face::MonoBold,
            fg,
            TextAlign::Left,
            &item.label,
        );
    } else {
        draw_fitted_text_face(
            canvas,
            [rect[0] + pad_x, rect[1] + 2.0, inner_w, inner_h],
            font_size,
            Face::MonoBold,
            fg,
            TextAlign::Center,
            &item.label,
        );
    }

    canvas.tag_element(
        &item.id,
        item.role,
        &item.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(fill),
    );
}

/// Truncates `text` cleanly via [`Canvas::fit_text_face`] and clamps `size` to `rect[3]` so
/// `TextClipped` never fires on any viewport or font face.
fn draw_fitted_text_face(
    canvas: &mut Canvas,
    rect: [f32; 4],
    size: f32,
    face: Face,
    color: Color,
    align: TextAlign,
    text: &str,
) {
    if rect[2] < 4.0 || rect[3] < 6.0 || text.is_empty() {
        return;
    }
    let font_size = size.min((rect[3] - 0.5).max(6.0));
    if font_size > rect[3] {
        return;
    }
    let line = text.lines().next().unwrap_or("");
    if line.is_empty() {
        return;
    }
    let mut fitted = canvas.fit_text_face(face, font_size, line, (rect[2] - 0.5).max(0.0));
    while !fitted.is_empty() && canvas.measure_text_face(face, font_size, &fitted).0 > rect[2] {
        fitted.pop();
    }
    if !fitted.is_empty() {
        let _ = canvas.text_clipped_face(rect, font_size, face, color, align, &fitted);
    }
}

/// Checks whether a named stream setting key is currently enabled.
fn stream_is_enabled(ctx: &DrawCtx<'_>, key: &str, default_on: bool) -> bool {
    ctx.state
        .settings
        .resolve(key, &ctx.cond)
        .value
        .as_bool()
        .unwrap_or(default_on)
}

/// Resolves a boolean setting value with `default_val` fallback.
fn resolved_bool(ctx: &DrawCtx<'_>, key: &str, default_val: bool) -> bool {
    ctx.state
        .settings
        .resolve(key, &ctx.cond)
        .value
        .as_bool()
        .unwrap_or(default_val)
}

/// Resolves an unsigned integer setting value with `default_val` fallback.
fn resolved_u32(ctx: &DrawCtx<'_>, key: &str, default_val: u32) -> u32 {
    ctx.state
        .settings
        .resolve(key, &ctx.cond)
        .value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(default_val)
}

/// Builds a [`ConditionalContext`] from the live [`UiState`].
fn conditional_context(state: &UiState) -> ConditionalContext {
    ConditionalContext {
        manual_resolution: false,
        width: state.snapshot.telemetry.width,
        height: state.snapshot.telemetry.height,
        dpr: 1.0,
        rate_control: "cbr".to_owned(),
        is_macos: false,
        transport: state.snapshot.transport,
    }
}

/// Returns the compact transport tag (`"WS"` or `"WR"`).
const fn transport_tag(transport: TransportKind) -> &'static str {
    match transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WR",
    }
}

/// Returns badge text and colors for the active transport.
const fn transport_pill_style(
    transport: TransportKind,
    theme: &VectorTheme,
) -> (&'static str, Color, Color) {
    match transport {
        TransportKind::WebSockets => ("WS", theme.magenta, theme.magenta_soft),
        TransportKind::WebRtc => ("WR", theme.violet, theme.violet_soft),
    }
}

/// Returns the user-facing Theme/Style button label shown ONLY inside the Tools theme switcher.
const fn shell_theme_label(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "VECTOR-01",
        UiShellId::Pulse => "Pulse",
    }
}

/// Maps `translucency` (`0..=100`) to the nearest `set:translucency:0..3` stop index.
const fn translucency_index(pct: u8) -> usize {
    if pct >= 94 {
        0
    } else if pct >= 82 {
        1
    } else if pct >= 70 {
        2
    } else {
        3
    }
}

/// Returns the terse label for a telemetry tile key.
fn short_tile_label(key: &str) -> &'static str {
    match key {
        "encode_ms" => "ENC",
        "pipeline_ms" => "PIPE",
        "send_ms" => "SEND",
        "decode_ms" => "DEC",
        "jitter_buffer_ms" => "JBUF",
        "present_ms" => "PRES",
        "audio_buffer_ms" => "ABUF",
        "video_mbps" => "VID",
        "peak_mbps" => "PEAK",
        "received_mb" => "RX",
        "packet_loss_percent" => "LOSS",
        "frames_dropped" => "DROP",
        "lost_frames" => "LOST",
        "frames_not_shown" => "SKIP",
        "freezes" => "FRZ",
        "nacks" => "NACK",
        "keyframe_requests" => "KEYF",
        _ => "STAT",
    }
}

/// Abbreviates verbose preset labels when a compact chip width cannot fit the full string.
fn compact_preset_label(upper: &str) -> String {
    if upper.contains("BANDWIDTH") {
        "LOW BW".to_owned()
    } else if upper.contains("BALANCED") {
        "BAL".to_owned()
    } else {
        upper.to_owned()
    }
}

/// Returns the raw active encoder identifier from settings (defaulting to `"h264enc"`).
fn active_encoder_raw(state: &UiState, cond: &ConditionalContext) -> String {
    state
        .settings
        .resolve("encoder", cond)
        .value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| "h264enc".to_owned())
}

/// Returns the display encoder name preferring `stream_info.encoder_name` over the setting key.
fn live_encoder_display(state: &UiState, cond: &ConditionalContext) -> String {
    if !state.stream_info.encoder_name.trim().is_empty() {
        state.stream_info.encoder_name.trim().to_uppercase()
    } else {
        active_encoder_raw(state, cond).to_uppercase()
    }
}

/// Returns a friendly human-readable label for an encoder identifier.
fn friendly_encoder_name(enc: &str) -> String {
    match enc {
        "h264enc" | "x264enc" => "H.264".to_owned(),
        "h265enc" => "H.265 / HEVC".to_owned(),
        "av1enc" => "AV1".to_owned(),
        "vp9enc" => "VP9".to_owned(),
        "vp8enc" => "VP8".to_owned(),
        "jpeg" => "JPEG".to_owned(),
        other => other.to_uppercase(),
    }
}

/// Returns a compact uppercase chip label for an encoder identifier.
fn short_encoder_chip(enc: &str) -> String {
    match enc {
        "h264enc" | "x264enc" => "H264".to_owned(),
        "h265enc" => "H265".to_owned(),
        "av1enc" => "AV1".to_owned(),
        "vp9enc" => "VP9".to_owned(),
        "vp8enc" => "VP8".to_owned(),
        "jpeg" => "JPEG".to_owned(),
        other => other.to_uppercase(),
    }
}

/// Returns `s` trimmed when non-empty, otherwise `fallback`.
fn non_empty_or<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    }
}

/// Resolves the human-readable label for a selected audio input or output device.
fn selected_audio_device_label(
    devices: &[crate::state::AudioDeviceEntry],
    selected_id: &str,
) -> String {
    if !selected_id.is_empty()
        && let Some(dev) = devices.iter().find(|d| d.id == selected_id)
    {
        return if dev.label.is_empty() {
            dev.id.clone()
        } else {
            dev.label.clone()
        };
    }
    if selected_id.is_empty() || selected_id == "default" {
        "System Default".to_owned()
    } else {
        selected_id.to_owned()
    }
}

/// Reads the live FPS figure from telemetry history or snapshot.
fn live_fps(state: &UiState) -> f32 {
    state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps)
}

/// Reads the live RTT figure in milliseconds from telemetry history or snapshot.
fn live_rtt(state: &UiState) -> f32 {
    state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms)
}

/// Reads the live video bitrate in Mbps from telemetry history or snapshot.
fn live_mbps(state: &UiState) -> f32 {
    let kbps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.video_bitrate_kbps, |s| {
            s.video_bitrate_kbps
        });
    kbps as f32 / 1000.0
}

/// Clamps `value` to `[lo, hi]` without ever panicking when `lo > hi` or any operand is non-finite.
fn clamp_f32(value: f32, lo: f32, hi: f32) -> f32 {
    if !lo.is_finite() {
        return 0.0;
    }
    let hi_safe = if hi.is_finite() { hi.max(lo) } else { lo };
    if !value.is_finite() {
        return lo;
    }
    value.clamp(lo, hi_safe)
}

/// Clamps `value` to `[lo, hi]` without ever panicking when `lo > hi`.
fn clamp_usize(value: usize, lo: usize, hi: usize) -> usize {
    value.clamp(lo, hi.max(lo))
}

/// Returns up to 36 real chronological samples for the multi-frame stacked waterfall history bars.
fn build_waterfall_history(state: &UiState) -> Vec<TelemetrySample> {
    let samples = state.telemetry.samples();
    if samples.is_empty() {
        return Vec::new();
    }
    let start = samples.len().saturating_sub(36);
    samples.iter().skip(start).copied().collect()
}

/// Extracts the FPS series for the cyan oscilloscope scope.
fn build_fps_series(state: &UiState) -> Vec<f32> {
    let raw = state.telemetry.fps_series();
    if raw.len() >= 2 {
        let start = raw.len().saturating_sub(48);
        raw[start..].to_vec()
    } else {
        let v = live_fps(state).max(1.0);
        vec![v; 12]
    }
}

/// Extracts the video bitrate (Mbps) series for the emerald oscilloscope scope.
fn build_mbps_series(state: &UiState) -> Vec<f32> {
    let samples = state.telemetry.samples();
    if samples.len() >= 2 {
        let start = samples.len().saturating_sub(48);
        samples
            .iter()
            .skip(start)
            .map(|s| s.video_bitrate_kbps as f32 / 1000.0)
            .collect()
    } else {
        let v = live_mbps(state).max(0.5);
        vec![v; 12]
    }
}

/// Extracts the RTT latency (ms) series for the amber oscilloscope scope.
fn build_rtt_series(state: &UiState) -> Vec<f32> {
    let raw = state.telemetry.latency_series();
    if raw.len() >= 2 {
        let start = raw.len().saturating_sub(48);
        raw[start..].to_vec()
    } else {
        let v = live_rtt(state).max(1.0);
        vec![v; 12]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};

    use serde_json::json;

    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, ConnectionStatus, InputOwnership, ShellPolicy};
    use crate::input::{FocusCandidate, NavDir, ViewportPreset, find_next_focus};
    use crate::runtime::{HitResult, SelkiesUi};
    use crate::settings::ServerSettingState;
    use crate::state::{
        GamepadSnapshot, MediaPlayerInfo, StreamPipelineInfo, TelemetrySample, ViewerGrantEntry,
    };

    fn populated_state() -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Vector01;
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Vector01);
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::OsdCaptured;
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.telemetry.width = 1920;
        state.snapshot.telemetry.height = 1080;
        state.snapshot.telemetry.fps = 60.0;
        state.snapshot.telemetry.rtt_ms = 11.4;
        state.snapshot.telemetry.video_bitrate_kbps = 8400;
        state.stream_info = StreamPipelineInfo {
            backend: "wayland".to_owned(),
            capture: "pipewire".to_owned(),
            zero_copy: true,
            encoder_name: "nvenc_h264".to_owned(),
            hardware_encode: true,
            decoder_name: "VAAPI H.264".to_owned(),
            hardware_decode: true,
            gpu_name: "RTX 4080".to_owned(),
            resolution_label: "1920x1080 @ 60 Hz".to_owned(),
        };
        state.settings.set_server_setting(
            "enable_dual_mode",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.settings.set_server_setting(
            "second_screen",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.settings.set_server_setting(
            "enable_recording",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.settings.set_server_setting(
            "encoder",
            ServerSettingState {
                value: json!("h264enc"),
                allowed: Some(vec![
                    json!("h264enc"),
                    json!("h265enc"),
                    json!("av1enc"),
                    json!("vp9enc"),
                ]),
                ..Default::default()
            },
        );
        state
            .settings
            .set_client_override("video_bitrate", json!(12000), true);
        for i in 0..24_u64 {
            state.telemetry.push(TelemetrySample {
                timestamp_ms: i * 1000,
                fps: 58.5 + ((i % 4) as f32) * 0.5,
                rtt_ms: 10.4 + ((i % 4) as f32) * 0.7,
                video_bitrate_kbps: 8000 + u32::try_from(i % 4).unwrap_or(0) * 350,
                audio_bitrate_kbps: 128,
                capture_ms: 1.4,
                encode_ms: 3.1 + ((i % 3) as f32) * 0.3,
                wire_ms: 5.5 + ((i % 4) as f32) * 0.4,
                decode_ms: 2.0,
                present_ms: 1.4,
                gpu_pct: 34.0,
                cpu_pct: 21.0,
                mem_pct: 48.0,
                ..Default::default()
            });
        }
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "viewer_1".to_owned(),
            label: "Alice".to_owned(),
            has_input: true,
            has_pad: true,
            pad_slot: Some(1),
        });
        state.live_gamepads.push(GamepadSnapshot {
            index: 0,
            name: "DualSense".to_owned(),
            buttons: [0.0; 16],
            axes: [0.25, -0.1, 0.0, 0.0],
        });
        state
    }

    fn assert_full_nav_reachability(tree: &crate::inspect::InspectTree, label: &str) {
        let candidates: Vec<FocusCandidate> = tree
            .elements
            .iter()
            .filter(|el| el.interactive)
            .map(|el| FocusCandidate {
                id: el.id.clone(),
                rect: el.rect,
            })
            .collect();
        if candidates.len() <= 1 {
            return;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(0_usize);
        queue.push_back(0_usize);
        while let Some(idx) = queue.pop_front() {
            let mut moved = false;
            for dir in [NavDir::Up, NavDir::Down, NavDir::Left, NavDir::Right] {
                if let Some(next) = find_next_focus(candidates[idx].rect, dir, &candidates) {
                    moved = true;
                    if visited.insert(next) {
                        queue.push_back(next);
                    }
                }
            }
            assert!(
                moved,
                "{label}: dead-end interactive element '{}'",
                candidates[idx].id
            );
        }
        assert_eq!(
            visited.len(),
            candidates.len(),
            "{label}: only {}/{} interactive elements reachable via 4-way nav",
            visited.len(),
            candidates.len()
        );
    }

    #[test]
    fn zero_lints_and_full_reachability_across_all_presets_modes_and_tabs() {
        let mut state = populated_state();

        for preset in ViewportPreset::ALL {
            let metrics = preset.metrics();
            for dark in [true, false] {
                state.theme_dark = dark;
                // Idle mode check: tiny draggable activator, zero lints.
                state.dashboard_open = false;
                let mut idle_canvas = Canvas::new_inspect(metrics);
                draw(&mut idle_canvas, &state, &metrics, Some("activator"));
                let idle_tree = idle_canvas.into_inspect_tree();
                assert!(
                    idle_tree.lints().is_empty(),
                    "idle {preset:?} dark={dark} lints: {:?}",
                    idle_tree.lints()
                );
                let act = idle_tree
                    .find_id("activator")
                    .expect("idle activator element");
                assert_eq!(act.role, ElementRole::Button);
                if !metrics.touch {
                    assert!(
                        act.rect[2] <= 48.0 && act.rect[3] <= 20.0,
                        "desktop resting activator must be tiny notch, got {:?}",
                        act.rect
                    );
                }

                // Open mode across all 5 tabs.
                state.dashboard_open = true;
                for tab in 0..5 {
                    state.active_tab = tab;
                    let mut canvas = Canvas::new_inspect(metrics);
                    draw(&mut canvas, &state, &metrics, Some("tab:0"));
                    let tree = canvas.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "open {preset:?} dark={dark} tab={tab} lints: {:?}",
                        tree.lints()
                    );
                    assert_full_nav_reachability(
                        &tree,
                        &format!("{preset:?}/dark={dark}/tab={tab}"),
                    );
                }
            }
        }
    }

    #[test]
    fn desktop_perimeter_hud_leaves_center_aperture_transparent_and_passthrough() {
        let mut state = populated_state();
        state.dashboard_open = true;
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut canvas = Canvas::new_cpu(metrics);
        draw(&mut canvas, &state, &metrics, None);
        let surface = canvas.into_cpu_surface().expect("cpu surface");
        let center_px = surface.pixel(640, 360).expect("center pixel");
        assert_eq!(
            center_px.a, 0,
            "center live desktop aperture must stay transparent, got {center_px:?}"
        );

        let mut ui = SelkiesUi::new(state, metrics);
        let _ = ui.inspect();
        assert_eq!(
            ui.hit_test(640.0, 360.0),
            HitResult::PassThrough,
            "center live desktop aperture must pass pointer events through"
        );
        let nav = ui.audit_nav();
        assert_eq!(nav.reachable, nav.total_interactive);
        assert!(nav.dead_ends.is_empty());
        assert_eq!(nav.direction_mismatches, 0);
    }

    #[test]
    fn gpu_spring_animations_slide_wings_and_expand_idle_notch() {
        let mut state = populated_state();
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Idle activator smoothly interpolates width/height with activator_hover spring on GPU.
        state.dashboard_open = false;
        state.motion.open_spring.snap(0.0);
        state.motion.activator_hover.snap(0.0);
        let mut rest_gpu = Canvas::new_gpu(metrics);
        draw(&mut rest_gpu, &state, &metrics, None);
        let (_, _, rest_tree) = rest_gpu.finish();
        let rest_rect = rest_tree.find_id("activator").expect("rest").rect;

        state.motion.activator_hover.snap(1.0);
        let mut hover_gpu = Canvas::new_gpu(metrics);
        draw(&mut hover_gpu, &state, &metrics, None);
        let (_, _, hover_tree) = hover_gpu.finish();
        let hover_rect = hover_tree.find_id("activator").expect("hover").rect;
        assert!(hover_rect[2] > rest_rect[2] + 100.0);
        assert!(hover_rect[3] > rest_rect[3] + 10.0);

        // Half-open dashboard slides Left Wing partially off the left edge and Right Wing off right.
        state.dashboard_open = true;
        state.motion.open_spring.snap(0.5);
        let mut mid_gpu = Canvas::new_gpu(metrics);
        draw(&mut mid_gpu, &state, &metrics, None);
        let (frame, _, mid_tree) = mid_gpu.finish();
        assert!(!frame.expect("gpu frame").is_empty());
        let left_wing = mid_tree
            .regions
            .iter()
            .find(|r| r.label == "Selkies Knob Matrix")
            .expect("left wing");
        let right_wing = mid_tree
            .regions
            .iter()
            .find(|r| r.label == "Selkies Telemetry & Scopes")
            .expect("right wing");
        assert!(left_wing.rect[0] < 0.0, "left wing should slide from left");
        assert!(
            right_wing.rect[0] + right_wing.rect[2] > 1920.0,
            "right wing should slide from right"
        );
    }

    #[test]
    fn selkies_branding_tiny_activator_direct_encoders_and_no_fake_mpris() {
        let mut state = populated_state();
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Idle activator expands on hover and displays SELKIES branding, never VECTOR-01.
        state.dashboard_open = false;
        state.hovered_id = Some("activator".to_owned());
        let mut idle_hover = Canvas::new_inspect(metrics);
        draw(&mut idle_hover, &state, &metrics, None);
        let idle_tree = idle_hover.into_inspect_tree();
        let act = idle_tree.find_id("activator").expect("hovered activator");
        assert!(act.label.contains("SELKIES"));
        assert!(!act.label.contains("VECTOR-01"));
        assert!(act.rect[2] >= 150.0 && act.rect[2] < 200.0);
        state.hovered_id = None;

        // Open Video tab: SELKIES header, direct set:encoder:* chips, dropdown trigger, sliders.
        state.dashboard_open = true;
        state.active_tab = 0;
        let mut vid_canvas = Canvas::new_inspect(metrics);
        draw(&mut vid_canvas, &state, &metrics, None);
        let vid_tree = vid_canvas.into_inspect_tree();
        assert!(vid_tree.lints().is_empty());
        let brand = vid_tree.find_id("brand_title").expect("brand title");
        assert_eq!(brand.label, "SELKIES");
        assert!(
            !vid_tree
                .elements
                .iter()
                .any(|el| el.label.contains("VECTOR-01"))
        );
        assert!(vid_tree.find_id("dropdown:open:encoder").is_some());
        assert!(vid_tree.find_id("set:encoder:h264enc").is_some());
        assert!(vid_tree.find_id("set:encoder:av1enc").is_some());
        assert!(vid_tree.find_id("set:transport:webrtc").is_some());
        assert!(vid_tree.find_id("set:rate_control_mode:cbr").is_some());
        assert!(vid_tree.find_id("control:video.bitrate").is_some());
        assert!(vid_tree.find_id("set:stats_overlay:0").is_some());
        assert!(vid_tree.find_id("stats_overlay:cycle").is_some());

        // Audio tab without active MPRIS player renders ZERO fake media buttons.
        state.active_tab = 2;
        state.media_player = None;
        let mut aud_idle = Canvas::new_inspect(metrics);
        draw(&mut aud_idle, &state, &metrics, None);
        let aud_idle_tree = aud_idle.into_inspect_tree();
        assert!(aud_idle_tree.lints().is_empty());
        assert!(aud_idle_tree.find_id("dropdown:open:audio_input").is_some());
        assert!(
            aud_idle_tree
                .find_id("dropdown:open:audio_output")
                .is_some()
        );
        assert!(
            !aud_idle_tree
                .elements
                .iter()
                .any(|el| el.id.starts_with("media:"))
        );

        // Audio tab WITH real MPRIS player mounts real media:* transport buttons.
        state.media_player = Some(MediaPlayerInfo {
            id: "spotify".to_owned(),
            state: "playing".to_owned(),
            title: "Nightcall".to_owned(),
            artist: "Kavinsky".to_owned(),
            can_next: true,
            can_previous: true,
            can_seek: true,
            length_secs: 258.0,
            position_secs: 42.0,
            ..Default::default()
        });
        let mut aud_live = Canvas::new_inspect(metrics);
        draw(&mut aud_live, &state, &metrics, None);
        let aud_live_tree = aud_live.into_inspect_tree();
        assert!(aud_live_tree.lints().is_empty());
        assert!(aud_live_tree.find_id("media:previous").is_some());
        assert!(aud_live_tree.find_id("media:pause").is_some());
        assert!(aud_live_tree.find_id("media:next").is_some());
        assert!(aud_live_tree.find_id("media:stop").is_some());
    }

    #[test]
    fn respects_shell_policy_and_platform_capability_gates() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 3; // Tools tab holds the policy-gated Theme/Style switcher.
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Locked shell policy hides all shell:* switchers; web capabilities hide seamless, hub, pair.
        state.shell_policy = ShellPolicy::locked(UiShellId::Vector01);
        state.snapshot.capabilities = ClientCapabilities::web();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, None);
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        assert!(!tree.elements.iter().any(|e| e.id.starts_with("shell:")));
        assert!(tree.find_id("mode:seamless").is_none());
        assert!(tree.find_id("hub:open").is_none());
        assert!(tree.find_id("modal:pair").is_none());
        assert!(tree.find_id("mode:windowed").is_some());
        assert!(tree.find_id("mode:fullscreen").is_some());

        // Multi-shell policy with desktop native capabilities reveals allowed shells, seamless, hub, pair.
        state.shell_policy = ShellPolicy {
            default_shell: UiShellId::Vector01,
            allowed: vec![UiShellId::Vector01, UiShellId::Pulse],
        };
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        let mut canvas2 = Canvas::new_inspect(metrics);
        draw(&mut canvas2, &state, &metrics, None);
        let tree2 = canvas2.into_inspect_tree();
        assert!(tree2.lints().is_empty());
        assert!(tree2.find_id("shell:vector01").is_some());
        assert!(tree2.find_id("shell:pulse").is_some());
        assert!(tree2.find_id("shell:tactile").is_none());
        assert!(tree2.find_id("mode:seamless").is_some());
        assert!(tree2.find_id("hub:open").is_some());
        assert!(tree2.find_id("modal:pair").is_some());
    }

    #[test]
    fn secondary_display_extreme_viewports_and_all_activator_edges_never_panic_or_lint() {
        let mut state = populated_state();
        state.is_secondary_display = true;

        // 1. All 4 activator edges: Top/Bottom horizontal (w > h), Left/Right vertical (h > w),
        //    expanding inward horizontally on hover, and >= 48x48 on touch.
        let desktop = ViewportPreset::Desktop1080p.metrics();
        for edge in [
            ActivatorEdge::Top,
            ActivatorEdge::Bottom,
            ActivatorEdge::Left,
            ActivatorEdge::Right,
        ] {
            state.dashboard_open = false;
            state.hovered_id = None;
            state.activator.user_positioned = true;
            state.activator.edge = edge;
            state.activator.x_frac = 0.5;
            state.activator.y_frac = 0.5;
            state.motion.activator_hover.snap(0.0);

            let mut rest_canvas = Canvas::new_inspect(desktop);
            draw(&mut rest_canvas, &state, &desktop, None);
            let rest_tree = rest_canvas.into_inspect_tree();
            assert!(
                rest_tree.lints().is_empty(),
                "edge {edge:?} rest lints: {:?}",
                rest_tree.lints()
            );
            let rest_rect = rest_tree.find_id("activator").expect("rest notch").rect;
            match edge {
                ActivatorEdge::Left | ActivatorEdge::Right => {
                    assert!(
                        rest_rect[3] > rest_rect[2],
                        "edge {edge:?} resting notch must be vertical (h > w), got {rest_rect:?}"
                    );
                }
                ActivatorEdge::Top | ActivatorEdge::Bottom | ActivatorEdge::Free => {
                    assert!(
                        rest_rect[2] > rest_rect[3],
                        "edge {edge:?} resting notch must be horizontal (w > h), got {rest_rect:?}"
                    );
                }
            }

            // Hovering expands into horizontal 162x26 micro-readout from every edge.
            state.hovered_id = Some("activator".to_owned());
            let mut hover_canvas = Canvas::new_inspect(desktop);
            draw(&mut hover_canvas, &state, &desktop, None);
            let hover_tree = hover_canvas.into_inspect_tree();
            assert!(
                hover_tree.lints().is_empty(),
                "edge {edge:?} hover lints: {:?}",
                hover_tree.lints()
            );
            let hover_rect = hover_tree.find_id("activator").expect("hover notch").rect;
            assert!(
                hover_rect[2] >= 150.0 && hover_rect[2] > hover_rect[3],
                "edge {edge:?} hovered notch must expand horizontally, got {hover_rect:?}"
            );
            if edge == ActivatorEdge::Right {
                assert!(
                    hover_rect[0] < rest_rect[0],
                    "right edge hover must expand inward leftward"
                );
            }
            state.hovered_id = None;

            // Touch viewports always preserve >= 48x48 on every edge.
            let touch = ViewportPreset::MobilePortrait.metrics();
            let mut touch_canvas = Canvas::new_inspect(touch);
            draw(&mut touch_canvas, &state, &touch, None);
            let touch_tree = touch_canvas.into_inspect_tree();
            assert!(
                touch_tree.lints().is_empty(),
                "touch edge {edge:?} lints: {:?}",
                touch_tree.lints()
            );
            let touch_rect = touch_tree.find_id("activator").expect("touch notch").rect;
            assert!(
                touch_rect[2] >= TOUCH_MIN_PX - 0.5 && touch_rect[3] >= TOUCH_MIN_PX - 0.5,
                "touch edge {edge:?} must stay >= 48x48, got {touch_rect:?}"
            );
        }

        // 2. Extreme viewports (1x1, 64x64, 200x120, 2560x1440, 3840x2160) on #display2,
        //    both idle and open across all 5 tabs, including empty telemetry & empty presets.
        let mk_metrics = |width: u32, height: u32| DisplayMetrics {
            width,
            height,
            scale: 1.0,
            insets: [0.0; 4],
            touch: false,
            dark_mode: true,
        };
        let extreme_viewports = [
            mk_metrics(1, 1),
            mk_metrics(64, 64),
            mk_metrics(200, 120),
            mk_metrics(2560, 1440),
            mk_metrics(3840, 2160),
        ];

        let mut empty_state = UiState::new();
        empty_state.active_shell = UiShellId::Vector01;
        empty_state.is_secondary_display = true;
        empty_state.presets.presets.clear();

        // Directly confirm draw_wrapped_button_grid with empty items never panics.
        let mut grid_canvas = Canvas::new_inspect(desktop);
        let grid_ctx = DrawCtx {
            state: &empty_state,
            renderable: empty_state.renderable(),
            metrics: &desktop,
            theme: VectorTheme::new(true, 90),
            focused_id: None,
            cond: conditional_context(&empty_state),
            open_t: 1.0,
        };
        let y_out = draw_wrapped_button_grid(
            &mut grid_canvas,
            &grid_ctx,
            Color::BLACK,
            [0.0, 12.0, 300.0, 100.0],
            &[],
            24.0,
            44.0,
            9.0,
        );
        assert_eq!(y_out, 12.0);

        for test_state in [&mut state, &mut empty_state] {
            for metrics in extreme_viewports {
                test_state.dashboard_open = false;
                let mut idle_c = Canvas::new_inspect(metrics);
                draw(&mut idle_c, test_state, &metrics, None);
                let idle_t = idle_c.into_inspect_tree();
                assert!(
                    idle_t.lints().is_empty(),
                    "idle {}x{} lints: {:?}",
                    metrics.width,
                    metrics.height,
                    idle_t.lints()
                );

                test_state.dashboard_open = true;
                for tab in 0..5 {
                    test_state.active_tab = tab;
                    let mut open_c = Canvas::new_inspect(metrics);
                    draw(&mut open_c, test_state, &metrics, None);
                    let open_t = open_c.into_inspect_tree();
                    assert!(
                        open_t.lints().is_empty(),
                        "open {}x{} tab={tab} lints: {:?}",
                        metrics.width,
                        metrics.height,
                        open_t.lints()
                    );
                }
            }
        }

        // 3. Space-efficiency check on 1080p: new conditional Video knobs + Right Wing Host
        //    Resource Bars are mounted cleanly with zero lints.
        state.dashboard_open = true;
        state.active_tab = 0;
        let mut vid_c = Canvas::new_inspect(desktop);
        draw(&mut vid_c, &state, &desktop, None);
        let vid_t = vid_c.into_inspect_tree();
        assert!(vid_t.lints().is_empty(), "1080p lints: {:?}", vid_t.lints());
        assert!(vid_t.find_id("control:video.paintover_crf").is_some());
        assert!(vid_t.find_id("control:video.lossless_still").is_some());
        assert!(
            vid_t
                .find_id("control:video.cpu_encode_threading")
                .is_some()
        );
        assert!(vid_t.find_id("dropdown:open:scaling_dpi").is_some());
        assert!(vid_t.find_id("v01_host_resources").is_some());
    }

    #[test]
    fn floating_modules_fit_content_feature_apps_files_and_leave_open_desktop_beneath() {
        let mut state = populated_state();
        state.dashboard_open = true;
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let avail_h = 1080.0 - OUTER_MARGIN * 2.0 - 38.0 - 8.0;

        // 1. Top Floating Bar has 12px outer margin, features APPS / FILES / +DISP right on the
        //    top bar, and no full-width bottom dock region is mounted.
        state.active_tab = 0;
        let mut c0 = Canvas::new_inspect(metrics);
        draw(&mut c0, &state, &metrics, None);
        let t0 = c0.into_inspect_tree();
        assert!(t0.lints().is_empty(), "1080p tab 0 lints: {:?}", t0.lints());
        assert!(
            !t0.regions.iter().any(|r| r.label == "Selkies Utility Dock"),
            "full-width bottom utility dock must be removed"
        );
        let top_bar = t0
            .regions
            .iter()
            .find(|r| r.label == "Selkies Top Ribbon")
            .expect("top floating bar");
        assert!(
            (top_bar.rect[0] - OUTER_MARGIN).abs() < 0.5
                && (top_bar.rect[1] - OUTER_MARGIN).abs() < 0.5
                && (top_bar.rect[3] - 38.0).abs() < 0.5,
            "top bar must float with 12px outer margin and 38px height, got {:?}",
            top_bar.rect
        );
        for id in ["apps:open", "files:open", "display2:open_picker"] {
            let el = t0.find_id(id).expect(id);
            assert!(
                el.rect[1] >= top_bar.rect[1]
                    && el.rect[1] + el.rect[3] <= top_bar.rect[1] + top_bar.rect[3] + 0.5,
                "{id} must sit right on the top floating bar, got {:?} vs {:?}",
                el.rect,
                top_bar.rect
            );
        }

        // 2. Both Left and Right floating modules are strictly content-fitted (< avail_h) on
        //    1080p across every tab, and tabs with fewer controls (Audio, Stats) shrink tightly.
        let right_mod = t0
            .regions
            .iter()
            .find(|r| r.label == "Selkies Telemetry & Scopes")
            .expect("right telemetry module");
        assert!(
            right_mod.rect[3] < avail_h - 150.0,
            "right module must fit content rather than stretching to full height, got {} vs {}",
            right_mod.rect[3],
            avail_h
        );

        state.active_tab = 2; // Audio without MPRIS
        state.media_player = None;
        let mut c_aud = Canvas::new_cpu(metrics);
        draw(&mut c_aud, &state, &metrics, None);
        let (aud_surface, aud_tree) = {
            let (_, surf, tree) = c_aud.finish();
            (surf.expect("cpu surface"), tree)
        };
        assert!(aud_tree.lints().is_empty());
        let left_aud = aud_tree
            .regions
            .iter()
            .find(|r| r.label == "Selkies Knob Matrix")
            .expect("left audio module");
        assert!(
            left_aud.rect[3] < avail_h * 0.45,
            "audio module must be tightly content-fitted, got {} vs {}",
            left_aud.rect[3],
            avail_h
        );

        // Open desktop both BETWEEN and BENEATH the floating modules is 100% transparent and
        // pass-through interactive.
        for (px, py, desc) in [
            (960_u32, 540_u32, "center desktop aperture"),
            (180_u32, 900_u32, "open desktop beneath left module"),
            (1720_u32, 960_u32, "open desktop beneath right module"),
        ] {
            let p = aud_surface.pixel(px, py).expect(desc);
            assert_eq!(p.a, 0, "{desc} must stay transparent, got {p:?}");
        }
        let mut ui = SelkiesUi::new(state.clone(), metrics);
        let _ = ui.inspect();
        assert_eq!(ui.hit_test(960.0, 540.0), HitResult::PassThrough);
        assert_eq!(ui.hit_test(180.0, 900.0), HitResult::PassThrough);
        assert_eq!(ui.hit_test(1720.0, 960.0), HitResult::PassThrough);

        // 3. Tools tab mounts the compact WORKSPACE action strip so nothing from the old dock
        //    is lost, and stays tightly content-fitted.
        state.active_tab = 3;
        let mut c_tools = Canvas::new_inspect(metrics);
        draw(&mut c_tools, &state, &metrics, None);
        let t_tools = c_tools.into_inspect_tree();
        assert!(t_tools.lints().is_empty());
        for id in [
            "modal:presets",
            "files:upload",
            "clipboard:copy_local",
            "hub:open",
            "modal:pair",
            "disconnect",
        ] {
            assert!(t_tools.find_id(id).is_some(), "Tools tab must mount {id}");
        }
        let left_tools = t_tools
            .regions
            .iter()
            .find(|r| r.label == "Selkies Knob Matrix")
            .expect("left tools module");
        assert!(
            left_tools.rect[3] < avail_h - 200.0,
            "tools module must fit content, got {} vs {}",
            left_tools.rect[3],
            avail_h
        );

        // 4. Center-Bottom Mode Pill is omitted when neither fullscreen nor seamless is enabled.
        state.snapshot.capabilities = ClientCapabilities::web();
        state.settings.set_server_setting(
            "ui_sidebar_show_fullscreen",
            ServerSettingState {
                value: json!(false),
                ..Default::default()
            },
        );
        let mut c_nomode = Canvas::new_inspect(metrics);
        draw(&mut c_nomode, &state, &metrics, None);
        let t_nomode = c_nomode.into_inspect_tree();
        assert!(t_nomode.lints().is_empty());
        assert!(
            !t_nomode
                .regions
                .iter()
                .any(|r| r.label == "Selkies Aperture Bar"),
            "center-bottom mode pill must be omitted when fullscreen and seamless are unavailable"
        );
    }

    #[test]
    fn mobile_portrait_and_landscape_scroll_cleanly_across_all_tabs_with_zero_lints() {
        let mut state = populated_state();
        let mobile_cases = [
            (
                "360x740 portrait",
                DisplayMetrics {
                    width: 360,
                    height: 740,
                    scale: 3.0,
                    insets: [44.0, 0.0, 28.0, 0.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
            (
                "390x844 MobilePortrait",
                ViewportPreset::MobilePortrait.metrics(),
            ),
            (
                "412x915 portrait",
                DisplayMetrics {
                    width: 412,
                    height: 915,
                    scale: 3.0,
                    insets: [48.0, 0.0, 34.0, 0.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
            (
                "844x390 MobileLandscape",
                ViewportPreset::MobileLandscape.metrics(),
            ),
            (
                "915x412 landscape",
                DisplayMetrics {
                    width: 915,
                    height: 412,
                    scale: 3.0,
                    insets: [0.0, 44.0, 21.0, 44.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
        ];

        // 1. Minimized touch activator stays >= 48x48 and inset >= 8px inside safe_rect() on all edges.
        for (name, metrics) in mobile_cases {
            let safe = metrics.safe_rect();
            for edge in [
                ActivatorEdge::Top,
                ActivatorEdge::Bottom,
                ActivatorEdge::Left,
                ActivatorEdge::Right,
                ActivatorEdge::Free,
            ] {
                state.dashboard_open = false;
                state.activator.user_positioned = true;
                state.activator.edge = edge;
                state.activator.x_frac = 0.0;
                state.activator.y_frac = 0.0;
                let mut c = Canvas::new_inspect(metrics);
                draw(&mut c, &state, &metrics, None);
                let tree = c.into_inspect_tree();
                assert!(
                    tree.lints().is_empty(),
                    "{name} idle edge {edge:?} lints: {:?}",
                    tree.lints()
                );
                let act = tree.find_id("activator").expect("touch activator");
                assert!(
                    act.rect[2] >= TOUCH_MIN_PX - 0.5 && act.rect[3] >= TOUCH_MIN_PX - 0.5,
                    "{name} edge {edge:?} target < 48x48: {:?}",
                    act.rect
                );
                assert!(
                    act.rect[0] >= safe[0] + 7.5
                        && act.rect[1] >= safe[1] + 7.5
                        && act.rect[0] + act.rect[2] <= safe[0] + safe[2] - 7.5
                        && act.rect[1] + act.rect[3] <= safe[1] + safe[3] - 7.5,
                    "{name} edge {edge:?} activator {:?} must keep >= 8px margin inside safe {:?}",
                    act.rect,
                    safe
                );
            }
        }

        // 2. Open mode across all 5 tabs on every mobile portrait & landscape viewport:
        //    zero lints, full 4-way reachability, pinned header + 5 tabs, working scroll_area("shell").
        state.dashboard_open = true;
        for (name, metrics) in mobile_cases {
            for tab in 0..5 {
                state.active_tab = tab;
                state.shell_scroll.reset();
                let mut c = Canvas::new_inspect(metrics);
                draw(&mut c, &state, &metrics, Some("tab:0"));
                let tree = c.into_inspect_tree();
                assert!(
                    tree.lints().is_empty(),
                    "{name} tab={tab} lints: {:?}",
                    tree.lints()
                );
                assert_full_nav_reachability(&tree, &format!("{name}/tab={tab}"));

                assert!(
                    tree.find_id("brand_title").is_some(),
                    "{name} tab={tab} must render brand_title in header"
                );
                for hdr_id in [
                    "apps:open",
                    "files:open",
                    "stats_overlay:cycle",
                    "close_dashboard",
                    "tab:0",
                    "tab:1",
                    "tab:2",
                    "tab:3",
                    "tab:4",
                ] {
                    assert!(
                        tree.find_id(hdr_id).is_some(),
                        "{name} tab={tab} missing pinned chrome '{hdr_id}'"
                    );
                }

                let area = tree.scroll_area("shell").unwrap_or_else(|| {
                    panic!("{name} tab={tab} must register scroll_area(\"shell\")")
                });
                assert!(
                    area.content_height > 0.0 && area.viewport[3] > 0.0,
                    "{name} tab={tab} invalid scroll area: {area:?}"
                );
                if tab == 0 || tab == 4 {
                    assert!(
                        area.max_scroll() > 80.0,
                        "{name} tab={tab} should scroll smoothly instead of dropping rows, got {area:?}"
                    );
                } else if metrics.is_phone_landscape() {
                    assert!(
                        area.max_scroll() > 0.0,
                        "{name} tab={tab} should register positive scroll extent on short landscape viewport, got {area:?}"
                    );
                }

                // Scroll to the bottom of the registered area and confirm 0 lints + bottom session
                // controls (WIN / FULL / HUB / DISC) become cleanly visible and hittable.
                state.shell_scroll.set_max(area.max_scroll());
                state.shell_scroll.pos = area.max_scroll();
                let mut scrolled_c = Canvas::new_inspect(metrics);
                draw(&mut scrolled_c, &state, &metrics, Some("tab:0"));
                let scrolled_tree = scrolled_c.into_inspect_tree();
                assert!(
                    scrolled_tree.lints().is_empty(),
                    "{name} tab={tab} scrolled lints: {:?}",
                    scrolled_tree.lints()
                );
                assert!(
                    scrolled_tree.find_id("disconnect").is_some(),
                    "{name} tab={tab} scrolled bottom must reveal disconnect"
                );
                assert!(
                    scrolled_tree.find_id("mode:windowed").is_some(),
                    "{name} tab={tab} scrolled bottom must reveal mode:windowed"
                );
            }
        }

        // 3. MobileLandscape (844x390) Video tab lays out controls in 2 columns (encoder controls
        //    on the left, sliders on the right) and rubber-band overscroll shifts cleanly with 0 lints.
        let land = ViewportPreset::MobileLandscape.metrics();
        state.active_tab = 0;
        state.shell_scroll.reset();
        let mut land_c = Canvas::new_inspect(land);
        draw(&mut land_c, &state, &land, Some("tab:0"));
        let land_t = land_c.into_inspect_tree();
        let enc_el = land_t
            .find_id("dropdown:open:encoder")
            .expect("landscape encoder dropdown in left column");
        let bitrate_el = land_t
            .find_id("control:video.bitrate")
            .expect("landscape bitrate slider in right column");
        let mid_x = land.safe_rect()[0] + land.safe_rect()[2] * 0.5;
        assert!(
            enc_el.rect[0] + enc_el.rect[2] <= mid_x + 4.0 && bitrate_el.rect[0] >= mid_x - 4.0,
            "MobileLandscape must place encoder in left column and sliders in right column: enc={:?}, bitrate={:?}, mid_x={mid_x}",
            enc_el.rect,
            bitrate_el.rect
        );

        // Simulate rubber-band overscroll bounce offset at top edge.
        state.shell_scroll.overscroll.offset = -18.0;
        let mut bounce_c = Canvas::new_inspect(land);
        draw(&mut bounce_c, &state, &land, Some("tab:0"));
        let bounce_t = bounce_c.into_inspect_tree();
        assert!(
            bounce_t.lints().is_empty(),
            "overscroll bounce lints: {:?}",
            bounce_t.lints()
        );

        // 4. Desktop 720p Video tab registers scroll_area("shell") when controls exceed height so
        //    no sliders or toggles are silently dropped.
        let d720 = ViewportPreset::Desktop720p.metrics();
        state.active_tab = 0;
        state.shell_scroll.reset();
        let mut d720_c = Canvas::new_inspect(d720);
        draw(&mut d720_c, &state, &d720, None);
        let d720_t = d720_c.into_inspect_tree();
        assert!(
            d720_t.lints().is_empty(),
            "720p lints: {:?}",
            d720_t.lints()
        );
        let d720_area = d720_t
            .scroll_area("shell")
            .expect("720p left module must register scroll_area(\"shell\")");
        assert!(d720_area.content_height > 0.0);
    }
}
