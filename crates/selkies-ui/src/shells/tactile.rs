/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 01 (`TACTILE`): warm obsidian & smoked-ceramic Selkies UI shell with GPU spring motion.
//!
//! TACTILE pairs Smoked Ceramic dark surfaces (and Warm Porcelain light surfaces) with rose-pink
//! and amber highlights, touch-safe `>= 48x48` hit targets on touch surfaces, strict safe-area
//! compliance, and clean 2D rows for 4-way gamepad navigation.
//!
//! - **Minimized (`!state.dashboard_open && open_t <= 0.01`)**: renders a subtle, low-glare,
//!   draggable smoked-ceramic edge activator (`activator`) placed via
//!   [`crate::state::ActivatorState::effective_position`]. On desktop it rests flush against its
//!   snapped edge as a compact horizontal (`44x12px` on top/bottom edges) or vertical (`12x44px`
//!   on left/right edges) handle with a muted hairline border and thin accent indicator, then
//!   springs smoothly inward on hover into a `136x32px` status pill displaying the Selkies mark,
//!   application title, status dot, and live FPS. On touch viewports it keeps a `>= 48x48` target
//!   cleanly inside `metrics.safe_rect()`.
//! - **Open (`state.dashboard_open || open_t > 0.01`)**: animates smoothly out of the activator
//!   with a subtle backdrop scrim on GPU (snapping immediately on CPU and Inspect targets) into a
//!   content-fitted 5-tab command sheet (`Stream`, `Display`, `Audio`, `Tools`, and `Stats`) with
//!   a pinned header, a smoothly sliding bottom tab pill, animated toggle switches, and a clipped
//!   scrollable tab body backed by [`UiState::shell_scroll`] with kinetic fling and rubber-band
//!   overscroll across mobile portrait, mobile landscape, tablet, and desktop viewports.

use crate::contract::{ConnectionStatus, DisplayMode, SessionRole, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::i18n::{Locale, Translator};
use crate::icons::ui as icon;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::presets::QualityPreset;
use crate::settings::ConditionalContext;
use crate::state::{
    ActivatorEdge, GRAB_SHORTCUT_PRESETS, MediaPlayerInfo, RenderableFlags, StatsOverlayMode,
    UiState,
};
use crate::theme::{Color, ShellPalette, ThemeMode};
use crate::ui_kit;
use crate::widgets;

/// Minimum width and height in logical pixels for touch interactive controls.
const MIN_TOUCH_PX: f32 = 48.0;
/// Standard horizontal gutter between interactive siblings on the same row.
const GAP: f32 = 8.0;
/// Compact horizontal gutter inside dense ceramic cards.
const TIGHT_GAP: f32 = 6.0;
/// Vertical row gutter sized so horizontal 4-way navigation stays locked to the current row.
const ROW_GAP: f32 = 10.0;
/// Standard inner horizontal padding inside the command sheet.
const SHEET_PAD_X: f32 = 16.0;
/// Inner card padding for ceramic containers.
const CARD_PAD: f32 = 10.0;
/// Bottom breathing padding appended to scrollable body content height.
const SCROLL_PAD_BOTTOM: f32 = 8.0;

/// Extended Warm Obsidian / Warm Porcelain color tokens layered on top of [`ShellPalette`].
#[derive(Clone, Copy, Debug)]
struct TactileTheme {
    dark: bool,
    sheet_top: Color,
    sheet_bot: Color,
    card_top: Color,
    card_bot: Color,
    tray_bg: Color,
    trough: Color,
    accent_hi: Color,
    accent_lo: Color,
    amber: Color,
    amber_soft: Color,
    jade: Color,
    jade_soft: Color,
    sky: Color,
    sky_soft: Color,
    crimson: Color,
    crimson_soft: Color,
    specular_alpha: u8,
    shadow_color: Color,
}

impl TactileTheme {
    /// Derives extended obsidian/porcelain visual tokens from `palette` and `dark`.
    fn from_palette(palette: &ShellPalette, dark: bool) -> Self {
        let ga = palette.glass_alpha;
        let card_a = if ga >= 240 { 255 } else { ga + 12 };
        if dark {
            Self {
                dark: true,
                sheet_top: Color::hex(0x201a1e).with_alpha(ga),
                sheet_bot: Color::hex(0x151114).with_alpha(ga),
                card_top: Color::hex(0x262024).with_alpha(card_a),
                card_bot: Color::hex(0x1d181b).with_alpha(card_a),
                tray_bg: Color::rgba(14, 11, 13, 188),
                trough: Color::hex(0x141013),
                accent_hi: Color::hex(0xe83b77),
                accent_lo: Color::hex(0xb82257),
                amber: Color::hex(0xf5a642),
                amber_soft: Color::rgba(245, 166, 66, 44),
                jade: Color::hex(0x38d39f),
                jade_soft: Color::rgba(56, 211, 159, 42),
                sky: Color::hex(0x5eb8ff),
                sky_soft: Color::rgba(94, 184, 255, 42),
                crimson: Color::hex(0xff5263),
                crimson_soft: Color::rgba(255, 77, 94, 52),
                specular_alpha: 36,
                shadow_color: Color::rgba(0, 0, 0, 174),
            }
        } else {
            Self {
                dark: false,
                sheet_top: Color::hex(0xfaf6f2).with_alpha(ga),
                sheet_bot: Color::hex(0xefe8e1).with_alpha(ga),
                card_top: Color::hex(0xffffff).with_alpha(card_a),
                card_bot: Color::hex(0xf5efe9).with_alpha(card_a),
                tray_bg: Color::rgba(229, 221, 212, 224),
                trough: Color::hex(0xe4dad1),
                accent_hi: Color::hex(0xd42c67),
                accent_lo: Color::hex(0xa61d4d),
                amber: Color::hex(0x945005),
                amber_soft: Color::rgba(196, 116, 20, 38),
                jade: Color::hex(0x0d7452),
                jade_soft: Color::rgba(13, 116, 82, 34),
                sky: Color::hex(0x125ea8),
                sky_soft: Color::rgba(18, 94, 168, 34),
                crimson: Color::hex(0xb52228),
                crimson_soft: Color::rgba(181, 34, 40, 36),
                specular_alpha: 175,
                shadow_color: Color::rgba(32, 20, 24, 68),
            }
        }
    }
}

/// Shared per-frame drawing context passed across panel helpers.
struct DrawCtx<'a> {
    state: &'a UiState,
    renderable: RenderableFlags,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    theme: TactileTheme,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
    is_gpu: bool,
}

impl DrawCtx<'_> {
    /// Returns `true` when coarse touch constraints require `>= 48px` hit targets.
    fn is_touch(&self) -> bool {
        self.metrics.touch
    }

    /// Returns the standard interactive control height (`48px` on touch, `40px` on pointer).
    fn control_h(&self) -> f32 {
        if self.is_touch() { MIN_TOUCH_PX } else { 40.0 }
    }

    /// Returns the smooth GPU hover intensity (`0.0..=1.0`) for semantic element `id`.
    fn hover(&self, id: &str) -> f32 {
        if self.is_gpu {
            self.state.motion.hover_value(id)
        } else if self.state.hovered_id.as_deref() == Some(id) {
            1.0
        } else {
            0.0
        }
    }

    /// Returns the smooth GPU toggle thumb slide (`0.0..=1.0`) for `key` and `checked`.
    fn toggle_slide(&self, key: &str, checked: bool) -> f32 {
        if self.is_gpu {
            self.state.motion.toggle_value(key, checked)
        } else if checked {
            1.0
        } else {
            0.0
        }
    }

    /// Applies subtle warm ceramic hover brightening and rose-amber GPU glow to `fill`.
    fn apply_hover_fill(&self, fill: Color, hover_t: f32) -> Color {
        if hover_t <= 0.01 {
            return fill;
        }
        let target = if self.theme.dark {
            Color::WHITE
        } else {
            self.theme.accent_hi
        };
        let amount = if self.theme.dark { 0.09 } else { 0.06 };
        ui_kit::lerp_color(fill, target, hover_t * amount)
    }

    /// Emits a subtle rose-amber GPU hover glow around `rect` when `hover_t > 0.02`.
    fn emit_hover_glow(&self, canvas: &mut Canvas, rect: [f32; 4], radius: f32, hover_t: f32) {
        if !self.is_gpu || hover_t <= 0.02 {
            return;
        }
        let glow_col = ui_kit::lerp_color(self.theme.accent_hi, self.theme.amber, 0.45);
        let alpha = (hover_t * 78.0).round().clamp(0.0, 255.0) as u8;
        if alpha > 0 {
            canvas.focus_glow(
                rect,
                radius,
                6.0 + hover_t * 3.0,
                glow_col.with_alpha(alpha),
            );
        }
    }
}

/// Draws one complete TACTILE shell frame onto `canvas`.
///
/// Renders either the minimized draggable morphing activator or the GPU-animated 5-tab command
/// sheet strictly inside `metrics.safe_rect()`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let safe = metrics.safe_rect();
    if !safe[2].is_finite() || !safe[3].is_finite() || safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }

    let mode = if state.theme_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    let tier = widgets::translucency_from_pct(state.translucency);
    let palette = ShellPalette::for_shell(UiShellId::Tactile, mode, tier);
    let theme = TactileTheme::from_palette(&palette, state.theme_dark);
    let translator = state.translator();
    let renderable = state.renderable();
    let is_gpu = canvas.is_gpu();

    let ctx = DrawCtx {
        state,
        renderable,
        metrics,
        palette: &palette,
        theme,
        translator: &translator,
        focused_id,
        is_gpu,
    };

    let open_t = if is_gpu {
        state.motion.open_spring.current.clamp(0.0, 1.0)
    } else if state.dashboard_open {
        1.0
    } else {
        0.0
    };

    if !state.dashboard_open && open_t <= 0.01 {
        if renderable.chrome || renderable.connection_indicator {
            draw_activator(canvas, &ctx, safe);
        }
        return;
    }

    draw_dashboard(canvas, &ctx, safe, open_t);
}

/// Computes the draggable activator rectangle anchored by [`UiState::activator`] inside `safe`.
///
/// Desktop resting handles orient horizontally (`44x12px`) on `Top`/`Bottom`/`Free` edges and
/// vertically (`12x44px`) on `Left`/`Right` edges, expanding smoothly inward on hover into a
/// `136x32px` status pill. Touch viewports preserve `>= 48x48` hit targets inside `safe`.
fn compute_activator_rect(ctx: &DrawCtx<'_>, safe: [f32; 4], hover_t: f32) -> [f32; 4] {
    let (x_frac, y_frac, edge) = ctx.state.activator.effective_position(UiShellId::Tactile);
    let vertical_edge = matches!(edge, ActivatorEdge::Left | ActivatorEdge::Right);
    let (rest_w, rest_h, exp_w, exp_h) = if ctx.is_touch() {
        let long_side = if ctx.state.recording.active {
            68.0
        } else {
            60.0
        };
        if vertical_edge {
            (MIN_TOUCH_PX, long_side, 148.0, MIN_TOUCH_PX)
        } else {
            (long_side, MIN_TOUCH_PX, 148.0, MIN_TOUCH_PX)
        }
    } else if vertical_edge {
        let (rw, rh) = if ctx.state.recording.active {
            (14.0, 50.0)
        } else {
            (12.0, 44.0)
        };
        (rw, rh, 136.0, 32.0)
    } else {
        let (rw, rh) = if ctx.state.recording.active {
            (50.0, 14.0)
        } else {
            (44.0, 12.0)
        };
        (rw, rh, 136.0, 32.0)
    };

    let raw_margin: f32 = if ctx.is_touch() { 8.0 } else { 2.0 };
    let margin = raw_margin
        .min((safe[2] - 12.0).max(0.0) * 0.25)
        .min((safe[3] - 12.0).max(0.0) * 0.25);
    let max_w = (safe[2] - margin * 2.0).max(1.0);
    let max_h = (safe[3] - margin * 2.0).max(1.0);
    let t = hover_t.clamp(0.0, 1.0);
    let w = (rest_w + (exp_w - rest_w) * t).clamp(1.0, max_w);
    let h = (rest_h + (exp_h - rest_h) * t).clamp(1.0, max_h);

    let min_x = safe[0] + margin;
    let max_x = (safe[0] + safe[2] - w - margin).max(min_x);
    let min_y = safe[1] + margin;
    let max_y = (safe[1] + safe[3] - h - margin).max(min_y);

    let xf = if x_frac.is_finite() {
        x_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let yf = if y_frac.is_finite() {
        y_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let mut x = (safe[0] + xf * safe[2] - w * 0.5).clamp(min_x, max_x);
    let mut y = (safe[1] + yf * safe[3] - h * 0.5).clamp(min_y, max_y);
    match edge {
        ActivatorEdge::Top => y = min_y,
        ActivatorEdge::Bottom => y = max_y,
        ActivatorEdge::Left => x = min_x,
        ActivatorEdge::Right => x = max_x,
        ActivatorEdge::Free => {}
    }

    [x, y, w, h]
}

/// Draws the low-glare draggable smoked-ceramic morphing activator (`"activator"`).
///
/// Rests flush against its snapped edge (`44x12px` horizontally on top/bottom or `12x44px`
/// vertically on left/right) with a muted hairline border, thin subtle accent indicator, and zero
/// resting glow (or a restrained crimson pulse while recording). Warm glow and expanded status
/// chrome (`136x32px`) appear only when `hover_t > 0.05`. Touch viewports stay `>= 48x48`.
fn draw_activator(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let hover_t = if ctx.is_touch() || ctx.state.activator.dragging {
        0.0
    } else if ctx.is_gpu {
        ctx.state.motion.activator_hover.current.clamp(0.0, 1.0)
    } else if ctx.state.hovered_id.as_deref() == Some("activator") {
        1.0
    } else {
        0.0
    };
    let hover_norm = if hover_t > 0.05 {
        ((hover_t - 0.05) / 0.95).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let act_rect = compute_activator_rect(ctx, safe, hover_t);
    let focused = ctx.focused_id == Some("activator");
    let vis = if ctx.state.activator.auto_hide && !ctx.state.activator.dragging {
        ctx.state.activator.visibility.clamp(0.0, 1.0)
    } else {
        1.0
    };

    canvas.begin_region(RegionKind::Osd, "Selkies Activator", act_rect);

    let rest_a = if ctx.is_touch() {
        if ctx.theme.dark { 220_u8 } else { 232_u8 }
    } else if ctx.theme.dark {
        176_u8
    } else {
        196_u8
    }
    .min(ctx.theme.sheet_top.a);
    let target_a = ctx.theme.sheet_top.a;
    let handle_a_raw = (f32::from(rest_a) + f32::from(target_a.saturating_sub(rest_a)) * hover_t)
        .round()
        .clamp(0.0, 255.0) as u8;
    let top_raw = ctx.apply_hover_fill(ctx.theme.sheet_top.with_alpha(handle_a_raw), hover_norm);
    let bot_raw = ctx.apply_hover_fill(ctx.theme.sheet_bot.with_alpha(handle_a_raw), hover_norm);
    let bg_solid = top_raw.lerp(bot_raw, 0.5).blend_over(ctx.palette.bg_canvas);
    let fg_raw = best_ink(bg_solid, ctx.palette);
    let fps = current_fps(ctx.state);
    let title = ctx.state.app_title();

    // Keep the hit rect >= 48x48 on touch, while painting a sleek compact edge-hugging pill
    // (`36x22` horizontal or `22x36` vertical) flush (`2px`) against the snapped viewport edge.
    let paint_rect = if ctx.is_touch() && hover_t < 0.25 {
        let (_, _, edge) = ctx.state.activator.effective_position(UiShellId::Tactile);
        let vertical_edge = matches!(edge, ActivatorEdge::Left | ActivatorEdge::Right);
        let (pw, ph) = if vertical_edge {
            (22.0_f32.min(act_rect[2]), 36.0_f32.min(act_rect[3]))
        } else {
            (36.0_f32.min(act_rect[2]), 22.0_f32.min(act_rect[3]))
        };
        let px = match edge {
            ActivatorEdge::Left => act_rect[0],
            ActivatorEdge::Right => act_rect[0] + act_rect[2] - pw,
            _ => act_rect[0] + (act_rect[2] - pw) * 0.5,
        };
        let py = match edge {
            ActivatorEdge::Top => act_rect[1],
            ActivatorEdge::Bottom => act_rect[1] + act_rect[3] - ph,
            _ => act_rect[1] + (act_rect[3] - ph) * 0.5,
        };
        [px, py, pw, ph]
    } else {
        act_rect
    };

    if vis > 0.01 {
        let scale_a = |a: u8| ((f32::from(a) * vis).round().clamp(0.0, 255.0)) as u8;
        let radius = (paint_rect[2].min(paint_rect[3]) * 0.5).min(16.0);
        let top = top_raw.with_alpha(scale_a(top_raw.a));
        let bot = bot_raw.with_alpha(scale_a(bot_raw.a));
        let fg = fg_raw.with_alpha(scale_a(fg_raw.a));

        if ctx.is_gpu {
            let shadow_floor = if ctx.is_touch() { 0.45 } else { 0.28 };
            let sh_a = scale_a(
                (f32::from(ctx.theme.shadow_color.a)
                    * (shadow_floor + (1.0 - shadow_floor) * hover_norm))
                    .round()
                    .clamp(0.0, 255.0) as u8,
            );
            if sh_a > 0 {
                canvas.shadow(
                    paint_rect,
                    radius,
                    4.0 + hover_norm * 10.0,
                    1.5 + hover_norm * 3.5,
                    ctx.theme.shadow_color.with_alpha(sh_a),
                );
            }
            if focused {
                canvas.focus_glow(
                    paint_rect,
                    radius,
                    9.0,
                    ctx.palette.focus_halo.with_alpha(scale_a(140)),
                );
            } else if hover_norm > 0.0 {
                let glow_col = ui_kit::lerp_color(ctx.theme.accent_hi, ctx.theme.amber, 0.45);
                let alpha = scale_a((hover_norm * 82.0).round().clamp(0.0, 255.0) as u8);
                if alpha > 0 {
                    canvas.focus_glow(paint_rect, radius, 8.0, glow_col.with_alpha(alpha));
                }
            }
        }

        canvas.grad_v(paint_rect, radius, top, bot);
        let spec_floor = if ctx.is_touch() { 0.35 } else { 0.14 };
        let spec_a = scale_a(
            (f32::from(ctx.theme.specular_alpha) * (spec_floor + (1.0 - spec_floor) * hover_norm))
                .round()
                .clamp(0.0, 255.0) as u8,
        );
        if spec_a > 0 && paint_rect[2] >= paint_rect[3] {
            let inset = radius.min(paint_rect[2] * 0.3);
            let lw = (paint_rect[2] - inset * 2.0).max(0.0);
            if lw > 1.0 {
                canvas.hairline_h(
                    paint_rect[0] + inset,
                    paint_rect[1] + 1.0,
                    lw,
                    Color::rgba(255, 255, 255, spec_a),
                );
            }
        }

        let rest_border = if ctx.is_touch() {
            ui_kit::lerp_color(
                ctx.palette.border_strong,
                ctx.theme.accent_hi.with_alpha(180),
                0.30,
            )
        } else {
            ctx.palette
                .border_subtle
                .with_alpha(if ctx.theme.dark { 105 } else { 135 })
        };
        let border = if focused {
            ctx.palette.focus_halo
        } else if ctx.state.recording.active {
            ctx.theme
                .crimson
                .with_alpha(if hover_norm > 0.0 { 225 } else { 155 })
        } else if hover_norm > 0.0 {
            ui_kit::lerp_color(
                rest_border,
                ctx.theme.accent_hi.with_alpha(205),
                hover_norm * 0.65,
            )
        } else {
            rest_border
        };
        canvas.outline(
            paint_rect,
            radius,
            if focused { 2.0 } else { 1.0 },
            border.with_alpha(scale_a(border.a)),
        );

        let pulse = if ctx.is_gpu && ctx.state.recording.active {
            0.55 + 0.45 * (ctx.state.motion.pulse_secs * 4.5).sin().abs()
        } else {
            1.0
        };
        let dot_col = if ctx.state.recording.active {
            ctx.theme.crimson
        } else {
            status_color(ctx.state.snapshot.status, ctx.palette)
        };

        if paint_rect[2] >= 108.0 && paint_rect[3] >= 26.0 {
            // Expanded pill (136x32px): Selkies mark + app title + status dot + live FPS.
            let mark_sz = (paint_rect[3] - 10.0).clamp(16.0, 20.0);
            let mark_rect = [
                paint_rect[0] + 6.0,
                paint_rect[1] + (paint_rect[3] - mark_sz) * 0.5,
                mark_sz,
                mark_sz,
            ];
            ui_kit::draw_selkies_mark(
                canvas,
                mark_rect,
                ctx.theme.accent_hi.with_alpha(scale_a(255)),
                ctx.theme.amber.with_alpha(scale_a(255)),
                Color::WHITE.with_alpha(scale_a(255)),
            );

            let right_pad = 7.0;
            let fps_txt = if ctx.state.recording.active {
                format_elapsed(ctx.state.recording.elapsed_secs)
            } else {
                format!("{fps:.0} fps")
            };
            let fps_w = canvas
                .measure_text_face(Face::MonoBold, 9.5, &fps_txt)
                .0
                .min(44.0);
            let fps_x = paint_rect[0] + paint_rect[2] - right_pad - fps_w;
            let fps_rect = [fps_x, paint_rect[1] + 3.0, fps_w, paint_rect[3] - 6.0];
            let fps_col = if ctx.state.recording.active {
                wcag_accent_ink(ctx.theme.crimson, bg_solid, ctx.palette)
            } else {
                wcag_accent_ink(ctx.theme.amber, bg_solid, ctx.palette)
            };
            let fit_fps = canvas.fit_text_face(Face::MonoBold, 9.5, &fps_txt, fps_rect[2]);
            let _ = canvas.text_clipped_face(
                fps_rect,
                9.5,
                Face::MonoBold,
                fps_col.with_alpha(scale_a(fps_col.a)),
                TextAlign::Right,
                &fit_fps,
            );

            let dot_cx = fps_x - 6.5;
            let dot_cy = paint_rect[1] + paint_rect[3] * 0.5;
            if ctx.is_gpu && (hover_norm > 0.0 || ctx.state.recording.active) {
                let max_ga = if hover_norm > 0.0 { 72.0 } else { 18.0 };
                let ga = scale_a((max_ga * pulse).round().clamp(0.0, 255.0) as u8);
                if ga > 0 {
                    canvas.radial_glow([dot_cx, dot_cy], 6.5, dot_col.with_alpha(ga));
                }
            }
            canvas.circle(
                [dot_cx, dot_cy],
                2.8,
                dot_col.with_alpha(scale_a(dot_col.a)),
            );

            let tx = mark_rect[0] + mark_rect[2] + 5.0;
            let tw = (dot_cx - 6.0 - tx).max(14.0);
            let tbox = [tx, paint_rect[1] + 3.0, tw, paint_rect[3] - 6.0];
            let fit_title = canvas.fit_text_face(Face::Bold, 10.5, title, tbox[2]);
            let _ =
                canvas.text_clipped_face(tbox, 10.5, Face::Bold, fg, TextAlign::Left, &fit_title);
        } else if ctx.is_touch() {
            // Compact edge-hugging touch pill (`36x22` / `22x36`) inside the `48x48` hit target.
            let icon_sz = 12.0_f32;
            if paint_rect[3] > paint_rect[2] {
                let cx = paint_rect[0] + paint_rect[2] * 0.5;
                canvas.icon(
                    [paint_rect[0], paint_rect[1] + 4.0, paint_rect[2], 14.0],
                    icon_sz,
                    icon::MONITOR,
                    fg,
                );
                canvas.circle(
                    [cx, paint_rect[1] + paint_rect[3] - 7.0],
                    2.6,
                    dot_col.with_alpha(scale_a(220)),
                );
            } else {
                let cy = paint_rect[1] + paint_rect[3] * 0.5;
                canvas.icon(
                    [paint_rect[0] + 5.0, paint_rect[1], 14.0, paint_rect[3]],
                    icon_sz,
                    icon::MONITOR,
                    fg,
                );
                canvas.circle(
                    [paint_rect[0] + paint_rect[2] - 8.5, cy],
                    2.6,
                    dot_col.with_alpha(scale_a(220)),
                );
            }
        } else if paint_rect[3] > paint_rect[2] {
            let cx = paint_rect[0] + paint_rect[2] * 0.5;
            let dot_cy = paint_rect[1] + 7.5;
            let dot_r = if ctx.state.recording.active { 2.8 } else { 2.2 };
            if ctx.is_gpu && ctx.state.recording.active {
                let ga = scale_a((18.0 * pulse).round().clamp(0.0, 255.0) as u8);
                canvas.radial_glow([cx, dot_cy], 5.5, dot_col.with_alpha(ga));
            }
            let dot_a = scale_a(if hover_norm > 0.0 || ctx.state.recording.active {
                245
            } else {
                175
            });
            canvas.circle([cx, dot_cy], dot_r, dot_col.with_alpha(dot_a));

            let bar_y = dot_cy + dot_r + 4.0;
            let bar_h = (paint_rect[1] + paint_rect[3] - 6.0 - bar_y).max(6.0);
            let bar_w = 2.0;
            let bar_rect = [cx - bar_w * 0.5, bar_y, bar_w, bar_h];
            let acc_a = scale_a(if hover_norm > 0.0 { 205 } else { 112 });
            canvas.grad_v(
                bar_rect,
                1.0,
                ctx.theme.accent_hi.with_alpha(acc_a),
                ctx.theme.amber.with_alpha(acc_a),
            );
        } else {
            let cy = paint_rect[1] + paint_rect[3] * 0.5;
            let dot_cx = paint_rect[0] + 7.5;
            let dot_r = if ctx.state.recording.active { 2.8 } else { 2.2 };
            if ctx.is_gpu && ctx.state.recording.active {
                let ga = scale_a((18.0 * pulse).round().clamp(0.0, 255.0) as u8);
                canvas.radial_glow([dot_cx, cy], 5.5, dot_col.with_alpha(ga));
            }
            let dot_a = scale_a(if hover_norm > 0.0 || ctx.state.recording.active {
                245
            } else {
                175
            });
            canvas.circle([dot_cx, cy], dot_r, dot_col.with_alpha(dot_a));

            let bar_x = dot_cx + dot_r + 4.0;
            let bar_w = (paint_rect[0] + paint_rect[2] - 6.0 - bar_x).max(6.0);
            let bar_h = 2.0;
            let bar_rect = [bar_x, cy - bar_h * 0.5, bar_w, bar_h];
            let acc_a = scale_a(if hover_norm > 0.0 { 205 } else { 112 });
            canvas.grad_h(
                bar_rect,
                1.0,
                ctx.theme.accent_hi.with_alpha(acc_a),
                ctx.theme.amber.with_alpha(acc_a),
            );
        }
    }

    let accessible = if ctx.state.recording.active {
        format!(
            "{title} | REC {}",
            format_elapsed(ctx.state.recording.elapsed_secs)
        )
    } else {
        format!("{title} | {fps:.0} fps")
    };
    canvas.tag_element(
        "activator",
        ElementRole::Button,
        &accessible,
        act_rect,
        focused,
        true,
        Some(fg_raw),
        Some(bg_solid),
    );
    canvas.end_region();
}

/// Shared vertical chrome dimensions for the open command sheet so height estimation and drawing
/// stay tightly synchronized with zero dead space.
#[derive(Clone, Copy)]
struct SheetChrome {
    pad_x: f32,
    top_pad: f32,
    header_h: f32,
    quick_h: f32,
    quick_in_body: bool,
    tab_btn_h: f32,
    tab_tray_pad: f32,
    tab_bar_h: f32,
    content_gap_top: f32,
    content_gap_bot: f32,
}

impl SheetChrome {
    /// Computes vertical chrome metrics for the current viewport and input mode.
    fn compute(ctx: &DrawCtx<'_>, narrow: bool, quick_in_body: bool) -> Self {
        let pad_x = if narrow || quick_in_body {
            10.0
        } else {
            SHEET_PAD_X
        };
        let top_pad = if quick_in_body { 4.0 } else { 10.0 };
        let header_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 44.0 };
        let quick_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 42.0 };
        let tab_btn_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 46.0 };
        let tab_tray_pad = if quick_in_body { 4.0 } else { 6.0 };
        let tab_bar_h = tab_btn_h + tab_tray_pad * 2.0;
        let content_gap_top = if quick_in_body { 5.0 } else { 8.0 };
        let content_gap_bot = 4.0;
        Self {
            pad_x,
            top_pad,
            header_h,
            quick_h,
            quick_in_body,
            tab_btn_h,
            tab_tray_pad,
            tab_bar_h,
            content_gap_top,
            content_gap_bot,
        }
    }

    /// Fixed pinned height above the scrollable tab body.
    fn top_chrome_h(&self) -> f32 {
        if self.quick_in_body {
            self.top_pad + self.header_h + 4.0
        } else {
            self.top_pad + self.header_h + 9.0 + self.quick_h + 5.0
        }
    }

    /// Total fixed vertical chrome reserved above and below the active tab's scrollable viewport.
    fn total_chrome_h(&self) -> f32 {
        self.top_chrome_h() + self.content_gap_top + self.content_gap_bot + self.tab_bar_h
    }
}

/// Estimates the tight natural height of the open command sheet for the active tab.
fn estimate_sheet_height(
    ctx: &DrawCtx<'_>,
    sheet_w: f32,
    narrow: bool,
    quick_in_body: bool,
) -> f32 {
    let chrome = SheetChrome::compute(ctx, narrow, quick_in_body);
    let inner_w = (sheet_w - chrome.pad_x * 2.0).max(MIN_TOUCH_PX);
    let tab_h = match ctx.state.active_tab % 5 {
        0 => estimate_tab_stream_height(ctx, inner_w),
        1 => estimate_tab_display_height(ctx, inner_w),
        2 => estimate_tab_audio_height(ctx, inner_w),
        3 => estimate_tab_tools_height(ctx, inner_w),
        _ => estimate_tab_stats_height(ctx, inner_w),
    };
    let quick_body_h = if quick_in_body {
        chrome.quick_h + ROW_GAP
    } else {
        0.0
    };
    chrome.total_chrome_h() + (quick_body_h + tab_h + SCROLL_PAD_BOTTOM).max(MIN_TOUCH_PX)
}

/// Computes the target open command-sheet rectangle and corner radius for `safe`, sized tightly
/// to the active tab's real content and safely bounded within `safe`.
fn compute_sheet_rect(ctx: &DrawCtx<'_>, safe: [f32; 4]) -> ([f32; 4], f32) {
    let narrow = ctx.metrics.width < 760 || safe[2] < 720.0;
    let quick_in_body = ctx.metrics.is_phone_landscape() || safe[3] < 460.0;
    let mobile = ctx.metrics.is_mobile();

    let margin_x = if safe[2] < 360.0 {
        4.0_f32.min(safe[2] * 0.06)
    } else if narrow || mobile {
        4.0
    } else {
        20.0
    };
    let margin_y = if safe[3] < 240.0 {
        4.0_f32.min(safe[3] * 0.06)
    } else if narrow || quick_in_body || mobile {
        4.0
    } else {
        14.0
    };

    let max_w = (safe[2] - margin_x * 2.0).max(1.0);
    let max_h = (safe[3] - margin_y * 2.0).max(1.0);
    let w = if narrow || mobile {
        max_w
    } else {
        max_w.min(940.0)
    };

    let h = if safe[2] < 240.0 || safe[3] < 160.0 {
        max_h
    } else {
        let desired_h = estimate_sheet_height(ctx, w, narrow, quick_in_body);
        let cap_h = if mobile || narrow { max_h } else { 680.0 };
        desired_h.min(cap_h).min(max_h)
    };

    let x = safe[0] + (safe[2] - w) * 0.5;
    let y = if quick_in_body {
        safe[1] + (safe[3] - h) * 0.5
    } else {
        (safe[1] + safe[3] - h - margin_y).max(safe[1] + margin_y)
    };
    let radius = if safe[2] < 160.0 || safe[3] < 120.0 {
        12.0
    } else if quick_in_body {
        18.0
    } else {
        24.0
    };
    ([x, y, w, h], radius)
}

/// Draws the open 5-tab command sheet with GPU open/close morph animation, pinned header and
/// bottom tab bar, and a clipped scrollable body wired to [`UiState::shell_scroll`].
fn draw_dashboard(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4], open_t: f32) {
    let narrow = ctx.metrics.width < 760 || safe[2] < 720.0;
    let quick_in_body = ctx.metrics.is_phone_landscape() || safe[3] < 460.0;
    let (target_rect, sheet_radius) = compute_sheet_rect(ctx, safe);

    // Subtle dark backdrop tint fading with open_t (visual only, never a region so BackdropDismiss
    // fires cleanly when clicking outside the sheet).
    if ctx.is_gpu && open_t > 0.01 {
        let max_alpha = if ctx.theme.dark { 104.0 } else { 64.0 };
        let alpha = (open_t * max_alpha).round().clamp(0.0, 255.0) as u8;
        if alpha > 0 {
            canvas.fill_rect(ctx.metrics.viewport_rect(), Color::rgba(8, 6, 9, alpha));
        }
    }

    // While animating open/closed on GPU, morph smoothly out of the activator rectangle.
    let animating = ctx.is_gpu && open_t < 0.995;
    let sheet_rect = if animating {
        let act_rect = compute_activator_rect(ctx, safe, 0.0);
        let morphed = ui_kit::lerp_rect(act_rect, target_rect, open_t);
        let slide_y = (1.0 - open_t) * 18.0;
        [morphed[0], morphed[1] + slide_y, morphed[2], morphed[3]]
    } else {
        target_rect
    };

    if ctx.is_gpu {
        ui_kit::glass_panel(
            canvas,
            sheet_rect,
            sheet_radius,
            ctx.theme.sheet_top,
            ctx.theme.sheet_bot,
            ctx.palette.border_strong,
            ctx.theme.specular_alpha,
            ctx.theme.shadow_color,
        );
        canvas.push_clip(sheet_rect);
        let rose_a = if ctx.theme.dark { 28 } else { 18 };
        let amber_a = if ctx.theme.dark { 22 } else { 14 };
        canvas.radial_glow(
            [sheet_rect[0] + sheet_rect[2] * 0.16, sheet_rect[1] + 24.0],
            (sheet_rect[2] * 0.34).max(8.0),
            ctx.theme.accent_hi.with_alpha(rose_a),
        );
        canvas.radial_glow(
            [sheet_rect[0] + sheet_rect[2] * 0.84, sheet_rect[1] + 28.0],
            (sheet_rect[2] * 0.28).max(8.0),
            ctx.theme.amber.with_alpha(amber_a),
        );
        canvas.pop_clip();
    } else {
        canvas.grad_v(
            sheet_rect,
            sheet_radius,
            ctx.theme.sheet_top,
            ctx.theme.sheet_bot,
        );
        canvas.outline(sheet_rect, sheet_radius, 1.0, ctx.palette.border_strong);
    }

    // Skip inner controls during the earliest collapse/expand phase so text never crushes.
    if animating && (open_t < 0.65 || sheet_rect[2] < 240.0 || sheet_rect[3] < 200.0) {
        return;
    }

    let layout_rect = if animating {
        let dy = (1.0 - open_t) * 24.0;
        [
            target_rect[0],
            target_rect[1] + dy,
            target_rect[2],
            target_rect[3],
        ]
    } else {
        target_rect
    };
    if animating {
        canvas.push_clip(sheet_rect);
    }

    let sheet_bg = ctx
        .theme
        .sheet_top
        .lerp(ctx.theme.sheet_bot, 0.5)
        .blend_over(ctx.palette.bg_canvas);

    // Extreme tiny viewports (for example 64x64 or 200x120): render a clean compact micro-sheet
    // so controls never overlap, clip, or extend outside `safe`.
    if layout_rect[2] < 240.0 || layout_rect[3] < 160.0 {
        draw_micro_dashboard(canvas, ctx, layout_rect, sheet_bg);
        if animating {
            canvas.pop_clip();
        }
        return;
    }

    let chrome = SheetChrome::compute(ctx, narrow, quick_in_body);
    let inner_x = layout_rect[0] + chrome.pad_x;
    let inner_w = (layout_rect[2] - chrome.pad_x * 2.0).max(MIN_TOUCH_PX);

    let top_chrome_h = chrome.top_chrome_h();
    let top_chrome_rect = [
        layout_rect[0],
        layout_rect[1],
        layout_rect[2],
        top_chrome_h.min(layout_rect[3]),
    ];

    canvas.begin_region(RegionKind::Chrome, "Selkies Header Chrome", top_chrome_rect);

    let mut y = layout_rect[1] + chrome.top_pad;
    draw_header(
        canvas,
        ctx,
        sheet_bg,
        [inner_x, y, inner_w, chrome.header_h],
    );
    y += chrome.header_h + 4.0;
    canvas.hairline_h(
        layout_rect[0] + 1.0,
        y,
        (layout_rect[2] - 2.0).max(0.0),
        ctx.palette.border_subtle,
    );

    if !chrome.quick_in_body {
        y += 5.0;
        draw_quick_rail(canvas, ctx, sheet_bg, [inner_x, y, inner_w, chrome.quick_h]);
        y += chrome.quick_h + 5.0;
        canvas.hairline_h(
            layout_rect[0] + 1.0,
            y,
            (layout_rect[2] - 2.0).max(0.0),
            ctx.palette.border_subtle,
        );
    }
    y += chrome.content_gap_top;
    canvas.end_region();

    let tab_bar_y = layout_rect[1] + layout_rect[3] - chrome.tab_bar_h;
    let content_bottom = tab_bar_y - chrome.content_gap_bot;
    let body_h = (content_bottom - y).max(0.0);
    if body_h >= MIN_TOUCH_PX {
        let body_viewport = [inner_x, y, inner_w, body_h];
        canvas.begin_region(RegionKind::Content, "Selkies Tab Content", body_viewport);
        canvas.push_clip(body_viewport);

        let raw_scroll = ctx.state.shell_scroll.visual_offset();
        let scroll_y = if raw_scroll.is_finite() {
            raw_scroll
        } else {
            0.0
        };
        let start_y = body_viewport[1] - scroll_y;
        let mut cur_y = start_y;

        if chrome.quick_in_body {
            draw_quick_rail(
                canvas,
                ctx,
                sheet_bg,
                [inner_x, cur_y, inner_w, chrome.quick_h],
            );
            cur_y += chrome.quick_h + ROW_GAP;
        }

        let tab_h = match ctx.state.active_tab % 5 {
            0 => draw_tab_stream(canvas, ctx, sheet_bg, inner_x, cur_y, inner_w),
            1 => draw_tab_display(canvas, ctx, sheet_bg, inner_x, cur_y, inner_w),
            2 => draw_tab_audio(canvas, ctx, sheet_bg, inner_x, cur_y, inner_w),
            3 => draw_tab_tools(canvas, ctx, sheet_bg, inner_x, cur_y, inner_w),
            _ => draw_tab_stats(canvas, ctx, sheet_bg, inner_x, cur_y, inner_w),
        };
        let content_height = ((cur_y - start_y) + tab_h + SCROLL_PAD_BOTTOM).max(0.0);
        canvas.register_scroll_area("shell", body_viewport, content_height);
        canvas.pop_clip();

        let track_color = if ctx.theme.dark {
            Color::rgba(255, 255, 255, 24)
        } else {
            Color::rgba(0, 0, 0, 22)
        };
        ui_kit::draw_scrollbar(
            canvas,
            body_viewport,
            ctx.state.shell_scroll.pos,
            ctx.state.shell_scroll.overscroll.offset,
            content_height,
            ctx.theme.accent_hi.with_alpha(180),
            track_color,
        );
        canvas.end_region();
    }

    let tab_tray_rect = [layout_rect[0], tab_bar_y, layout_rect[2], chrome.tab_bar_h];
    canvas.begin_region(RegionKind::Chrome, "Selkies Bottom Tabs", tab_tray_rect);
    let tray_inset = [
        layout_rect[0] + 1.0,
        tab_bar_y,
        (layout_rect[2] - 2.0).max(0.0),
        (chrome.tab_bar_h - 1.0).max(0.0),
    ];
    let bottom_r = (sheet_radius - 1.0).max(0.0);
    canvas.rounded_rect(tray_inset, bottom_r, ctx.theme.tray_bg);
    canvas.fill_rect(
        [
            tray_inset[0],
            tray_inset[1],
            tray_inset[2],
            bottom_r.min(tray_inset[3] * 0.5),
        ],
        ctx.theme.tray_bg,
    );
    canvas.hairline_h(
        layout_rect[0] + 1.0,
        tab_bar_y,
        (layout_rect[2] - 2.0).max(0.0),
        ctx.palette.border_subtle,
    );
    canvas.outline(layout_rect, sheet_radius, 1.0, ctx.palette.border_strong);
    let tray_solid = ctx.theme.tray_bg.blend_over(sheet_bg);
    draw_bottom_tab_bar(
        canvas,
        ctx,
        tray_solid,
        [
            inner_x,
            tab_bar_y + chrome.tab_tray_pad,
            inner_w,
            chrome.tab_btn_h,
        ],
    );
    canvas.end_region();

    if animating {
        canvas.pop_clip();
    }
}

/// Renders a minimal, overflow-proof command card when the viewport is too small (`< 240x160`)
/// to fit the full multi-section sheet.
fn draw_micro_dashboard(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    layout_rect: [f32; 4],
    sheet_bg: Color,
) {
    canvas.begin_region(RegionKind::Chrome, "Selkies Compact Sheet", layout_rect);
    let pad = 6.0;
    let iw = (layout_rect[2] - pad * 2.0).max(16.0);
    let ih = (layout_rect[3] - pad * 2.0).max(16.0);

    if iw >= 140.0 && ih >= 84.0 {
        let row_h = if ctx.is_touch() {
            MIN_TOUCH_PX.min((ih - 6.0) * 0.5).max(28.0)
        } else {
            34.0
        };
        let top_y = layout_rect[1] + pad;
        let btn_w = row_h;
        let mark_sz = (row_h - 8.0).clamp(18.0, 26.0);
        ui_kit::draw_selkies_mark(
            canvas,
            [
                layout_rect[0] + pad,
                top_y + (row_h - mark_sz) * 0.5,
                mark_sz,
                mark_sz,
            ],
            ctx.theme.accent_hi,
            ctx.theme.amber,
            Color::WHITE,
        );
        let tx = layout_rect[0] + pad + mark_sz + 6.0;
        let tw = (layout_rect[0] + layout_rect[2] - pad - btn_w - 6.0 - tx).max(16.0);
        let fg = best_ink(sheet_bg, ctx.palette);
        let fit_t = canvas.fit_text_face(Face::Bold, 12.0, ctx.state.app_title(), tw);
        let _ = canvas.text_clipped_face(
            [tx, top_y + (row_h - 16.0) * 0.5, tw, 16.0],
            12.0,
            Face::Bold,
            fg,
            TextAlign::Left,
            &fit_t,
        );
        draw_header_pill(
            canvas,
            ctx,
            sheet_bg,
            HeaderPill {
                id: "close_dashboard",
                icon: icon::CHEVRON_DOWN,
                label: "",
                accessible: "Hide Dashboard",
                rect: [
                    layout_rect[0] + layout_rect[2] - pad - btn_w,
                    top_y,
                    btn_w,
                    row_h,
                ],
                focused: ctx.focused_id == Some("close_dashboard"),
            },
        );

        let bot_y = layout_rect[1] + layout_rect[3] - pad - row_h;
        let tabs: [(&str, &str); 5] = [
            ("tab:0", icon::PLAY),
            ("tab:1", icon::MONITOR),
            ("tab:2", icon::SPEAKER),
            ("tab:3", icon::WRENCH),
            ("tab:4", icon::ACTIVITY),
        ];
        let gap = 4.0;
        let min_tw = if ctx.is_touch() { MIN_TOUCH_PX } else { 30.0 };
        let max_tabs = (((iw + gap) / (min_tw + gap)).floor() as usize).clamp(1, 5);
        let tab_w = ((iw - gap * ((max_tabs - 1) as f32)) / (max_tabs as f32)).max(min_tw);
        let active_idx = ctx.state.active_tab % 5;
        for (idx, &(id, glyph)) in tabs.iter().take(max_tabs).enumerate() {
            let bx = layout_rect[0] + pad + (idx as f32) * (tab_w + gap);
            if bx + tab_w > layout_rect[0] + layout_rect[2] - pad + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                sheet_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Tab,
                    icon: Some(glyph),
                    label: "",
                    rect: [bx, bot_y, tab_w, row_h],
                    active: idx == active_idx,
                    gradient_active: idx == active_idx,
                    danger: false,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
    } else {
        let bw = iw.clamp(24.0, 44.0);
        let bh = ih.clamp(24.0, 44.0);
        let bx = layout_rect[0] + (layout_rect[2] - bw) * 0.5;
        let by = layout_rect[1] + (layout_rect[3] - bh) * 0.5;
        draw_header_pill(
            canvas,
            ctx,
            sheet_bg,
            HeaderPill {
                id: "close_dashboard",
                icon: icon::CHEVRON_DOWN,
                label: "",
                accessible: "Hide Dashboard",
                rect: [bx, by, bw, bh],
                focused: ctx.focused_id == Some("close_dashboard"),
            },
        );
    }
    canvas.end_region();
}

/// Draws the Selkies header bar: Selkies mark, `state.app_title()`, transport and role badges,
/// live mono stream subtitle, and Search/Hide action pills.
fn draw_header(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let icon_only = rect[2] < 540.0;
    let btn_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 36.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let gap = TIGHT_GAP;

    let show_hub = ctx.state.snapshot.capabilities.supports_sealskin_hub && rect[2] >= 220.0;
    let (w_hub, w_search, w_hide) = if icon_only {
        let w = if ctx.is_touch() { MIN_TOUCH_PX } else { 38.0 };
        (if show_hub { w } else { 0.0 }, w, w)
    } else {
        (if show_hub { 78.0 } else { 0.0 }, 98.0, 76.0)
    };
    let right_w = w_search + w_hide + gap + if show_hub { w_hub + gap } else { 0.0 };
    let left_w = (rect[2] - right_w - 10.0).max(80.0);

    let orb_sz = if icon_only { 32.0 } else { 34.0 };
    let orb_y = rect[1] + (rect[3] - orb_sz) * 0.5;
    let orb_rect = [rect[0], orb_y, orb_sz, orb_sz];
    ui_kit::draw_selkies_mark(
        canvas,
        orb_rect,
        ctx.theme.accent_hi,
        ctx.theme.amber,
        Color::WHITE,
    );

    let tx = rect[0] + orb_sz + 10.0;
    let text_w = (left_w - orb_sz - 10.0).max(40.0);
    let fg = best_ink(parent_bg, ctx.palette);
    let app_title = ctx.state.app_title();
    let title_sz = if icon_only { 13.5 } else { 15.0 };
    let title_meas = canvas.measure_text_face(Face::Bold, title_sz, app_title).0;
    let title_alloc = title_meas.min(text_w);
    let title_rect = [tx, rect[1] + 4.0, title_alloc, 18.0];
    let fitted_title = canvas.fit_text_face(Face::Bold, title_sz, app_title, title_rect[2]);
    let _ = canvas.text_clipped_face(
        title_rect,
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fitted_title,
    );

    let mut badge_x = tx + title_alloc + 8.0;
    let badge_y = rect[1] + 4.0;
    let badge_h = 18.0;
    let proto_lbl = match ctx.state.snapshot.transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WR",
    };
    let proto_w = 34.0;
    if badge_x + proto_w <= tx + text_w {
        let proto_bg = ctx.palette.accent_soft.blend_over(parent_bg);
        let proto_fg = wcag_accent_ink(ctx.theme.accent_hi, proto_bg, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_x, badge_y, proto_w, badge_h],
            proto_lbl,
            proto_fg,
            proto_bg,
            ctx.palette.accent.with_alpha(120),
        );
        badge_x += proto_w + 6.0;
    }

    let role_lbl = match ctx.state.snapshot.role {
        SessionRole::Controller => "Controller",
        SessionRole::Collaborator => "Collab",
        SessionRole::Viewer => "Viewer",
    };
    let role_w = 78.0;
    if badge_x + role_w <= tx + text_w {
        let role_bg = ctx.theme.jade_soft.blend_over(parent_bg);
        let role_fg = wcag_accent_ink(ctx.theme.jade, role_bg, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_x, badge_y, role_w, badge_h],
            role_lbl,
            role_fg,
            role_bg,
            ctx.theme.jade.with_alpha(120),
        );
    }

    let subtitle = header_stream_subtitle(ctx.state);
    let sub_rect = [tx, rect[1] + 24.0, text_w, 16.0];
    let sub_fg = secondary_ink(parent_bg, ctx.palette);
    let fitted_sub = canvas.fit_text_face(Face::Mono, 10.5, &subtitle, sub_rect[2]);
    let _ = canvas.text_clipped_face(
        sub_rect,
        10.5,
        Face::Mono,
        sub_fg,
        TextAlign::Left,
        &fitted_sub,
    );

    canvas.tag_element(
        "selkies_title",
        ElementRole::Label,
        &format!("{app_title} | {subtitle}"),
        [rect[0], rect[1], left_w, rect[3]],
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );

    let mut bx = rect[0] + rect[2] - right_w;
    if show_hub {
        draw_header_pill(
            canvas,
            ctx,
            parent_bg,
            HeaderPill {
                id: "session:return_hub",
                icon: icon::LAYERS,
                label: if icon_only { "" } else { "Hub" },
                accessible: "Return to Session Hub",
                rect: [bx, btn_y, w_hub, btn_h],
                focused: ctx.focused_id == Some("session:return_hub"),
            },
        );
        bx += w_hub + gap;
    }
    draw_header_pill(
        canvas,
        ctx,
        parent_bg,
        HeaderPill {
            id: "modal:palette",
            icon: icon::SEARCH,
            label: if icon_only { "" } else { "Search" },
            accessible: "Open Command Palette",
            rect: [bx, btn_y, w_search, btn_h],
            focused: ctx.focused_id == Some("modal:palette"),
        },
    );
    bx += w_search + gap;

    draw_header_pill(
        canvas,
        ctx,
        parent_bg,
        HeaderPill {
            id: "close_dashboard",
            icon: icon::CHEVRON_DOWN,
            label: if icon_only { "" } else { "Hide" },
            accessible: "Hide Dashboard",
            rect: [bx, btn_y, w_hide, btn_h],
            focused: ctx.focused_id == Some("close_dashboard"),
        },
    );
}

/// Visual accent treatment for featured ceramic Quick Strip tiles.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuickAccent {
    Rose,
    Sky,
}

/// Quick action descriptor rendered in the horizontal ceramic Quick Strip.
struct QuickTile<'a> {
    id: &'a str,
    role: ElementRole,
    icon: &'a str,
    title: &'a str,
    sub: String,
    active: bool,
    danger: bool,
    accent: Option<QuickAccent>,
}

/// Returns `true` when the file manager is enabled with upload or download access.
const fn files_accessible(r: RenderableFlags) -> bool {
    r.files && (r.file_upload || r.file_download)
}

/// Builds the exact set of Quick Strip tiles that fit inside `rail_w`.
fn build_quick_rail_tiles<'a>(ctx: &DrawCtx<'a>, rail_w: f32) -> Vec<QuickTile<'a>> {
    let r = ctx.renderable;
    let cond = conditional_ctx(ctx.state);
    let compact = rail_w < 500.0;
    let active_tab = ctx.state.active_tab % 5;

    let stats_mode = ctx.state.stats_overlay.mode;
    let stats_sub = match stats_mode {
        StatsOverlayMode::Off => "Off",
        StatsOverlayMode::CompactStrip => "Strip",
        StatsOverlayMode::FullPanel => "Full",
    };

    let mut tiles: Vec<QuickTile<'_>> = vec![QuickTile {
        id: "stats_overlay:cycle",
        role: ElementRole::Button,
        icon: icon::ACTIVITY,
        title: if compact { "HUD" } else { "Stats HUD" },
        sub: stats_sub.to_owned(),
        active: stats_mode != StatsOverlayMode::Off,
        danger: false,
        accent: None,
    }];

    if r.apps {
        tiles.push(QuickTile {
            id: "apps:open",
            role: ElementRole::Button,
            icon: icon::GRID,
            title: "Apps",
            sub: "Catalog".to_owned(),
            active: false,
            danger: false,
            accent: Some(QuickAccent::Rose),
        });
    }

    if files_accessible(r) {
        tiles.push(QuickTile {
            id: "files:open",
            role: ElementRole::Button,
            icon: icon::FOLDER,
            title: "Files",
            sub: "Manager".to_owned(),
            active: false,
            danger: false,
            accent: Some(QuickAccent::Sky),
        });
    }

    if r.fullscreen {
        let is_fs = ctx.state.snapshot.display_mode == DisplayMode::Fullscreen;
        tiles.push(QuickTile {
            id: if is_fs {
                "mode:windowed"
            } else {
                "mode:fullscreen"
            },
            role: ElementRole::Button,
            icon: if is_fs {
                icon::EXIT_FULLSCREEN
            } else {
                icon::FULLSCREEN
            },
            title: if compact { "Full" } else { "Fullscreen" },
            sub: if is_fs {
                "Active".to_owned()
            } else {
                "Window".to_owned()
            },
            active: is_fs,
            danger: false,
            accent: None,
        });
    }

    if r.gaming_mode && !ctx.is_touch() {
        let gaming = setting_bool(ctx.state, &cond, "input.gaming_mode", false);
        tiles.push(QuickTile {
            id: "control:input.gaming_mode",
            role: ElementRole::Toggle,
            icon: icon::SPARKLE,
            title: "Gaming",
            sub: if gaming {
                "Locked".to_owned()
            } else {
                "Off".to_owned()
            },
            active: gaming,
            danger: false,
            accent: None,
        });
    }

    // Display tab renders a prominent Multi-Monitor card with `display2:open_picker`, so keep the
    // Quick Strip entry on the other tabs to avoid duplicate element IDs on the same frame.
    if !r.is_secondary_display && r.second_screen && active_tab != 1 {
        tiles.push(QuickTile {
            id: "display2:open_picker",
            role: ElementRole::Button,
            icon: icon::MONITOR,
            title: if compact { "+Screen" } else { "Add Display" },
            sub: "Extend".to_owned(),
            active: ctx.state.screen_placement.open,
            danger: false,
            accent: None,
        });
    }

    if r.recording {
        let rec_sub = if ctx.state.recording.active {
            format_elapsed(ctx.state.recording.elapsed_secs)
        } else {
            "Ready".to_owned()
        };
        tiles.push(QuickTile {
            id: "recording:toggle",
            role: ElementRole::Toggle,
            icon: icon::RECORD,
            title: "Record",
            sub: rec_sub,
            active: ctx.state.recording.active,
            danger: ctx.state.recording.active,
            accent: None,
        });
    }

    // Tools tab renders `gamepad:touch_toggle` inside its Live Gamepad section.
    if (ctx.is_touch() || r.gamepads) && active_tab != 3 {
        tiles.push(QuickTile {
            id: "gamepad:touch_toggle",
            role: ElementRole::Toggle,
            icon: icon::GAMEPAD,
            title: if compact { "Pad" } else { "Touch Pad" },
            sub: if ctx.state.touch_gamepad_open {
                "Shown".to_owned()
            } else {
                "Hidden".to_owned()
            },
            active: ctx.state.touch_gamepad_open,
            danger: false,
            accent: None,
        });
    }

    if ctx.state.snapshot.capabilities.supports_seamless {
        let is_seamless = ctx.state.snapshot.display_mode == DisplayMode::Seamless;
        tiles.push(QuickTile {
            id: if is_seamless {
                "mode:windowed"
            } else {
                "mode:seamless"
            },
            role: ElementRole::Button,
            icon: icon::GRID,
            title: "Seamless",
            sub: if is_seamless {
                "Active".to_owned()
            } else {
                "Off".to_owned()
            },
            active: is_seamless,
            danger: false,
            accent: None,
        });
    }

    // Bound tile count so touch viewports keep >= 48px targets and desktop rows stay readable.
    let min_tile_w = if ctx.is_touch() { 70.0 } else { 90.0 };
    let max_fit = (((rail_w + GAP) / (min_tile_w + GAP)).floor() as usize).max(1);
    if tiles.len() > max_fit {
        tiles.truncate(max_fit);
    }

    let count = tiles.len();
    if count == 0 {
        return tiles;
    }
    let floor_w = if ctx.is_touch() {
        MIN_TOUCH_PX.min(rail_w)
    } else {
        44.0_f32.min(rail_w)
    };
    let tile_w = ((rail_w - GAP * ((count - 1) as f32)) / (count as f32))
        .max(floor_w)
        .min(rail_w);
    let mut visible = 0;
    for idx in 0..count {
        let rel_x = (idx as f32) * (tile_w + GAP);
        if rel_x + tile_w > rail_w + 0.5 {
            break;
        }
        visible += 1;
    }
    tiles.truncate(visible);
    tiles
}

/// Draws the compact Quick Strip strictly from enabled Selkies capabilities and renderable flags.
fn draw_quick_rail(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let tiles = build_quick_rail_tiles(ctx, rect[2]);
    if tiles.is_empty() {
        return;
    }

    let count = tiles.len();
    let floor_w = if ctx.is_touch() {
        MIN_TOUCH_PX.min(rect[2])
    } else {
        44.0_f32.min(rect[2])
    };
    let tile_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32))
        .max(floor_w)
        .min(rect[2]);
    for (idx, tile) in tiles.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (tile_w + GAP);
        if x + tile_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        draw_quick_tile(
            canvas,
            ctx,
            parent_bg,
            tile,
            [x, rect[1], tile_w, rect[3]],
            ctx.focused_id == Some(tile.id),
        );
    }
}

/// Renders one ceramic quick-action tile with Phosphor icon, hover glow, bold title, and status.
fn draw_quick_tile(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    tile: &QuickTile<'_>,
    rect: [f32; 4],
    focused: bool,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(tile.id);
    let base_fill = if tile.danger {
        ctx.theme.crimson_soft.blend_over(ctx.theme.card_top)
    } else if tile.active {
        ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
    } else if let Some(accent) = tile.accent {
        let tint = match accent {
            QuickAccent::Rose => {
                ctx.theme
                    .accent_hi
                    .with_alpha(if ctx.theme.dark { 34 } else { 22 })
            }
            QuickAccent::Sky => ctx
                .theme
                .sky
                .with_alpha(if ctx.theme.dark { 34 } else { 22 }),
        };
        tint.blend_over(ctx.theme.card_top)
    } else {
        ctx.theme.card_top
    };
    let fill = ctx.apply_hover_fill(base_fill, hover_t);
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if ctx.is_gpu {
        if focused || tile.active || tile.danger {
            let glow_col = if focused {
                ctx.palette.focus_halo.with_alpha(120)
            } else if tile.danger {
                ctx.theme.crimson.with_alpha(92)
            } else {
                ctx.theme.accent_hi.with_alpha(72)
            };
            canvas.focus_glow(rect, radius, 6.0, glow_col);
        } else if let Some(accent) = tile.accent {
            if hover_t > 0.02 {
                let col = match accent {
                    QuickAccent::Rose => ctx.theme.accent_hi,
                    QuickAccent::Sky => ctx.theme.sky,
                };
                let alpha = (hover_t * 84.0).round().clamp(0.0, 255.0) as u8;
                if alpha > 0 {
                    canvas.focus_glow(rect, radius, 6.0 + hover_t * 3.0, col.with_alpha(alpha));
                }
            }
        } else {
            ctx.emit_hover_glow(canvas, rect, radius, hover_t);
        }
    }

    canvas.rounded_rect(rect, radius, fill);
    let border = if focused {
        ctx.palette.focus_halo
    } else if tile.danger {
        ctx.theme.crimson
    } else if tile.active {
        ctx.palette.accent
    } else if let Some(accent) = tile.accent {
        let base_col = match accent {
            QuickAccent::Rose => ctx.theme.accent_hi,
            QuickAccent::Sky => ctx.theme.sky,
        };
        let rest_a = if ctx.theme.dark { 132 } else { 118 };
        let hov_a = if ctx.theme.dark { 220 } else { 196 };
        ui_kit::lerp_color(
            base_col.with_alpha(rest_a),
            base_col.with_alpha(hov_a),
            hover_t,
        )
    } else if hover_t > 0.1 {
        ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.5)
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

    let compact = rect[2] < 92.0;
    let icon_sz = if compact { 14.5 } else { 16.5 };
    let icon_box = [
        rect[0] + if compact { 6.0 } else { 9.0 },
        rect[1] + (rect[3] - 20.0) * 0.5,
        18.0,
        20.0,
    ];
    let icon_col = if tile.danger {
        wcag_accent_ink(ctx.theme.crimson, bg_solid, ctx.palette)
    } else if tile.active {
        wcag_accent_ink(ctx.theme.accent_hi, bg_solid, ctx.palette)
    } else if let Some(accent) = tile.accent {
        let pref = match accent {
            QuickAccent::Rose => ctx.theme.accent_hi,
            QuickAccent::Sky => ctx.theme.sky,
        };
        wcag_accent_ink(pref, bg_solid, ctx.palette)
    } else {
        fg
    };
    canvas.icon(icon_box, icon_sz, tile.icon, icon_col);

    let tx = icon_box[0] + icon_box[2] + if compact { 4.0 } else { 6.0 };
    let tw = (rect[0] + rect[2] - tx - 6.0).max(12.0);
    let title_rect = [tx, rect[1] + 7.0, tw, 15.0];
    let sub_rect = [tx, rect[1] + rect[3] - 19.0, tw, 13.0];

    let title_sz = if compact { 10.5 } else { 11.5 };
    let sub_sz = 9.5;
    let fit_title = canvas.fit_text_face(Face::Bold, title_sz, tile.title, title_rect[2]);
    let fit_sub = canvas.fit_text_face(Face::Regular, sub_sz, &tile.sub, sub_rect[2]);

    let sub_col = if tile.danger {
        wcag_accent_ink(ctx.theme.crimson, bg_solid, ctx.palette)
    } else if tile.active {
        wcag_accent_ink(ctx.theme.amber, bg_solid, ctx.palette)
    } else if let Some(accent) = tile.accent {
        let pref = match accent {
            QuickAccent::Rose => ctx.theme.amber,
            QuickAccent::Sky => ctx.theme.sky,
        };
        wcag_accent_ink(pref, bg_solid, ctx.palette)
    } else {
        secondary_ink(bg_solid, ctx.palette)
    };

    let _ = canvas.text_clipped_face(
        title_rect,
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let _ = canvas.text_clipped_face(
        sub_rect,
        sub_sz,
        Face::Regular,
        sub_col,
        TextAlign::Left,
        &fit_sub,
    );

    canvas.tag_element(
        tile.id,
        tile.role,
        &format!("{} ({})", tile.title, tile.sub),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the 5-tab thumb-arc bottom navigation bar with a GPU-animated sliding rose-pink pill.
fn draw_bottom_tab_bar(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let tabs: [(&str, &str, &str, &str); 5] = [
        ("tab:0", icon::PLAY, "Stream", "sections.video.title"),
        ("tab:1", icon::MONITOR, "Display", "sections.screen.title"),
        ("tab:2", icon::SPEAKER, "Audio", "sections.audio.title"),
        ("tab:3", icon::WRENCH, "Tools", "category.workspace"),
        ("tab:4", icon::ACTIVITY, "Stats", "sections.stats.title"),
    ];
    let active_idx = ctx.state.active_tab % 5;
    let count = tabs.len();
    let floor_w = if ctx.is_touch() {
        MIN_TOUCH_PX.min(rect[2])
    } else {
        40.0_f32.min(rect[2])
    };
    let tab_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32))
        .max(floor_w)
        .min(rect[2]);
    let visible_tabs = (((rect[2] + GAP) / (tab_w + GAP)).floor() as usize).clamp(1, count);
    let radius = 14.0;
    let active_mid = ctx.theme.accent_hi.lerp(ctx.theme.accent_lo, 0.5);
    let active_fg = contrast_on_accent(active_mid);

    // Draw ONE smoothly sliding rose-pink active pill backed by `state.motion.tab_spring`.
    let max_tab_pos = (visible_tabs - 1) as f32;
    let tab_pos = if ctx.is_gpu {
        ctx.state.motion.tab_spring.current.clamp(0.0, max_tab_pos)
    } else {
        (active_idx as f32).min(max_tab_pos)
    };
    let pill_x = rect[0] + tab_pos * (tab_w + GAP);
    let pill_rect = [pill_x, rect[1], tab_w, rect[3]];
    if ctx.is_gpu {
        canvas.focus_glow(pill_rect, radius, 10.0, ctx.theme.accent_hi.with_alpha(124));
    }
    canvas.grad_h(pill_rect, radius, ctx.theme.accent_hi, ctx.theme.accent_lo);
    if ctx.theme.specular_alpha > 0 {
        let inset = radius.min(tab_w * 0.25);
        canvas.hairline_h(
            pill_x + inset,
            rect[1] + 1.0,
            (tab_w - inset * 2.0).max(0.0),
            Color::rgba(255, 255, 255, 72),
        );
    }

    for (idx, &(id, glyph, en_short, i18n_key)) in tabs.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (tab_w + GAP);
        if x + tab_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        let tab_rect = [x, rect[1], tab_w, rect[3]];
        let active = idx == active_idx;
        let focused = ctx.focused_id == Some(id);
        let hover_t = ctx.hover(id);

        let (bg_solid, fg) = if active {
            if focused {
                canvas.outline(tab_rect, radius, 2.0, Color::WHITE);
            }
            (active_mid, active_fg)
        } else {
            let fill = if focused {
                ctx.theme.card_top
            } else if hover_t > 0.02 {
                ctx.theme
                    .card_top
                    .with_alpha((hover_t * 140.0).round().clamp(0.0, 255.0) as u8)
            } else {
                Color::TRANSPARENT
            };
            let bg = fill.blend_over(parent_bg);
            if focused {
                if ctx.is_gpu {
                    canvas.focus_glow(
                        tab_rect,
                        radius,
                        7.0,
                        ctx.palette.focus_halo.with_alpha(120),
                    );
                }
                canvas.rounded_rect(tab_rect, radius, fill);
                canvas.outline(tab_rect, radius, 2.0, ctx.palette.focus_halo);
            } else if hover_t > 0.02 {
                canvas.rounded_rect(tab_rect, radius, fill);
                ctx.emit_hover_glow(canvas, tab_rect, radius, hover_t * 0.65);
            }
            let prox = (1.0 - (tab_pos - idx as f32).abs()).clamp(0.0, 1.0);
            let idle_fg = secondary_ink(bg, ctx.palette);
            let fg_col = if ctx.is_gpu && prox > 0.05 {
                ui_kit::lerp_color(idle_fg, active_fg, prox)
            } else {
                idle_fg
            };
            (bg, fg_col)
        };

        let icon_rect = [x, rect[1] + 5.0, tab_w, 20.0];
        canvas.icon(icon_rect, 17.5, glyph, fg);

        let label = terse_tab_label(ctx.translator, en_short, i18n_key);
        let lbl_rect = [
            x + 4.0,
            rect[1] + rect[3] - 18.0,
            (tab_w - 8.0).max(8.0),
            14.0,
        ];
        let face = if active { Face::Bold } else { Face::Regular };
        let fit_lbl = canvas.fit_text_face(face, 10.5, &label, lbl_rect[2]);
        let _ = canvas.text_clipped_face(lbl_rect, 10.5, face, fg, TextAlign::Center, &fit_lbl);

        canvas.tag_element(
            id,
            ElementRole::Tab,
            &label,
            tab_rect,
            focused,
            true,
            Some(fg),
            Some(bg_solid),
        );
    }
}

/// Computes balanced `(cols, rows)` for a horizontal chip grid of `count` items inside `inner_w`.
fn chip_grid_layout(inner_w: f32, count: usize, min_chip_w: f32) -> (usize, usize) {
    if count == 0 {
        return (0, 0);
    }
    let max_per_row = (((inner_w + TIGHT_GAP) / (min_chip_w + TIGHT_GAP)).floor() as usize)
        .max(1)
        .min(count);
    let cols = if max_per_row >= count {
        count
    } else {
        count.div_ceil(2).min(max_per_row).max(1)
    };
    let rows = count.div_ceil(cols);
    (cols, rows)
}

/// Returns the full natural height of the Tab 0 Codec & Encoding card for `card_w`.
fn stream_codec_card_height(ctx: &DrawCtx<'_>, card_w: f32) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let head_h = 18.0;
    let head_gap = 7.0;
    let inner_w = (card_w - pad * 2.0).max(MIN_TOUCH_PX);
    let cond = conditional_ctx(ctx.state);
    let encoders = ctx.state.allowed_encoders();
    let active_enc = active_encoder_value(ctx.state, &cond);
    let is_jpeg = active_enc.eq_ignore_ascii_case("jpeg");
    let lbl_h = 14.0;
    let sec_gap = 8.0;

    let mut sections: Vec<f32> = Vec::new();
    if ctx.renderable.enable_dual_mode {
        sections.push(lbl_h + ctl_h);
    }
    if !encoders.is_empty() {
        let min_chip_w = if ctx.is_touch() { 54.0 } else { 52.0 };
        let (_, enc_rows) = chip_grid_layout(inner_w, encoders.len(), min_chip_w);
        let enc_h = (enc_rows as f32) * ctl_h + (enc_rows.saturating_sub(1) as f32) * TIGHT_GAP;
        sections.push(lbl_h + enc_h);
    }
    if ctx.renderable.enable_rate_control
        && !is_jpeg
        && !ctx.state.allowed_rate_controls().is_empty()
    {
        sections.push(lbl_h + ctl_h);
    }
    let vis_toggles = [
        "video_fullcolor",
        "video_10bit",
        "use_paint_over_quality",
        "video_streaming_mode",
    ]
    .into_iter()
    .filter(|&key| ctx.state.is_setting_visible(key))
    .count();
    if vis_toggles > 0 {
        let cols = if vis_toggles <= 2 { vis_toggles } else { 2 };
        let rows = vis_toggles.div_ceil(cols);
        let tog_h = (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
        sections.push(tog_h);
    }

    let body_h: f32 =
        sections.iter().sum::<f32>() + (sections.len().saturating_sub(1) as f32) * sec_gap;
    pad * 2.0 + head_h + head_gap + body_h.max(ctl_h)
}

/// Collects the enabled stream channel toggles for Tab 0 (`Stream`), respecting
/// `r.is_secondary_display` and capability gates.
fn collect_stream_channel_toggles(
    ctx: &DrawCtx<'_>,
    cond: &ConditionalContext,
) -> Vec<(&'static str, &'static str, &'static str, bool)> {
    let r = ctx.renderable;
    let mut streams: Vec<(&'static str, &'static str, &'static str, bool)> = Vec::new();
    if r.video_toggle {
        streams.push((
            "stream:video",
            icon::VIDEO,
            "Video",
            setting_bool(ctx.state, cond, "video_enabled", true),
        ));
    }
    if !r.is_secondary_display {
        if r.audio_toggle {
            streams.push((
                "stream:audio",
                icon::SPEAKER,
                "Audio",
                setting_bool(ctx.state, cond, "audio_enabled", true),
            ));
        }
        if r.microphone_toggle {
            streams.push((
                "stream:microphone",
                icon::MIC,
                "Mic",
                setting_bool(ctx.state, cond, "microphone_enabled", false),
            ));
        }
        if r.webcam_toggle {
            streams.push((
                "stream:webcam",
                icon::CAMERA,
                "Cam",
                setting_bool(ctx.state, cond, "webcam_enabled", false),
            ));
        }
        if r.gamepad_toggle {
            streams.push((
                "stream:gamepad",
                icon::GAMEPAD,
                "Pad",
                setting_bool(ctx.state, cond, "gamepad_enabled", true),
            ));
        }
    }
    streams
}

/// Returns whether the secondary rate/quality scrubber (JPEG, CRF, or CBR bitrate) is visible.
fn is_secondary_stream_scrubber_visible(ctx: &DrawCtx<'_>, cond: &ConditionalContext) -> bool {
    let active_enc = active_encoder_value(ctx.state, cond);
    if active_enc.eq_ignore_ascii_case("jpeg") {
        return ctx.state.is_setting_visible("jpeg_quality");
    }
    let rc_mode = ctx
        .state
        .settings
        .resolve("rate_control_mode", cond)
        .value
        .as_str()
        .unwrap_or("cbr")
        .to_ascii_lowercase();
    if rc_mode == "crf" {
        ctx.state.is_setting_visible("video_crf")
    } else {
        ctx.state.is_setting_visible("video_bitrate")
    }
}

/// Returns whether the paint-over quality scrubber is currently active and visible.
fn is_paint_over_scrubber_visible(ctx: &DrawCtx<'_>, cond: &ConditionalContext) -> bool {
    setting_bool(ctx.state, cond, "use_paint_over_quality", false)
        && ctx.state.is_setting_visible("paint_over_jpeg_quality")
}

/// Returns the full natural height of the Tab 0 Rate & Cadence card for `card_w`.
fn stream_scrubbers_card_height(ctx: &DrawCtx<'_>, card_w: f32) -> f32 {
    let pad = CARD_PAD;
    let head_h = 18.0;
    let head_gap = 8.0;
    let inner_w = (card_w - pad * 2.0).max(MIN_TOUCH_PX);
    let cond = conditional_ctx(ctx.state);
    let ctl_h = ctx.control_h();
    let scrub_h = 56.0;
    let mut parts: Vec<f32> = Vec::new();
    if ctx.state.is_setting_visible("framerate") {
        parts.push(scrub_h);
    }
    if is_secondary_stream_scrubber_visible(ctx, &cond) {
        parts.push(scrub_h);
    }
    if is_paint_over_scrubber_visible(ctx, &cond) {
        parts.push(scrub_h);
    }
    let streams = collect_stream_channel_toggles(ctx, &cond);
    if !streams.is_empty() {
        let min_chip_w = if ctx.is_touch() { MIN_TOUCH_PX } else { 52.0 };
        let (_, rows) = chip_grid_layout(inner_w, streams.len(), min_chip_w);
        let chan_h = (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
        parts.push(15.0 + chan_h);
    }
    let body_h: f32 = parts.iter().sum::<f32>() + (parts.len().saturating_sub(1) as f32) * 9.0;
    pad * 2.0 + head_h + head_gap + body_h.max(scrub_h)
}

/// Estimates the full unclipped natural content height for Tab 0 (`Stream`).
fn estimate_tab_stream_height(ctx: &DrawCtx<'_>, inner_w: f32) -> f32 {
    let mut total = 0.0_f32;
    let preset_count = ctx.state.presets.presets.len().min(4);
    if preset_count > 0 {
        let cols = if inner_w >= 500.0 {
            preset_count
        } else {
            2.min(preset_count)
        };
        let rows = preset_count.div_ceil(cols);
        let preset_h = 48.0;
        let presets_h = CARD_PAD * 2.0
            + 18.0
            + 6.0
            + (rows as f32) * preset_h
            + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
        total += presets_h + ROW_GAP;
    }

    let wide = inner_w >= 620.0;
    if wide {
        let col_w = (inner_w - ROW_GAP) * 0.5;
        let left_h = stream_codec_card_height(ctx, col_w);
        let right_h = stream_scrubbers_card_height(ctx, col_w);
        total += left_h.max(right_h);
    } else {
        let left_h = stream_codec_card_height(ctx, inner_w);
        let right_h = stream_scrubbers_card_height(ctx, inner_w);
        total += left_h + ROW_GAP + right_h;
    }
    total
}

/// Draws Tab 0 (`Stream`) unconditionally inside the scrollable body: Quality Presets, Transport
/// & Direct Encoder / Rate Control / Video Toggles, Draggable Scrubbers, and Stream Channel
/// Toggles, returning the total unclipped height.
fn draw_tab_stream(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let wide = w >= 620.0;
    let mut y = start_y;

    // 1. Quality Presets (`preset:<id>`, file-driven from `state.presets.presets`).
    if !ctx.state.presets.presets.is_empty() {
        let presets: Vec<&QualityPreset> = ctx.state.presets.presets.iter().take(4).collect();
        let cols = if w >= 500.0 {
            presets.len().max(1)
        } else {
            2.min(presets.len().max(1))
        };
        let rows = presets.len().div_ceil(cols);
        let preset_h = 48.0;
        let card_pad = CARD_PAD;
        let head_h = 18.0;
        let card_h = card_pad * 2.0
            + head_h
            + 6.0
            + (rows as f32) * preset_h
            + ((rows.saturating_sub(1)) as f32) * TIGHT_GAP;

        let card_rect = [x, y, w, card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let inner_x = card_rect[0] + card_pad;
        let inner_w = (card_rect[2] - card_pad * 2.0).max(MIN_TOUCH_PX);

        let active_name = ctx
            .state
            .active_preset_id
            .as_deref()
            .and_then(|id| ctx.state.presets.find(id))
            .map_or("Custom", |p| p.label.as_str());
        let pill_w = 88.0_f32.min(inner_w * 0.36);
        let kicker_rect = [
            inner_x,
            card_rect[1] + card_pad,
            (inner_w - pill_w - 8.0).max(20.0),
            head_h,
        ];
        let kicker_fg = best_ink(card_bg, ctx.palette);
        let fit_head = canvas.fit_text_face(Face::Bold, 12.0, "Quality Presets", kicker_rect[2]);
        let _ = canvas.text_clipped_face(
            kicker_rect,
            12.0,
            Face::Bold,
            kicker_fg,
            TextAlign::Left,
            &fit_head,
        );

        let badge_bg = ctx.theme.amber_soft.blend_over(card_bg);
        let badge_fg = wcag_accent_ink(ctx.theme.amber, badge_bg, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [
                inner_x + inner_w - pill_w,
                card_rect[1] + card_pad,
                pill_w,
                head_h,
            ],
            active_name,
            badge_fg,
            badge_bg,
            ctx.theme.amber.with_alpha(120),
        );

        let grid_y0 = card_rect[1] + card_pad + head_h + 6.0;
        for row_idx in 0..rows {
            let start = row_idx * cols;
            let end = (start + cols).min(presets.len());
            let slice = &presets[start..end];
            if slice.is_empty() {
                continue;
            }
            let slice_len = slice.len();
            let item_w = ((inner_w - TIGHT_GAP * ((slice_len - 1) as f32)) / (slice_len as f32))
                .max(MIN_TOUCH_PX.min(inner_w));
            let py = grid_y0 + (row_idx as f32) * (preset_h + TIGHT_GAP);
            for (c_idx, preset) in slice.iter().enumerate() {
                let px = inner_x + (c_idx as f32) * (item_w + TIGHT_GAP);
                if px + item_w > inner_x + inner_w + 0.5 {
                    break;
                }
                draw_preset_card(canvas, ctx, card_bg, preset, [px, py, item_w, preset_h]);
            }
        }

        y += card_h + ROW_GAP;
    }

    if wide {
        let col_w = (w - ROW_GAP) * 0.5;
        let left_nat = stream_codec_card_height(ctx, col_w);
        let right_nat = stream_scrubbers_card_height(ctx, col_w);
        // Equalize side-by-side heights only when their natural heights are already close, so
        // neither card stretches into a dark empty void on `#display2` or dual-mode sessions.
        let (left_h, right_h) = if (left_nat - right_nat).abs() <= 28.0 {
            let aligned = left_nat.max(right_nat);
            (aligned, aligned)
        } else {
            (left_nat, right_nat)
        };
        let left_rect = [x, y, col_w, left_h];
        let right_rect = [x + col_w + ROW_GAP, y, col_w, right_h];
        draw_stream_codec_card(canvas, ctx, parent_bg, left_rect);
        draw_stream_scrubbers_card(canvas, ctx, parent_bg, right_rect);
        (y - start_y) + left_h.max(right_h)
    } else {
        let codec_h = stream_codec_card_height(ctx, w);
        draw_stream_codec_card(canvas, ctx, parent_bg, [x, y, w, codec_h]);
        y += codec_h + ROW_GAP;

        let scrub_h = stream_scrubbers_card_height(ctx, w);
        draw_stream_scrubbers_card(canvas, ctx, parent_bg, [x, y, w, scrub_h]);
        (y - start_y) + scrub_h
    }
}

/// Draws a single file-driven preset profile card (`preset:<id>`).
fn draw_preset_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = ctx.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = ctx.focused_id == Some(id.as_str());
    let hover_t = ctx.hover(&id);
    let radius = 12.0;

    let (fill_l, fill_r) = if active {
        (
            ctx.apply_hover_fill(
                ctx.palette.accent_soft.blend_over(ctx.theme.card_top),
                hover_t,
            ),
            ctx.apply_hover_fill(ctx.theme.amber_soft.blend_over(ctx.theme.card_bot), hover_t),
        )
    } else {
        let f = ctx.apply_hover_fill(ctx.palette.surface_2, hover_t);
        (f, f)
    };
    let bg_solid = fill_l.lerp(fill_r, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if ctx.is_gpu {
        if focused || active {
            let glow = if focused {
                ctx.palette.focus_halo.with_alpha(130)
            } else {
                ctx.theme.accent_hi.with_alpha(80)
            };
            canvas.focus_glow(rect, radius, 7.0, glow);
        } else {
            ctx.emit_hover_glow(canvas, rect, radius, hover_t);
        }
    }

    if active {
        canvas.grad_h(rect, radius, fill_l, fill_r);
    } else {
        canvas.rounded_rect(rect, radius, fill_l);
    }
    let border = if focused {
        ctx.palette.focus_halo
    } else if active {
        ctx.palette.accent
    } else if hover_t > 0.1 {
        ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.5)
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(
        rect,
        radius,
        if focused || active { 1.5 } else { 1.0 },
        border,
    );

    let pad_x = 9.0;
    let tw = (rect[2] - pad_x * 2.0).max(16.0);
    let title_rect = [rect[0] + pad_x, rect[1] + 7.0, tw, 16.0];
    let spec_rect = [rect[0] + pad_x, rect[1] + rect[3] - 19.0, tw, 13.0];

    let spec = preset_spec_summary(preset, rect[2] < 185.0);
    let fit_title = canvas.fit_text_face(Face::Bold, 11.5, &preset.label, title_rect[2]);
    let fit_spec = canvas.fit_text_face(Face::Mono, 9.5, &spec, spec_rect[2]);
    let sub_fg = secondary_ink(bg_solid, ctx.palette);

    let _ = canvas.text_clipped_face(
        title_rect,
        11.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let _ = canvas.text_clipped_face(
        spec_rect,
        9.5,
        Face::Mono,
        sub_fg,
        TextAlign::Left,
        &fit_spec,
    );

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &format!("{} ({spec})", preset.label),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the Tab 0 Transport & Codec card unconditionally: dual-mode transport buttons (ONLY
/// when `r.enable_dual_mode`), dynamic direct-select `set:encoder:*` chips from
/// `state.allowed_encoders()`, rate control (`set:rate_control_mode:*`), and conditional toggles.
fn draw_stream_codec_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, rect, 16.0);
    let pad = CARD_PAD;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = rect[1] + pad;
    let ctl_h = ctx.control_h();
    let cond = conditional_ctx(ctx.state);
    let sub_fg = secondary_ink(card_bg, ctx.palette);

    let encoders = ctx.state.allowed_encoders();
    let active_enc = active_encoder_value(ctx.state, &cond);
    let active_enc_label = encoder_short_label(&active_enc);

    let head_h = 18.0;
    let fg = best_ink(card_bg, ctx.palette);
    let pill_w = 72.0_f32.min(w * 0.32);
    let title_box = [x, y, (w - pill_w - 8.0).max(20.0), head_h];
    let head_title = if ctx.renderable.enable_dual_mode {
        "Transport & Codec"
    } else {
        "Codec & Encoding"
    };
    let fit_title = canvas.fit_text_face(Face::Bold, 12.0, head_title, title_box[2]);
    let _ = canvas.text_clipped_face(title_box, 12.0, Face::Bold, fg, TextAlign::Left, &fit_title);

    let sky_bg = ctx.theme.sky_soft.blend_over(card_bg);
    let sky_fg = wcag_accent_ink(ctx.theme.sky, sky_bg, ctx.palette);
    ui_kit::badge_pill(
        canvas,
        [x + w - pill_w, y, pill_w, head_h],
        active_enc_label,
        sky_fg,
        sky_bg,
        ctx.theme.sky.with_alpha(120),
    );
    y += head_h + 7.0;

    let lbl_h = 14.0;
    let sec_gap = 8.0;

    // 1. Streaming Transport buttons ONLY when `r.enable_dual_mode` is true.
    if ctx.renderable.enable_dual_mode {
        let lbl = canvas.fit_text_face(Face::Regular, 10.0, "Streaming Transport", w);
        let _ = canvas.text_clipped_face(
            [x, y, w, 13.0],
            10.0,
            Face::Regular,
            sub_fg,
            TextAlign::Left,
            &lbl,
        );
        y += lbl_h;

        let half = (w - TIGHT_GAP) * 0.5;
        let is_ws = ctx.state.snapshot.transport == TransportKind::WebSockets;
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id: "set:transport:websockets",
                role: ElementRole::Chip,
                icon: None,
                label: "WebSockets",
                rect: [x, y, half, ctl_h],
                active: is_ws,
                gradient_active: is_ws,
                danger: false,
                focused: ctx.focused_id == Some("set:transport:websockets"),
            },
        );
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id: "set:transport:webrtc",
                role: ElementRole::Chip,
                icon: None,
                label: "WebRTC",
                rect: [x + half + TIGHT_GAP, y, half, ctl_h],
                active: !is_ws,
                gradient_active: !is_ws,
                danger: false,
                focused: ctx.focused_id == Some("set:transport:webrtc"),
            },
        );
        y += ctl_h + sec_gap;
    }

    // 2. Direct-select Video Encoder chips from `state.allowed_encoders()`.
    if !encoders.is_empty() {
        let lbl = canvas.fit_text_face(Face::Regular, 10.0, "Video Encoder", w);
        let _ = canvas.text_clipped_face(
            [x, y, w, 13.0],
            10.0,
            Face::Regular,
            sub_fg,
            TextAlign::Left,
            &lbl,
        );
        y += lbl_h;
        let used_h =
            draw_encoder_chip_rows(canvas, ctx, card_bg, &encoders, &active_enc, x, y, w, ctl_h);
        y += used_h + sec_gap;
    }

    // 3. Rate Control direct buttons (`set:rate_control_mode:cbr`, `set:rate_control_mode:crf`).
    let is_jpeg = active_enc.eq_ignore_ascii_case("jpeg");
    if ctx.renderable.enable_rate_control && !is_jpeg {
        let modes = ctx.state.allowed_rate_controls();
        if !modes.is_empty() {
            let cur_rc = ctx
                .state
                .settings
                .resolve("rate_control_mode", &cond)
                .value
                .as_str()
                .unwrap_or("cbr")
                .to_ascii_lowercase();
            let lbl = canvas.fit_text_face(Face::Regular, 10.0, "Rate Control", w);
            let _ = canvas.text_clipped_face(
                [x, y, w, 13.0],
                10.0,
                Face::Regular,
                sub_fg,
                TextAlign::Left,
                &lbl,
            );
            y += lbl_h;

            let count = modes.len();
            let item_w =
                ((w - TIGHT_GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_TOUCH_PX.min(w));
            for (idx, mode) in modes.iter().enumerate() {
                let mx = x + (idx as f32) * (item_w + TIGHT_GAP);
                if mx + item_w > x + w + 0.5 {
                    break;
                }
                let lower = mode.to_ascii_lowercase();
                let id = format!("set:rate_control_mode:{lower}");
                let label = match lower.as_str() {
                    "cbr" => "CBR Bitrate",
                    "crf" => "CRF Quality",
                    "vbr" => "VBR",
                    _ => mode.as_str(),
                };
                let active = cur_rc == lower;
                draw_ceramic_button(
                    canvas,
                    ctx,
                    card_bg,
                    CeramicBtn {
                        id: &id,
                        role: ElementRole::Chip,
                        icon: None,
                        label,
                        rect: [mx, y, item_w, ctl_h],
                        active,
                        gradient_active: active,
                        danger: false,
                        focused: ctx.focused_id == Some(id.as_str()),
                    },
                );
            }
            y += ctl_h + sec_gap;
        }
    }

    // 4. Conditional Video Toggles gated on `state.is_setting_visible(...)`.
    let candidates: [(&str, &str, &str); 4] = [
        ("control:video.chroma_444", "video_fullcolor", "4:4:4"),
        ("control:video.ten_bit", "video_10bit", "10-Bit"),
        (
            "control:video.paint_over",
            "use_paint_over_quality",
            "Paint-Over",
        ),
        (
            "control:video.streaming_mode",
            "video_streaming_mode",
            "Stream Mode",
        ),
    ];
    let visible: Vec<(&str, &str, &str)> = candidates
        .into_iter()
        .filter(|&(_, key, _)| ctx.state.is_setting_visible(key))
        .collect();
    if !visible.is_empty() {
        let cols: usize = if visible.len() <= 2 { visible.len() } else { 2 };
        let rows = visible.len().div_ceil(cols.max(1));
        for row_idx in 0..rows {
            let ry = y + (row_idx as f32) * (ctl_h + TIGHT_GAP);
            let start = row_idx * cols;
            let end = (start + cols).min(visible.len());
            let slice = &visible[start..end];
            if slice.is_empty() {
                continue;
            }
            let slice_len = slice.len();
            let tile_w = ((w - TIGHT_GAP * ((slice_len - 1) as f32)) / (slice_len as f32))
                .max(MIN_TOUCH_PX.min(w));
            for (c_idx, &(id, key, label)) in slice.iter().enumerate() {
                let tx = x + (c_idx as f32) * (tile_w + TIGHT_GAP);
                if tx + tile_w > x + w + 0.5 {
                    break;
                }
                let on = setting_bool(ctx.state, &cond, key, false);
                draw_compact_toggle_chip(
                    canvas,
                    ctx,
                    card_bg,
                    ToggleChipSpec {
                        id,
                        motion_key: key,
                        label,
                        on,
                        rect: [tx, ry, tile_w, ctl_h],
                        focused: ctx.focused_id == Some(id),
                    },
                );
            }
        }
    }
}

/// Draws dynamic direct-select `set:encoder:<enc>` chips in clean balanced rows and returns total
/// consumed height.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirrors encoder grid geometry without bundling a one-off struct"
)]
fn draw_encoder_chip_rows(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    encoders: &[String],
    active_enc: &str,
    x: f32,
    y: f32,
    w: f32,
    ctl_h: f32,
) -> f32 {
    if encoders.is_empty() {
        return 0.0;
    }
    let min_chip_w = if ctx.is_touch() { 54.0 } else { 52.0 };
    let (cols, rows) = chip_grid_layout(w, encoders.len(), min_chip_w);

    for row_idx in 0..rows {
        let ry = y + (row_idx as f32) * (ctl_h + TIGHT_GAP);
        let start = row_idx * cols;
        let end = (start + cols).min(encoders.len());
        let slice = &encoders[start..end];
        if slice.is_empty() {
            continue;
        }
        let slice_len = slice.len();
        let pill_w = ((w - TIGHT_GAP * ((slice_len - 1) as f32)) / (slice_len as f32))
            .max(MIN_TOUCH_PX.min(w));
        for (c_idx, enc) in slice.iter().enumerate() {
            let px = x + (c_idx as f32) * (pill_w + TIGHT_GAP);
            if px + pill_w > x + w + 0.5 {
                break;
            }
            let id = format!("set:encoder:{enc}");
            let label = encoder_short_label(enc);
            let active = encoder_matches(active_enc, enc);
            draw_ceramic_button(
                canvas,
                ctx,
                parent_bg,
                CeramicBtn {
                    id: &id,
                    role: ElementRole::Chip,
                    icon: None,
                    label,
                    rect: [px, ry, pill_w, ctl_h],
                    active,
                    gradient_active: active,
                    danger: false,
                    focused: ctx.focused_id == Some(id.as_str()),
                },
            );
        }
    }

    (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP
}

/// Draws the right/lower Tab 0 card unconditionally: draggable `ElementRole::Slider` scrubbers
/// wired to [`widgets::slider_fraction_for_setting`] plus real gated stream channel toggles.
fn draw_stream_scrubbers_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, rect, 16.0);
    let pad = CARD_PAD;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    let head_h = 18.0;
    let fg = best_ink(card_bg, ctx.palette);
    let pill_w = 80.0_f32.min(w * 0.36);
    let title_box = [x, y, (w - pill_w - 8.0).max(20.0), head_h];
    let fit_title = canvas.fit_text_face(Face::Bold, 12.0, "Rate & Cadence", title_box[2]);
    let _ = canvas.text_clipped_face(title_box, 12.0, Face::Bold, fg, TextAlign::Left, &fit_title);

    let hint_bg = ctx.palette.surface_3.blend_over(card_bg);
    ui_kit::badge_pill(
        canvas,
        [x + w - pill_w, y, pill_w, head_h],
        "Drag / Tap",
        secondary_ink(hint_bg, ctx.palette),
        hint_bg,
        ctx.palette.border_subtle,
    );
    y += head_h + 8.0;

    let cond = conditional_ctx(ctx.state);
    let fps_val = setting_f64(ctx.state, &cond, "framerate", 60.0);
    let fps_frac = widgets::slider_fraction_for_setting("framerate", ctx.state);

    let active_enc = active_encoder_value(ctx.state, &cond);
    let is_jpeg = active_enc.eq_ignore_ascii_case("jpeg");
    let rc_mode = ctx
        .state
        .settings
        .resolve("rate_control_mode", &cond)
        .value
        .as_str()
        .unwrap_or("cbr")
        .to_ascii_lowercase();

    let (sec_id, sec_label, sec_readout, sec_frac, sec_stops, sec_visible): (
        &str,
        &str,
        String,
        f32,
        &[&str],
        bool,
    ) = if is_jpeg {
        let jq = setting_f64(ctx.state, &cond, "jpeg_quality", 40.0);
        (
            "control:video.jpeg_quality",
            "JPEG Quality",
            format!("{jq:.0}%"),
            widgets::slider_fraction_for_setting("jpeg_quality", ctx.state),
            &["10", "50", "80", "100"],
            ctx.state.is_setting_visible("jpeg_quality"),
        )
    } else if rc_mode == "crf" {
        let crf = setting_f64(ctx.state, &cond, "video_crf", 25.0);
        (
            "control:video.crf",
            "Constant Quality (CRF)",
            format!("CRF {crf:.0}"),
            widgets::slider_fraction_for_setting("video_crf", ctx.state),
            &["50", "35", "20", "5"],
            ctx.state.is_setting_visible("video_crf"),
        )
    } else {
        let kbps = setting_f64(ctx.state, &cond, "video_bitrate", 8_000.0);
        let readout = if kbps >= 1_000.0 {
            format!("{:.1} Mbps", kbps / 1_000.0)
        } else {
            format!("{kbps:.0} kbps")
        };
        (
            "control:video.bitrate",
            "Video Bitrate (CBR)",
            readout,
            widgets::slider_fraction_for_setting("video_bitrate", ctx.state),
            &["100k", "8M", "40M", "1G"],
            ctx.state.is_setting_visible("video_bitrate"),
        )
    };

    let fps_visible = ctx.state.is_setting_visible("framerate");
    let po_visible = is_paint_over_scrubber_visible(ctx, &cond);
    let streams = collect_stream_channel_toggles(ctx, &cond);
    let ctl_h = ctx.control_h();
    let min_chan_w = if ctx.is_touch() { MIN_TOUCH_PX } else { 52.0 };
    let (chan_cols, chan_rows) = chip_grid_layout(w, streams.len(), min_chan_w);
    let stream_block_h = if streams.is_empty() {
        0.0
    } else {
        15.0 + (chan_rows as f32) * ctl_h + (chan_rows.saturating_sub(1) as f32) * TIGHT_GAP
    };

    // Distribute slight vertical slack when equalized beside a slightly taller sibling card, while
    // never compressing scrubbers below 56px.
    let num_scrubs = usize::from(fps_visible) + usize::from(sec_visible) + usize::from(po_visible);
    let scrub_gap = 9.0;
    let avail_body = (bottom - y).max(0.0);
    let scrub_h = if num_scrubs > 0 {
        let reserved = stream_block_h
            + if stream_block_h > 0.0 { scrub_gap } else { 0.0 }
            + (num_scrubs.saturating_sub(1) as f32) * scrub_gap;
        let per = (avail_body - reserved) / (num_scrubs as f32);
        per.clamp(56.0, 64.0)
    } else {
        56.0
    };

    if fps_visible {
        draw_scrubber_control(
            canvas,
            ctx,
            card_bg,
            ScrubberSpec {
                id: "control:video.framerate",
                label: "Framerate",
                readout: &format!("{fps_val:.0} fps"),
                frac: fps_frac,
                stops: &["8", "60", "120", "240"],
                rect: [x, y, w, scrub_h],
            },
        );
        y += scrub_h + scrub_gap;
    }

    if sec_visible {
        draw_scrubber_control(
            canvas,
            ctx,
            card_bg,
            ScrubberSpec {
                id: sec_id,
                label: sec_label,
                readout: &sec_readout,
                frac: sec_frac,
                stops: sec_stops,
                rect: [x, y, w, scrub_h],
            },
        );
        y += scrub_h + scrub_gap;
    }

    if po_visible {
        let pq = setting_f64(ctx.state, &cond, "paint_over_jpeg_quality", 90.0);
        let pq_frac = widgets::slider_fraction_for_setting("paint_over_jpeg_quality", ctx.state);
        draw_scrubber_control(
            canvas,
            ctx,
            card_bg,
            ScrubberSpec {
                id: "control:video.paint_over_jpeg_quality",
                label: "Paint-Over Quality",
                readout: &format!("{pq:.0}%"),
                frac: pq_frac,
                stops: &["10", "50", "80", "100"],
                rect: [x, y, w, scrub_h],
            },
        );
        y += scrub_h + scrub_gap;
    }

    // Real stream channel toggles gated on `r.*_toggle` and `!r.is_secondary_display`.
    if !streams.is_empty() {
        ui_kit::section_kicker(
            canvas,
            [x, y, w, 13.0],
            "STREAM CHANNELS",
            None,
            secondary_ink(card_bg, ctx.palette),
        );
        y += 15.0;
        let pill_gap = TIGHT_GAP;
        for row_idx in 0..chan_rows {
            let ry = y + (row_idx as f32) * (ctl_h + pill_gap);
            let start = row_idx * chan_cols;
            let end = (start + chan_cols).min(streams.len());
            let slice = &streams[start..end];
            if slice.is_empty() {
                continue;
            }
            let count = slice.len();
            let item_w = ((w - pill_gap * ((count - 1) as f32)) / (count as f32))
                .max(MIN_TOUCH_PX.min(w))
                .min(w);
            for (c_idx, &(id, glyph, lbl, active)) in slice.iter().enumerate() {
                let sx = x + (c_idx as f32) * (item_w + pill_gap);
                if sx + item_w > x + w + 0.5 {
                    break;
                }
                draw_ceramic_button(
                    canvas,
                    ctx,
                    card_bg,
                    CeramicBtn {
                        id,
                        role: ElementRole::Toggle,
                        icon: if item_w >= 68.0 { Some(glyph) } else { None },
                        label: lbl,
                        rect: [sx, ry, item_w, ctl_h],
                        active,
                        gradient_active: false,
                        danger: false,
                        focused: ctx.focused_id == Some(id),
                    },
                );
            }
        }
    }
}

/// Parameters for a labeled [`ui_kit::scrubber_bar`] control row.
struct ScrubberSpec<'a> {
    id: &'a str,
    label: &'a str,
    readout: &'a str,
    frac: f32,
    stops: &'a [&'a str],
    rect: [f32; 4],
}

/// Renders one interactive draggable gesture scrubber (`ElementRole::Slider`).
fn draw_scrubber_control(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    spec: ScrubberSpec<'_>,
) {
    let focused = ctx.focused_id == Some(spec.id);
    let hover_t = ctx.hover(spec.id);
    let fg = best_ink(parent_bg, ctx.palette);
    let amber_ink = wcag_accent_ink(ctx.theme.amber, parent_bg, ctx.palette);

    if focused {
        if ctx.is_gpu {
            canvas.focus_glow(spec.rect, 10.0, 7.0, ctx.palette.focus_halo.with_alpha(120));
        }
        canvas.outline(spec.rect, 10.0, 2.0, ctx.palette.focus_halo);
    } else if hover_t > 0.05 {
        ctx.emit_hover_glow(canvas, spec.rect, 10.0, hover_t * 0.6);
    }

    let pad_x = 4.0;
    let inner_x = spec.rect[0] + pad_x;
    let inner_w = (spec.rect[2] - pad_x * 2.0).max(20.0);
    let val_w = 82.0_f32.min(inner_w * 0.45);

    let lbl_rect = [
        inner_x,
        spec.rect[1] + 2.0,
        (inner_w - val_w - 6.0).max(16.0),
        16.0,
    ];
    let val_rect = [inner_x + inner_w - val_w, spec.rect[1] + 2.0, val_w, 16.0];

    let fit_lbl = canvas.fit_text_face(Face::Bold, 11.5, spec.label, lbl_rect[2]);
    let fit_val = canvas.fit_text_face(Face::MonoBold, 11.5, spec.readout, val_rect[2]);
    let _ = canvas.text_clipped_face(lbl_rect, 11.5, Face::Bold, fg, TextAlign::Left, &fit_lbl);
    let _ = canvas.text_clipped_face(
        val_rect,
        11.5,
        Face::MonoBold,
        amber_ink,
        TextAlign::Right,
        &fit_val,
    );

    let bar_y = spec.rect[1] + 20.0;
    let bar_h = (spec.rect[1] + spec.rect[3] - bar_y - 2.0).max(26.0);
    let stop_fg = secondary_ink(parent_bg, ctx.palette);
    ui_kit::scrubber_bar(
        canvas,
        [inner_x, bar_y, inner_w, bar_h],
        spec.frac,
        ctx.theme.accent_hi,
        ctx.theme.amber,
        ctx.theme.trough,
        spec.stops,
        stop_fg,
    );

    canvas.tag_element(
        spec.id,
        ElementRole::Slider,
        &format!("{}: {}", spec.label, spec.readout),
        spec.rect,
        focused,
        true,
        Some(fg),
        Some(parent_bg),
    );
}

/// Collects the visible display and pointer boolean switches for Tab 1 (`Display`).
fn collect_display_switches(ctx: &DrawCtx<'_>) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut switches: Vec<(&'static str, &'static str, &'static str)> = Vec::new();
    for &(id, key, label, desktop_only) in &[
        (
            "control:display.hidpi",
            "use_css_scaling",
            "HiDPI Scaling",
            false,
        ),
        (
            "control:display.anti_aliasing",
            "anti_aliasing",
            "Anti-Aliasing",
            false,
        ),
        (
            "control:input.browser_cursors",
            "use_browser_cursors",
            "Browser Cursors",
            false,
        ),
        (
            "control:input.raw_pointer_motion",
            "raw_pointer_motion",
            "Raw Pointer",
            true,
        ),
        (
            "control:display.force_aligned_resolution",
            "force_aligned_resolution",
            "Force Aligned",
            false,
        ),
        (
            "control:display.scale_locally",
            "scaleLocallyManual",
            "Scale Locally",
            false,
        ),
        (
            "control:display.hide_on_blur",
            "hide_on_blur",
            "Hide on Blur",
            true,
        ),
    ] {
        if desktop_only && ctx.is_touch() {
            continue;
        }
        if ctx.state.is_setting_visible(key) {
            switches.push((id, key, label));
        }
    }
    if ctx.renderable.trackpad {
        switches.push((
            "control:input.trackpad_mode",
            "input.trackpad_mode",
            "Trackpad Mode",
        ));
        switches.push((
            "control:input.touch_scroll",
            "input.touch_scroll",
            "Touch Scroll",
        ));
    }
    if ctx.renderable.keyboard_button {
        switches.push((
            "control:input.keyboard_button",
            "input.keyboard_button",
            "On-Screen Keyboard",
        ));
    }
    switches
}

/// Estimates the full unclipped natural content height for Tab 1 (`Display`).
fn estimate_tab_display_height(ctx: &DrawCtx<'_>, inner_w: f32) -> f32 {
    let pad = CARD_PAD;
    let ctl_h = ctx.control_h();
    let r = ctx.renderable;
    let mut blocks: Vec<f32> = Vec::new();

    if !r.is_secondary_display && r.second_screen {
        blocks.push(pad * 2.0 + 18.0 + ctl_h);
    }
    let show_dpi = ctx.state.is_setting_visible("scaling_dpi");
    let show_res = ctx.state.is_setting_visible("manual_resolution");
    if show_dpi || show_res {
        let dd_count = usize::from(show_dpi) + usize::from(show_res);
        let stacked = dd_count > 1 && (inner_w - pad * 2.0) < 240.0;
        let dd_h = if stacked {
            ctl_h * 2.0 + TIGHT_GAP
        } else {
            ctl_h
        };
        blocks.push(pad * 2.0 + 20.0 + dd_h);
    }
    if ctx.state.show_grab_shortcut_selector() {
        let iw = (inner_w - pad * 2.0).max(MIN_TOUCH_PX);
        let cols: usize = if iw >= 460.0 {
            4
        } else if iw >= 220.0 {
            2
        } else {
            1
        };
        let rows = GRAB_SHORTCUT_PRESETS.len().div_ceil(cols);
        let grid_h = (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
        blocks.push(pad * 2.0 + 20.0 + grid_h);
    }
    let switches = collect_display_switches(ctx);
    if !switches.is_empty() {
        let cols: usize = if inner_w >= 540.0 { 2 } else { 1 };
        let rows = switches.len().div_ceil(cols);
        blocks.push((rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * ROW_GAP);
    }

    blocks.iter().sum::<f32>() + (blocks.len().saturating_sub(1) as f32) * ROW_GAP
}

/// Draws Tab 1 (`Display`) unconditionally inside the scrollable body: prominent Multi-Monitor
/// card (when `!is_secondary_display && second_screen`), real DPI & Resolution dropdown triggers,
/// and animated Display & Pointer switches gated on `state.is_setting_visible(...)`.
fn draw_tab_display(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = start_y;
    let pad = CARD_PAD;
    let ctl_h = ctx.control_h();
    let cond = conditional_ctx(ctx.state);
    let r = ctx.renderable;
    let mut drawn_any = false;

    // 1. Prominent Multi-Monitor Card when `!r.is_secondary_display && r.second_screen`.
    if !r.is_secondary_display && r.second_screen {
        let card_h = pad * 2.0 + 18.0 + ctl_h;
        let card_rect = [x, y, w, card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
        let mut cy = card_rect[1] + pad;

        ui_kit::section_kicker(
            canvas,
            [ix, cy, iw, 14.0],
            "MULTI-MONITOR",
            Some((
                "SECONDARY DISPLAY",
                wcag_accent_ink(ctx.theme.sky, card_bg, ctx.palette),
            )),
            secondary_ink(card_bg, ctx.palette),
        );
        cy += 18.0;

        let btn_w = if iw >= 420.0 { 220.0 } else { iw };
        if iw >= 420.0 {
            let info_w = (iw - btn_w - GAP).max(40.0);
            let fg = best_ink(card_bg, ctx.palette);
            let sub = secondary_ink(card_bg, ctx.palette);
            let fit_t = canvas.fit_text_face(Face::Bold, 12.0, "Extend Desktop Workspace", info_w);
            let fit_s = canvas.fit_text_face(
                Face::Regular,
                10.5,
                "Open a directional placement picker for a second display window",
                info_w,
            );
            let _ = canvas.text_clipped_face(
                [ix, cy + 2.0, info_w, 16.0],
                12.0,
                Face::Bold,
                fg,
                TextAlign::Left,
                &fit_t,
            );
            let _ = canvas.text_clipped_face(
                [ix, cy + 20.0, info_w, 16.0],
                10.5,
                Face::Regular,
                sub,
                TextAlign::Left,
                &fit_s,
            );
        }

        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id: "display2:open_picker",
                role: ElementRole::Button,
                icon: Some(icon::MONITOR),
                label: "Add Second Display",
                rect: [ix + iw - btn_w, cy, btn_w, ctl_h],
                active: true,
                gradient_active: true,
                danger: false,
                focused: ctx.focused_id == Some("display2:open_picker"),
            },
        );
        y += card_h + ROW_GAP;
        drawn_any = true;
    }

    // 2. Real Dropdown Selectors Card (`dropdown:open:scaling_dpi`, `dropdown:open:resolution`).
    let show_dpi = ctx.state.is_setting_visible("scaling_dpi");
    let show_res = ctx.state.is_setting_visible("manual_resolution");
    if show_dpi || show_res {
        let mut dds: Vec<(&str, &str, String)> = Vec::new();
        if show_dpi {
            let dpi = setting_f64(ctx.state, &cond, "scaling_dpi", 96.0).round() as u32;
            let pct = ((f64::from(dpi) / 96.0) * 100.0).round() as u32;
            dds.push((
                "dropdown:open:scaling_dpi",
                "Scaling DPI",
                format!("{pct}% ({dpi})"),
            ));
        }
        if show_res {
            let manual = setting_bool(ctx.state, &cond, "manual_resolution", false);
            let val = if manual {
                let mw = setting_f64(ctx.state, &cond, "manual_width", 1920.0).round() as u32;
                let mh = setting_f64(ctx.state, &cond, "manual_height", 1080.0).round() as u32;
                format!("{mw}x{mh}")
            } else {
                "Auto".to_owned()
            };
            dds.push(("dropdown:open:resolution", "Resolution", val));
        }

        let iw = (w - pad * 2.0).max(MIN_TOUCH_PX);
        let stacked = dds.len() > 1 && iw < 240.0;
        let dd_h = if stacked {
            ctl_h * (dds.len() as f32) + TIGHT_GAP * ((dds.len().saturating_sub(1)) as f32)
        } else {
            ctl_h
        };
        let card_h = pad * 2.0 + 20.0 + dd_h;
        let card_rect = [x, y, w, card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let mut cy = card_rect[1] + pad;

        let res_tag = format!(
            "{}x{}",
            ctx.state.snapshot.telemetry.width.max(1280),
            ctx.state.snapshot.telemetry.height.max(720)
        );
        ui_kit::section_kicker(
            canvas,
            [ix, cy, iw, 15.0],
            "SCALING & RESOLUTION",
            Some((
                &res_tag,
                wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette),
            )),
            secondary_ink(card_bg, ctx.palette),
        );
        cy += 20.0;

        if stacked {
            for (idx, (id, label, val)) in dds.iter().enumerate() {
                let dy = cy + (idx as f32) * (ctl_h + TIGHT_GAP);
                draw_dropdown_trigger(
                    canvas,
                    ctx,
                    card_bg,
                    DropdownTriggerSpec {
                        id,
                        label,
                        value: val,
                        rect: [ix, dy, iw, ctl_h],
                        focused: ctx.focused_id == Some(*id),
                    },
                );
            }
        } else {
            let count = dds.len();
            let item_w = ((iw - GAP * ((count - 1) as f32)) / (count as f32))
                .max(MIN_TOUCH_PX.min(iw))
                .min(iw);
            for (idx, (id, label, val)) in dds.iter().enumerate() {
                let dx = ix + (idx as f32) * (item_w + GAP);
                if dx + item_w > ix + iw + 0.5 {
                    break;
                }
                draw_dropdown_trigger(
                    canvas,
                    ctx,
                    card_bg,
                    DropdownTriggerSpec {
                        id,
                        label,
                        value: val,
                        rect: [dx, cy, item_w, ctl_h],
                        focused: ctx.focused_id == Some(*id),
                    },
                );
            }
        }
        y += card_h + ROW_GAP;
        drawn_any = true;
    }

    // 3. Native desktop Grab / Release Hotkey selector (omitted on web and mobile).
    if ctx.state.show_grab_shortcut_selector() {
        let iw = (w - pad * 2.0).max(MIN_TOUCH_PX);
        let cols: usize = if iw >= 460.0 {
            4
        } else if iw >= 220.0 {
            2
        } else {
            1
        };
        let rows = GRAB_SHORTCUT_PRESETS.len().div_ceil(cols);
        let grid_h = (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
        let card_h = pad * 2.0 + 20.0 + grid_h;
        let card_rect = [x, y, w, card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let mut cy = card_rect[1] + pad;
        let badge = ctx.state.grab_shortcut_badge();

        ui_kit::section_kicker(
            canvas,
            [ix, cy, iw, 15.0],
            "GRAB / RELEASE HOTKEY",
            Some((&badge, wcag_accent_ink(ctx.theme.sky, card_bg, ctx.palette))),
            secondary_ink(card_bg, ctx.palette),
        );
        cy += 20.0;

        for chunk in GRAB_SHORTCUT_PRESETS.chunks(cols) {
            let n = chunk.len();
            let item_w = ((iw - TIGHT_GAP * (n.saturating_sub(1) as f32)) / (n as f32)).max(1.0);
            for (c_idx, &preset) in chunk.iter().enumerate() {
                let bx = ix + (c_idx as f32) * (item_w + TIGHT_GAP);
                let bw = if c_idx + 1 == n {
                    (ix + iw - bx).max(item_w)
                } else {
                    item_w
                };
                let btn_id = format!("set:grab_shortcut:{preset}");
                let active = ctx.state.is_grab_shortcut_preset_active(preset);
                draw_ceramic_button(
                    canvas,
                    ctx,
                    card_bg,
                    CeramicBtn {
                        id: &btn_id,
                        role: ElementRole::Chip,
                        icon: None,
                        label: preset,
                        rect: [bx, cy, bw, ctl_h],
                        active,
                        gradient_active: active,
                        danger: false,
                        focused: ctx.focused_id == Some(btn_id.as_str()),
                    },
                );
            }
            cy += ctl_h + TIGHT_GAP;
        }
        y += card_h + ROW_GAP;
        drawn_any = true;
    }

    // 4. Display & Pointer Switches Grid gated on `state.is_setting_visible(...)`.
    let switches = collect_display_switches(ctx);
    let sw_h = draw_toggle_switch_grid(canvas, ctx, parent_bg, x, y, w, &switches);
    if sw_h > 0.0 {
        (y - start_y) + sw_h
    } else if drawn_any {
        (y - start_y - ROW_GAP).max(0.0)
    } else {
        0.0
    }
}

/// Estimates the full unclipped natural content height for Tab 2 (`Audio`).
fn estimate_tab_audio_height(ctx: &DrawCtx<'_>, inner_w: f32) -> f32 {
    let pad = CARD_PAD;
    let ctl_h = ctx.control_h();
    let r = ctx.renderable;
    let mut blocks: Vec<f32> = Vec::new();

    let has_pipes =
        !r.is_secondary_display && (r.audio_toggle || r.microphone_toggle || r.webcam_toggle);
    if has_pipes {
        blocks.push(pad * 2.0 + 20.0 + ctl_h);
    }

    let show_bitrate = ctx.state.is_setting_visible("audio_bitrate");
    let side_by_side = inner_w >= 540.0 && show_bitrate;
    let slider_card_h = if side_by_side || !show_bitrate {
        pad * 2.0 + 54.0
    } else {
        pad * 2.0 + 54.0 * 2.0 + 8.0
    };
    blocks.push(slider_card_h);

    blocks.push(pad * 2.0 + 18.0 + ctl_h);

    if r.media && ctx.state.media_player.is_some() {
        blocks.push(CARD_PAD * 2.0 + 36.0 + ctl_h);
    }

    blocks.iter().sum::<f32>() + (blocks.len().saturating_sub(1) as f32) * ROW_GAP
}

/// Draws Tab 2 (`Audio`) unconditionally inside the scrollable body: Audio/Mic/Webcam pipeline
/// toggles, draggable Volume & Opus Bitrate sliders, real Audio Input/Output device dropdowns,
/// and the REAL MPRIS Media card (rendered ONLY when `r.media && state.media_player.is_some()`).
fn draw_tab_audio(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = start_y;
    let pad = CARD_PAD;
    let ctl_h = ctx.control_h();
    let cond = conditional_ctx(ctx.state);
    let r = ctx.renderable;

    // 1. Audio / Microphone / Webcam Pipeline Toggles.
    let mut pipes: Vec<(&str, &str, &str, &str, bool)> = Vec::new();
    if !r.is_secondary_display {
        if r.audio_toggle {
            let on = setting_bool(ctx.state, &cond, "audio_enabled", true);
            pipes.push((
                "stream:audio",
                "audio_enabled",
                if on {
                    icon::SPEAKER
                } else {
                    icon::SPEAKER_SLASH
                },
                "Audio",
                on,
            ));
        }
        if r.microphone_toggle {
            let on = setting_bool(ctx.state, &cond, "microphone_enabled", false);
            pipes.push((
                "stream:microphone",
                "microphone_enabled",
                if on { icon::MIC } else { icon::MIC_SLASH },
                "Microphone",
                on,
            ));
        }
        if r.webcam_toggle {
            let on = setting_bool(ctx.state, &cond, "webcam_enabled", false);
            pipes.push((
                "stream:webcam",
                "webcam_enabled",
                icon::CAMERA,
                "Webcam",
                on,
            ));
        }
    }

    if !pipes.is_empty() {
        let pipe_h = pad * 2.0 + 20.0 + ctl_h;
        let card_rect = [x, y, w, pipe_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
        let mut cy = card_rect[1] + pad;

        let abps = ctx.state.snapshot.telemetry.audio_bitrate_kbps.max(128);
        let tag = format!("{abps} kbps");
        ui_kit::section_kicker(
            canvas,
            [ix, cy, iw, 15.0],
            "AUDIO & CAPTURE PIPELINES",
            Some((&tag, wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette))),
            secondary_ink(card_bg, ctx.palette),
        );
        cy += 20.0;

        let count = pipes.len();
        let item_w = ((iw - GAP * ((count - 1) as f32)) / (count as f32))
            .max(MIN_TOUCH_PX.min(iw))
            .min(iw);
        for (idx, &(id, key, glyph, lbl, active)) in pipes.iter().enumerate() {
            let px = ix + (idx as f32) * (item_w + GAP);
            if px + item_w > ix + iw + 0.5 {
                break;
            }
            draw_pipeline_card(
                canvas,
                ctx,
                card_bg,
                PipelineCardSpec {
                    id,
                    motion_key: key,
                    glyph,
                    label: lbl,
                    active,
                    rect: [px, cy, item_w, ctl_h],
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
        y += pipe_h + ROW_GAP;
    }

    // 2. Draggable Output Volume & Opus Bitrate sliders (`control:audio.volume`, `control:audio.bitrate`).
    let show_bitrate = ctx.state.is_setting_visible("audio_bitrate");
    let vol_frac = widgets::slider_fraction_for_setting("audio_volume", ctx.state);
    let vol_pct = (vol_frac * 100.0).round();
    let abps_raw = setting_f64(ctx.state, &cond, "audio_bitrate", 128_000.0);
    let abps_kbps = if abps_raw >= 1_000.0 {
        (abps_raw / 1_000.0).round() as u32
    } else {
        abps_raw.round() as u32
    };
    let abps_frac = widgets::slider_fraction_for_setting("audio_bitrate", ctx.state);

    let side_by_side = w >= 540.0 && show_bitrate;
    let slider_card_h = if side_by_side || !show_bitrate {
        pad * 2.0 + 54.0
    } else {
        pad * 2.0 + 54.0 * 2.0 + 8.0
    };
    {
        let card_rect = [x, y, w, slider_card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
        let sy = card_rect[1] + pad;

        if side_by_side {
            let half = (iw - GAP) * 0.5;
            draw_scrubber_control(
                canvas,
                ctx,
                card_bg,
                ScrubberSpec {
                    id: "control:audio.volume",
                    label: "Output Volume",
                    readout: &format!("{vol_pct:.0}%"),
                    frac: vol_frac,
                    stops: &["0%", "50%", "100%"],
                    rect: [ix, sy, half, 54.0],
                },
            );
            draw_scrubber_control(
                canvas,
                ctx,
                card_bg,
                ScrubberSpec {
                    id: "control:audio.bitrate",
                    label: "Audio Bitrate",
                    readout: &format!("{abps_kbps} kbps"),
                    frac: abps_frac,
                    stops: &["32k", "128k", "320k", "510k"],
                    rect: [ix + half + GAP, sy, half, 54.0],
                },
            );
        } else {
            draw_scrubber_control(
                canvas,
                ctx,
                card_bg,
                ScrubberSpec {
                    id: "control:audio.volume",
                    label: "Output Volume",
                    readout: &format!("{vol_pct:.0}%"),
                    frac: vol_frac,
                    stops: &["0%", "50%", "100%"],
                    rect: [ix, sy, iw, 54.0],
                },
            );
            if show_bitrate {
                draw_scrubber_control(
                    canvas,
                    ctx,
                    card_bg,
                    ScrubberSpec {
                        id: "control:audio.bitrate",
                        label: "Audio Bitrate",
                        readout: &format!("{abps_kbps} kbps"),
                        frac: abps_frac,
                        stops: &["32k", "128k", "320k", "510k"],
                        rect: [ix, sy + 62.0, iw, 54.0],
                    },
                );
            }
        }
        y += slider_card_h + ROW_GAP;
    }

    // 3. Real Audio Input / Output Device Dropdowns (`dropdown:open:audio_output`, `dropdown:open:audio_input`).
    let dev_card_h = pad * 2.0 + 18.0 + ctl_h;
    {
        let card_rect = [x, y, w, dev_card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
        let mut cy = card_rect[1] + pad;

        ui_kit::section_kicker(
            canvas,
            [ix, cy, iw, 14.0],
            "AUDIO DEVICES",
            None,
            secondary_ink(card_bg, ctx.palette),
        );
        cy += 18.0;

        let out_label = selected_audio_device_label(
            &ctx.state.audio_devices.outputs,
            &ctx.state.audio_devices.selected_output,
        );
        let in_label = selected_audio_device_label(
            &ctx.state.audio_devices.inputs,
            &ctx.state.audio_devices.selected_input,
        );
        let half = (iw - GAP) * 0.5;
        draw_dropdown_trigger(
            canvas,
            ctx,
            card_bg,
            DropdownTriggerSpec {
                id: "dropdown:open:audio_output",
                label: "Output",
                value: &out_label,
                rect: [ix, cy, half, ctl_h],
                focused: ctx.focused_id == Some("dropdown:open:audio_output"),
            },
        );
        draw_dropdown_trigger(
            canvas,
            ctx,
            card_bg,
            DropdownTriggerSpec {
                id: "dropdown:open:audio_input",
                label: "Input",
                value: &in_label,
                rect: [ix + half + GAP, cy, half, ctl_h],
                focused: ctx.focused_id == Some("dropdown:open:audio_input"),
            },
        );
        y += dev_card_h + ROW_GAP;
    }

    // 4. REAL MPRIS Media Card: ONLY rendered when `r.media && state.media_player.is_some()`.
    if r.media
        && let Some(ref media) = ctx.state.media_player
    {
        let media_h = draw_mpris_media_card(canvas, ctx, parent_bg, media, x, y, w);
        (y - start_y) + media_h
    } else {
        (y - start_y - ROW_GAP).max(0.0)
    }
}

/// Renders the live remote MPRIS media player card (`media:previous`, `media:play`/`media:pause`,
/// `media:next`, `media:stop`) and returns its height. Never rendered when `state.media_player`
/// is `None`.
fn draw_mpris_media_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    media: &MediaPlayerInfo,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let card_h = pad * 2.0 + 36.0 + ctl_h;
    let card_rect = [x, start_y, w, card_h];
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
    let ix = card_rect[0] + pad;
    let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = card_rect[1] + pad;

    let playing = media.state.eq_ignore_ascii_case("playing");
    let status_lbl = if playing {
        "PLAYING"
    } else if media.state.eq_ignore_ascii_case("paused") {
        "PAUSED"
    } else {
        "STOPPED"
    };
    let pill_w = 70.0;
    let title_w = (iw - pill_w - 8.0).max(40.0);
    let fg = best_ink(card_bg, ctx.palette);
    let sub_fg = secondary_ink(card_bg, ctx.palette);

    let track_title = if media.title.trim().is_empty() {
        "Remote Media"
    } else {
        media.title.trim()
    };
    let fit_t = canvas.fit_text_face(Face::Bold, 12.5, track_title, title_w);
    let _ = canvas.text_clipped_face(
        [ix, y, title_w, 16.0],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );

    let (st_fg, st_bg, st_border) = if playing {
        let bg = ctx.theme.jade_soft.blend_over(card_bg);
        (
            wcag_accent_ink(ctx.theme.jade, bg, ctx.palette),
            bg,
            ctx.theme.jade.with_alpha(120),
        )
    } else {
        let bg = ctx.palette.surface_3.blend_over(card_bg);
        (
            secondary_ink(bg, ctx.palette),
            bg,
            ctx.palette.border_subtle,
        )
    };
    ui_kit::badge_pill(
        canvas,
        [ix + iw - pill_w, y, pill_w, 18.0],
        status_lbl,
        st_fg,
        st_bg,
        st_border,
    );

    let subtitle = if !media.artist.trim().is_empty() && !media.album.trim().is_empty() {
        format!("{} - {}", media.artist.trim(), media.album.trim())
    } else if !media.artist.trim().is_empty() {
        media.artist.trim().to_owned()
    } else {
        media.id.clone()
    };
    let fit_s = canvas.fit_text_face(Face::Regular, 10.5, &subtitle, title_w);
    let _ = canvas.text_clipped_face(
        [ix, y + 17.0, title_w, 14.0],
        10.5,
        Face::Regular,
        sub_fg,
        TextAlign::Left,
        &fit_s,
    );

    canvas.tag_element(
        "media:now_playing",
        ElementRole::Label,
        &format!("{track_title} ({status_lbl})"),
        [ix, y, iw, 32.0],
        false,
        false,
        Some(fg),
        Some(card_bg),
    );
    y += 36.0;

    let play_id = if playing { "media:pause" } else { "media:play" };
    let play_icon = if playing { icon::PAUSE } else { icon::PLAY };
    let play_lbl = if playing { "Pause" } else { "Play" };
    let controls: [(&str, &str, &str, bool); 4] = [
        ("media:previous", icon::SKIP_BACK, "Prev", false),
        (play_id, play_icon, play_lbl, true),
        ("media:next", icon::SKIP_FWD, "Next", false),
        ("media:stop", icon::STOP, "Stop", false),
    ];
    let btn_w = ((iw - TIGHT_GAP * 3.0) / 4.0)
        .max(MIN_TOUCH_PX.min(iw))
        .min(iw);
    for (idx, &(id, glyph, lbl, primary)) in controls.iter().enumerate() {
        let bx = ix + (idx as f32) * (btn_w + TIGHT_GAP);
        if bx + btn_w > ix + iw + 0.5 {
            break;
        }
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id,
                role: ElementRole::Button,
                icon: Some(glyph),
                label: if btn_w >= 88.0 { lbl } else { "" },
                rect: [bx, y, btn_w, ctl_h],
                active: primary && playing,
                gradient_active: primary,
                danger: false,
                focused: ctx.focused_id == Some(id),
            },
        );
    }

    card_h
}

/// Collects the enabled workspace tool actions for Tab 3 (`Tools`), suppressing `"apps:open"`
/// and `"files:open"` when they are already promoted in the top Quick Strip for `sheet_inner_w`.
fn collect_workspace_actions(
    ctx: &DrawCtx<'_>,
    sheet_inner_w: f32,
) -> Vec<(&'static str, &'static str, &'static str, bool)> {
    let r = ctx.renderable;
    let caps = ctx.state.snapshot.capabilities;
    let quick_tiles = build_quick_rail_tiles(ctx, sheet_inner_w);
    let quick_has_apps = quick_tiles.iter().any(|t| t.id == "apps:open");
    let quick_has_files = quick_tiles.iter().any(|t| t.id == "files:open");
    let mut actions: Vec<(&'static str, &'static str, &'static str, bool)> = Vec::new();

    if files_accessible(r) && !quick_has_files {
        actions.push(("files:open", icon::FOLDER, "Files", false));
    }
    if r.files && r.file_upload {
        actions.push(("files:upload", icon::CHEVRON_RIGHT, "Upload", false));
    }
    if r.apps && !quick_has_apps {
        actions.push(("apps:open", icon::GRID, "Apps", false));
    }
    if r.clipboard {
        actions.push(("clipboard:copy_local", icon::CLIPBOARD, "Clipboard", false));
    }
    if r.sharing {
        if r.enable_shared {
            actions.push(("share:copy:shared", icon::SHARE, "Share", false));
        }
        if r.enable_player2 {
            actions.push(("share:copy:player2", icon::USERS, "P2 Link", false));
        }
        if r.enable_player3 {
            actions.push(("share:copy:player3", icon::USERS, "P3 Link", false));
        }
        if r.enable_player4 {
            actions.push(("share:copy:player4", icon::USERS, "P4 Link", false));
        }
    }
    if r.pelorus {
        actions.push(("modal:pelorus", icon::TERMINAL, "Pelorus", false));
    }
    if caps.supports_sealskin_hub {
        actions.push(("hub:open", icon::LAYERS, "Hub", false));
        actions.push(("modal:pair", icon::QR, "Pair QR", false));
    }
    actions.push(("disconnect", icon::POWER, "Disconnect", true));
    actions
}

/// Computes the full natural height of the Workspace Tools card at width `card_w`.
fn workspace_tools_card_height(ctx: &DrawCtx<'_>, card_w: f32, sheet_inner_w: f32) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let iw = (card_w - pad * 2.0).max(MIN_TOUCH_PX);
    let actions = collect_workspace_actions(ctx, sheet_inner_w);
    let head_h = 18.0;
    let clip_h = if ctx.renderable.clipboard
        && (ctx.state.clipboard.secret || !ctx.state.clipboard.text.trim().is_empty())
    {
        24.0
    } else {
        0.0
    };
    let min_btn_w = if ctx.is_touch() { 82.0 } else { 88.0 };
    let cols = (((iw + TIGHT_GAP) / (min_btn_w + TIGHT_GAP)).floor() as usize).clamp(2, 4);
    let rows = actions.len().div_ceil(cols).max(1);
    pad * 2.0
        + head_h
        + clip_h
        + (rows as f32) * ctl_h
        + (rows.saturating_sub(1) as f32) * TIGHT_GAP
}

/// Computes the full natural height of the Appearance & Theme card at width `card_w`.
fn appearance_card_height(ctx: &DrawCtx<'_>, card_w: f32) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let iw = (card_w - pad * 2.0).max(MIN_TOUCH_PX);
    let split_trans_row = iw < 5.0 * MIN_TOUCH_PX + 4.0 * TIGHT_GAP;
    let base_rows: usize = if ctx.state.shell_policy.can_switch() {
        4
    } else {
        3
    };
    let rows = base_rows + usize::from(split_trans_row);
    pad * 2.0 + 18.0 + (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP
}

/// Computes the full natural height of the Live Gamepad card.
fn live_gamepad_card_height(ctx: &DrawCtx<'_>) -> f32 {
    let ctl_h = ctx.control_h();
    let vis_h = if ctx.state.live_gamepads.is_empty() {
        56.0
    } else {
        112.0
    };
    CARD_PAD * 2.0 + 18.0 + ctl_h + 8.0 + vis_h
}

/// Computes the full natural height of the Viewer Grants card when connected viewers exist.
fn viewer_grants_card_height(ctx: &DrawCtx<'_>) -> f32 {
    if ctx.state.viewer_grants.is_empty() {
        return 0.0;
    }
    let ctl_h = ctx.control_h();
    let rows = ctx.state.viewer_grants.len();
    CARD_PAD * 2.0 + 18.0 + (rows as f32) * ctl_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP
}

/// Estimates the full unclipped natural content height for Tab 3 (`Tools`).
fn estimate_tab_tools_height(ctx: &DrawCtx<'_>, inner_w: f32) -> f32 {
    let has_right = ctx.renderable.gamepads || !ctx.state.viewer_grants.is_empty();
    let wide = inner_w >= 620.0 && has_right;
    if wide {
        let left_w = (inner_w - ROW_GAP) * 0.54;
        let left_h = appearance_card_height(ctx, left_w)
            + ROW_GAP
            + workspace_tools_card_height(ctx, left_w, inner_w);
        let mut right_blocks: Vec<f32> = Vec::new();
        if ctx.renderable.gamepads {
            right_blocks.push(live_gamepad_card_height(ctx));
        }
        if !ctx.state.viewer_grants.is_empty() {
            right_blocks.push(viewer_grants_card_height(ctx));
        }
        let right_h: f32 = right_blocks.iter().sum::<f32>()
            + (right_blocks.len().saturating_sub(1) as f32) * ROW_GAP;
        left_h.max(right_h)
    } else {
        let mut blocks = vec![appearance_card_height(ctx, inner_w)];
        if ctx.renderable.gamepads {
            blocks.push(live_gamepad_card_height(ctx));
        }
        blocks.push(workspace_tools_card_height(ctx, inner_w, inner_w));
        if !ctx.state.viewer_grants.is_empty() {
            blocks.push(viewer_grants_card_height(ctx));
        }
        blocks.iter().sum::<f32>() + (blocks.len().saturating_sub(1) as f32) * ROW_GAP
    }
}

/// Draws Tab 3 (`Tools`) unconditionally inside the scrollable body: Appearance & Theme
/// (Dark/Light, 4-stop Translucency, Stats Overlay, policy-gated Theme Switcher), Live Gamepad
/// section (`live_gamepad_visualizer`), strictly capability-gated Workspace Tools, and Viewer
/// Collaboration Grants.
fn draw_tab_tools(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let has_right = ctx.renderable.gamepads || !ctx.state.viewer_grants.is_empty();
    let wide = w >= 620.0 && has_right;
    let sheet_inner_w = w;

    if wide {
        let left_w = (w - ROW_GAP) * 0.54;
        let right_w = w - ROW_GAP - left_w;
        let left_x = x;
        let right_x = x + left_w + ROW_GAP;

        // Left column: Appearance & Theme card + Workspace Tools card.
        let mut ly = start_y;
        let app_h = draw_appearance_card(canvas, ctx, parent_bg, left_x, ly, left_w);
        ly += app_h + ROW_GAP;
        let ws_h =
            draw_workspace_tools_card(canvas, ctx, parent_bg, left_x, ly, left_w, sheet_inner_w);
        let left_total = (ly - start_y) + ws_h;

        // Right column: Live Gamepad section (when `r.gamepads`) + Viewer Grants.
        let mut ry = start_y;
        let mut right_drawn = false;
        if ctx.renderable.gamepads {
            let gp_h = draw_live_gamepad_card(canvas, ctx, parent_bg, right_x, ry, right_w);
            ry += gp_h + ROW_GAP;
            right_drawn = true;
        }
        if !ctx.state.viewer_grants.is_empty() {
            let vg_h = draw_viewer_grants_card(canvas, ctx, parent_bg, right_x, ry, right_w);
            ry += vg_h + ROW_GAP;
            right_drawn = true;
        }
        let right_total = if right_drawn {
            (ry - start_y - ROW_GAP).max(0.0)
        } else {
            0.0
        };
        left_total.max(right_total)
    } else {
        // Narrow portrait or single-column layout stacked cleanly top-to-bottom.
        let mut y = start_y;
        let app_h = draw_appearance_card(canvas, ctx, parent_bg, x, y, w);
        y += app_h + ROW_GAP;
        if ctx.renderable.gamepads {
            let gp_h = draw_live_gamepad_card(canvas, ctx, parent_bg, x, y, w);
            y += gp_h + ROW_GAP;
        }
        let ws_h = draw_workspace_tools_card(canvas, ctx, parent_bg, x, y, w, sheet_inner_w);
        y += ws_h + ROW_GAP;
        if !ctx.state.viewer_grants.is_empty() {
            let vg_h = draw_viewer_grants_card(canvas, ctx, parent_bg, x, y, w);
            y += vg_h + ROW_GAP;
        }
        (y - start_y - ROW_GAP).max(0.0)
    }
}

/// Draws the Appearance & Theme card inside Tools unconditionally: Dark/Light (`theme:toggle`),
/// 4-stop Translucency (`set:translucency:0..3`), Stats Overlay (`set:stats_overlay:0..2`), and
/// the policy-gated Theme Switcher (`shell:*`, ONLY when `state.shell_policy.can_switch()`).
fn draw_appearance_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let can_switch = ctx.state.shell_policy.can_switch();
    let head_h = 18.0;
    let card_h = appearance_card_height(ctx, w);
    let card_rect = [x, start_y, w, card_h];
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
    let ix = card_rect[0] + pad;
    let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = card_rect[1] + pad;

    let mode_tag = if ctx.state.theme_dark {
        "DARK"
    } else {
        "LIGHT"
    };
    ui_kit::section_kicker(
        canvas,
        [ix, y, iw, 14.0],
        "APPEARANCE & THEME",
        Some((
            mode_tag,
            wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette),
        )),
        secondary_ink(card_bg, ctx.palette),
    );
    y += head_h;

    let trans_stops: [(&str, &str, bool); 4] = [
        ("set:translucency:0", "Solid", ctx.state.translucency >= 95),
        (
            "set:translucency:1",
            "Light",
            (84..95).contains(&ctx.state.translucency),
        ),
        (
            "set:translucency:2",
            "Med",
            (72..84).contains(&ctx.state.translucency),
        ),
        ("set:translucency:3", "Glass", ctx.state.translucency < 72),
    ];

    // Row 1: Dark/Light toggle + direct 4-stop Translucency (wrapping onto 2 rows only on ultra-narrow widths).
    let split_trans_row = iw < 5.0 * MIN_TOUCH_PX + 4.0 * TIGHT_GAP;
    if split_trans_row {
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id: "theme:toggle",
                role: ElementRole::Toggle,
                icon: Some(if ctx.state.theme_dark {
                    icon::MOON
                } else {
                    icon::SUN
                }),
                label: if ctx.state.theme_dark {
                    "Dark Theme"
                } else {
                    "Light Theme"
                },
                rect: [ix, y, iw, ctl_h],
                active: ctx.state.theme_dark,
                gradient_active: false,
                danger: false,
                focused: ctx.focused_id == Some("theme:toggle"),
            },
        );
        y += ctl_h + TIGHT_GAP;

        let t_w = ((iw - TIGHT_GAP * 3.0) / 4.0)
            .max(MIN_TOUCH_PX.min(iw))
            .min(iw);
        for (idx, &(id, lbl, active)) in trans_stops.iter().enumerate() {
            let tx = ix + (idx as f32) * (t_w + TIGHT_GAP);
            if tx + t_w > ix + iw + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                card_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Chip,
                    icon: None,
                    label: lbl,
                    rect: [tx, y, t_w, ctl_h],
                    active,
                    gradient_active: active,
                    danger: false,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
        y += ctl_h + TIGHT_GAP;
    } else {
        let dark_w = if iw >= 390.0 { 82.0 } else { MIN_TOUCH_PX };
        let trans_x = ix + dark_w + TIGHT_GAP;
        let trans_w = (iw - dark_w - TIGHT_GAP).max(MIN_TOUCH_PX);
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id: "theme:toggle",
                role: ElementRole::Toggle,
                icon: Some(if ctx.state.theme_dark {
                    icon::MOON
                } else {
                    icon::SUN
                }),
                label: if dark_w >= 76.0 {
                    if ctx.state.theme_dark {
                        "Dark"
                    } else {
                        "Light"
                    }
                } else {
                    ""
                },
                rect: [ix, y, dark_w, ctl_h],
                active: ctx.state.theme_dark,
                gradient_active: false,
                danger: false,
                focused: ctx.focused_id == Some("theme:toggle"),
            },
        );

        let t_w = ((trans_w - TIGHT_GAP * 3.0) / 4.0).max(MIN_TOUCH_PX);
        for (idx, &(id, lbl, active)) in trans_stops.iter().enumerate() {
            let tx = trans_x + (idx as f32) * (t_w + TIGHT_GAP);
            if tx + t_w > ix + iw + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                card_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Chip,
                    icon: None,
                    label: lbl,
                    rect: [tx, y, t_w, ctl_h],
                    active,
                    gradient_active: active,
                    danger: false,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
        y += ctl_h + TIGHT_GAP;
    }

    // Row 2: Direct Stats Overlay selector (`set:stats_overlay:0..2`: Off | Strip | Full).
    let mode = ctx.state.stats_overlay.mode;
    let overlay_opts: [(&str, &str, bool); 3] = [
        ("set:stats_overlay:0", "Off", mode == StatsOverlayMode::Off),
        (
            "set:stats_overlay:1",
            "Strip",
            mode == StatsOverlayMode::CompactStrip,
        ),
        (
            "set:stats_overlay:2",
            "Full",
            mode == StatsOverlayMode::FullPanel,
        ),
    ];
    let o_w = ((iw - TIGHT_GAP * 2.0) / 3.0)
        .max(MIN_TOUCH_PX.min(iw))
        .min(iw);
    for (idx, &(id, lbl, active)) in overlay_opts.iter().enumerate() {
        let ox = ix + (idx as f32) * (o_w + TIGHT_GAP);
        if ox + o_w > ix + iw + 0.5 {
            break;
        }
        draw_ceramic_button(
            canvas,
            ctx,
            card_bg,
            CeramicBtn {
                id,
                role: ElementRole::Chip,
                icon: None,
                label: lbl,
                rect: [ox, y, o_w, ctl_h],
                active,
                gradient_active: active,
                danger: false,
                focused: ctx.focused_id == Some(id),
            },
        );
    }
    y += ctl_h + TIGHT_GAP;

    // Row 3: Auto-Hide Activator Pill toggle (`activator:auto_hide`).
    draw_ceramic_button(
        canvas,
        ctx,
        card_bg,
        CeramicBtn {
            id: "activator:auto_hide",
            role: ElementRole::Toggle,
            icon: None,
            label: if ctx.state.activator.auto_hide {
                "Auto-Hide Pill: On"
            } else {
                "Auto-Hide Pill: Off"
            },
            rect: [ix, y, iw, ctl_h],
            active: ctx.state.activator.auto_hide,
            gradient_active: ctx.state.activator.auto_hide,
            danger: false,
            focused: ctx.focused_id == Some("activator:auto_hide"),
        },
    );
    y += ctl_h + TIGHT_GAP;

    if can_switch {
        draw_theme_switcher_row(canvas, ctx, card_bg, [ix, y, iw, ctl_h]);
    }

    card_h
}

/// Draws the policy-gated Theme Switcher (`shell:*`, ONLY called when
/// `state.shell_policy.can_switch()`). This is the only place shell theme names appear.
fn draw_theme_switcher_row(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let policy = ctx.state.shell_policy.normalized();
    if policy.allowed.is_empty() {
        return;
    }
    let count = policy.allowed.len();
    let item_w = ((rect[2] - TIGHT_GAP * ((count - 1) as f32)) / (count as f32))
        .max(MIN_TOUCH_PX.min(rect[2]))
        .min(rect[2]);
    for (idx, &shell) in policy.allowed.iter().enumerate() {
        let sx = rect[0] + (idx as f32) * (item_w + TIGHT_GAP);
        if sx + item_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        let id = shell_button_id(shell);
        let label = shell_display_name(shell, ctx.translator);
        let active = ctx.state.active_shell == shell;
        draw_ceramic_button(
            canvas,
            ctx,
            parent_bg,
            CeramicBtn {
                id,
                role: ElementRole::Chip,
                icon: if item_w >= 96.0 {
                    Some(icon::PALETTE)
                } else {
                    None
                },
                label: &label,
                rect: [sx, rect[1], item_w, rect[3]],
                active,
                gradient_active: active,
                danger: false,
                focused: ctx.focused_id == Some(id),
            },
        );
    }
}

/// Draws the Live Gamepad section (`gamepad:touch_toggle`, `gamepad:rumble_toggle`, and real
/// [`ui_kit::live_gamepad_visualizer`] for `state.live_gamepads`) unconditionally and returns
/// its height.
fn draw_live_gamepad_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let head_h = 18.0;
    let vis_h = if ctx.state.live_gamepads.is_empty() {
        56.0
    } else {
        112.0
    };
    let card_h = pad * 2.0 + head_h + ctl_h + 8.0 + vis_h;

    let card_rect = [x, start_y, w, card_h];
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
    let ix = card_rect[0] + pad;
    let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = card_rect[1] + pad;

    let pad_tag = if ctx.state.live_gamepads.is_empty() {
        "IDLE".to_owned()
    } else {
        format!("{} LIVE", ctx.state.live_gamepads.len())
    };
    let tag_col = if ctx.state.live_gamepads.is_empty() {
        secondary_ink(card_bg, ctx.palette)
    } else {
        wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette)
    };
    ui_kit::section_kicker(
        canvas,
        [ix, y, iw, 14.0],
        "LIVE GAMEPADS",
        Some((&pad_tag, tag_col)),
        secondary_ink(card_bg, ctx.palette),
    );
    y += head_h;

    let half = (iw - TIGHT_GAP) * 0.5;
    draw_compact_toggle_chip(
        canvas,
        ctx,
        card_bg,
        ToggleChipSpec {
            id: "gamepad:touch_toggle",
            motion_key: "touch_gamepad",
            label: "Touch Pad",
            on: ctx.state.touch_gamepad_open,
            rect: [ix, y, half, ctl_h],
            focused: ctx.focused_id == Some("gamepad:touch_toggle"),
        },
    );
    draw_compact_toggle_chip(
        canvas,
        ctx,
        card_bg,
        ToggleChipSpec {
            id: "gamepad:rumble_toggle",
            motion_key: "gamepad_rumble",
            label: "Rumble",
            on: ctx.state.gamepad_rumble,
            rect: [ix + half + TIGHT_GAP, y, half, ctl_h],
            focused: ctx.focused_id == Some("gamepad:rumble_toggle"),
        },
    );
    y += ctl_h + 8.0;

    let vis_box = [ix, y, iw, vis_h];
    canvas.rounded_rect(vis_box, 12.0, ctx.theme.trough);
    canvas.outline(vis_box, 12.0, 1.0, ctx.palette.border_subtle);
    let trough_bg = ctx.theme.trough.blend_over(card_bg);

    if let Some(pad_snap) = ctx.state.live_gamepads.first() {
        let name_h = 15.0;
        let name = if pad_snap.name.trim().is_empty() {
            format!("Controller {}", pad_snap.index + 1)
        } else {
            pad_snap.name.clone()
        };
        let shortcut = "Guide / LB+RB+Start";
        let inner_trough_w = (iw - 16.0).max(20.0);
        let show_shortcut = inner_trough_w >= 210.0;
        let short_w = if show_shortcut {
            canvas
                .measure_text_face(Face::Mono, 9.0, shortcut)
                .0
                .min(inner_trough_w * 0.52)
        } else {
            0.0
        };
        let name_w = if show_shortcut {
            (inner_trough_w - short_w - 8.0).max(20.0)
        } else {
            inner_trough_w
        };
        let fit_name = canvas.fit_text_face(Face::Mono, 9.5, &name, name_w);
        let _ = canvas.text_clipped_face(
            [ix + 8.0, y + 4.0, name_w, name_h],
            9.5,
            Face::Mono,
            secondary_ink(trough_bg, ctx.palette),
            TextAlign::Left,
            &fit_name,
        );
        if show_shortcut {
            let fit_short = canvas.fit_text_face(Face::Mono, 9.0, shortcut, short_w);
            let _ = canvas.text_clipped_face(
                [
                    ix + 8.0 + inner_trough_w - short_w,
                    y + 4.0,
                    short_w,
                    name_h,
                ],
                9.0,
                Face::Mono,
                secondary_ink(trough_bg, ctx.palette),
                TextAlign::Right,
                &fit_short,
            );
        }
        ui_kit::live_gamepad_visualizer(
            canvas,
            [
                ix + 8.0,
                y + name_h + 4.0,
                (iw - 16.0).max(48.0),
                (vis_h - name_h - 8.0).max(28.0),
            ],
            pad_snap,
            ctx.palette,
        );
        canvas.tag_element(
            "gamepad_live_visualizer",
            ElementRole::Chart,
            &format!("Live Gamepad: {name}"),
            vis_box,
            false,
            false,
            Some(best_ink(trough_bg, ctx.palette)),
            Some(trough_bg),
        );
    } else {
        let hint = "Press any button on a connected controller";
        let shortcut = "Menu shortcut: Guide / LB+RB+Start";
        let tw = (iw - 20.0).max(20.0);
        let sub_ink = secondary_ink(trough_bg, ctx.palette);
        let fit_h = canvas.fit_text_face(Face::Regular, 10.5, hint, tw);
        let fit_s = canvas.fit_text_face(Face::Mono, 9.5, shortcut, tw);
        let top_y = y + (vis_h - 30.0) * 0.5;
        let _ = canvas.text_clipped_face(
            [ix + 10.0, top_y, tw, 15.0],
            10.5,
            Face::Regular,
            sub_ink,
            TextAlign::Center,
            &fit_h,
        );
        let _ = canvas.text_clipped_face(
            [ix + 10.0, top_y + 16.0, tw, 14.0],
            9.5,
            Face::Mono,
            sub_ink,
            TextAlign::Center,
            &fit_s,
        );
        canvas.tag_element(
            "gamepad_empty_hint",
            ElementRole::Label,
            &format!("{hint} ({shortcut})"),
            vis_box,
            false,
            false,
            Some(sub_ink),
            Some(trough_bg),
        );
    }

    card_h
}

/// Draws the Workspace Tools card unconditionally, strictly gated on [`RenderableFlags`] and host
/// capabilities, and returns its height.
fn draw_workspace_tools_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    sheet_inner_w: f32,
) -> f32 {
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let r = ctx.renderable;
    let actions = collect_workspace_actions(ctx, sheet_inner_w);
    if actions.is_empty() {
        return 0.0;
    }

    let card_h = workspace_tools_card_height(ctx, w, sheet_inner_w);
    let card_rect = [x, start_y, w, card_h];
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
    let ix = card_rect[0] + pad;
    let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = card_rect[1] + pad;

    let clip_tag = if r.clipboard {
        if ctx.state.clipboard.secret {
            Some((
                "SECRET READY",
                wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette),
            ))
        } else if !ctx.state.clipboard.text.trim().is_empty() {
            Some((
                "CLIPBOARD LIVE",
                wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette),
            ))
        } else {
            None
        }
    } else {
        None
    };
    ui_kit::section_kicker(
        canvas,
        [ix, y, iw, 14.0],
        "WORKSPACE TOOLS",
        clip_tag,
        secondary_ink(card_bg, ctx.palette),
    );
    y += 18.0;

    // Optional live clipboard preview strip when `r.clipboard` and text/secret is present.
    if r.clipboard && (ctx.state.clipboard.secret || !ctx.state.clipboard.text.trim().is_empty()) {
        let clip_box = [ix, y, iw, 20.0];
        canvas.rounded_rect(clip_box, 8.0, ctx.theme.trough);
        let trough_bg = ctx.theme.trough.blend_over(card_bg);
        let preview = if ctx.state.clipboard.secret {
            "Clipboard holds a secret value (click Clipboard to copy)".to_owned()
        } else if ctx.state.clipboard.truncated {
            format!("Clipboard: {}...", ctx.state.clipboard.text.trim())
        } else {
            format!("Clipboard: {}", ctx.state.clipboard.text.trim())
        };
        let fit_c = canvas.fit_text_face(Face::Mono, 9.5, &preview, (iw - 14.0).max(20.0));
        let _ = canvas.text_clipped_face(
            [ix + 7.0, y + 3.0, (iw - 14.0).max(20.0), 14.0],
            9.5,
            Face::Mono,
            secondary_ink(trough_bg, ctx.palette),
            TextAlign::Left,
            &fit_c,
        );
        y += 24.0;
    }

    let min_btn_w = if ctx.is_touch() { 82.0 } else { 88.0 };
    let cols = (((iw + TIGHT_GAP) / (min_btn_w + TIGHT_GAP)).floor() as usize).clamp(2, 4);
    let rows = actions.len().div_ceil(cols);

    for row_idx in 0..rows {
        let ry = y + (row_idx as f32) * (ctl_h + TIGHT_GAP);
        let start = row_idx * cols;
        let end = (start + cols).min(actions.len());
        let slice = &actions[start..end];
        if slice.is_empty() {
            continue;
        }
        let slice_len = slice.len();
        let item_w = ((iw - TIGHT_GAP * ((slice_len - 1) as f32)) / (slice_len as f32))
            .max(MIN_TOUCH_PX.min(iw))
            .min(iw);
        for (c_idx, &(id, glyph, label, danger)) in slice.iter().enumerate() {
            let bx = ix + (c_idx as f32) * (item_w + TIGHT_GAP);
            if bx + item_w > ix + iw + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                card_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Button,
                    icon: if item_w >= 76.0 { Some(glyph) } else { None },
                    label,
                    rect: [bx, ry, item_w, ctl_h],
                    active: false,
                    gradient_active: false,
                    danger,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
    }

    card_h
}

/// Draws the Viewer Collaboration Grants card unconditionally when connected viewers are present,
/// returning its height.
fn draw_viewer_grants_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    if ctx.state.viewer_grants.is_empty() {
        return 0.0;
    }
    let ctl_h = ctx.control_h();
    let pad = CARD_PAD;
    let card_h = viewer_grants_card_height(ctx);
    let card_rect = [x, start_y, w, card_h];
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
    let ix = card_rect[0] + pad;
    let iw = (card_rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let mut y = card_rect[1] + pad;

    let count_tag = format!("{} connected", ctx.state.viewer_grants.len());
    ui_kit::section_kicker(
        canvas,
        [ix, y, iw, 14.0],
        "VIEWER GRANTS",
        Some((
            &count_tag,
            wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette),
        )),
        secondary_ink(card_bg, ctx.palette),
    );
    y += 18.0;

    for entry in &ctx.state.viewer_grants {
        let btn_w = if iw < 320.0 { 82.0 } else { 98.0 };
        let label_w = (iw - btn_w * 2.0 - TIGHT_GAP * 2.0).max(52.0);
        let row_rect = [ix, y, label_w, ctl_h];
        let row_bg = ctx.palette.surface_2.blend_over(card_bg);
        let fg = best_ink(row_bg, ctx.palette);
        canvas.rounded_rect(row_rect, 11.0, ctx.palette.surface_2);
        canvas.outline(row_rect, 11.0, 1.0, ctx.palette.border_subtle);
        let tbox = [ix + 8.0, y + 6.0, (label_w - 14.0).max(16.0), ctl_h - 12.0];
        let fit = canvas.fit_text_face(Face::Bold, 11.0, &entry.label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, 11.0, Face::Bold, fg, TextAlign::Left, &fit);

        let input_id = format!("grant_input:{}", entry.client_id);
        draw_compact_toggle_chip(
            canvas,
            ctx,
            card_bg,
            ToggleChipSpec {
                id: &input_id,
                motion_key: &input_id,
                label: "In",
                on: entry.has_input,
                rect: [ix + label_w + TIGHT_GAP, y, btn_w, ctl_h],
                focused: ctx.focused_id == Some(input_id.as_str()),
            },
        );

        let pad_id = format!("grant_pad:{}", entry.client_id);
        draw_compact_toggle_chip(
            canvas,
            ctx,
            card_bg,
            ToggleChipSpec {
                id: &pad_id,
                motion_key: &pad_id,
                label: "Pad",
                on: entry.has_pad,
                rect: [ix + label_w + btn_w + TIGHT_GAP * 2.0, y, btn_w, ctl_h],
                focused: ctx.focused_id == Some(pad_id.as_str()),
            },
        );
        y += ctl_h + TIGHT_GAP;
    }

    card_h
}

/// Estimates the full unclipped natural content height for Tab 4 (`Stats`).
fn estimate_tab_stats_height(ctx: &DrawCtx<'_>, inner_w: f32) -> f32 {
    let ctl_h = ctx.control_h();
    let wide = inner_w >= 580.0;
    let chart_h = 124.0;
    let portrait_pipe_h = if !wide { 96.0 + ROW_GAP } else { 0.0 };
    let tile_count: usize = match ctx.state.snapshot.transport {
        TransportKind::WebRtc => 16,
        TransportKind::WebSockets => 12,
    };
    let cols: usize = if inner_w >= 600.0 {
        4
    } else if inner_w >= 400.0 {
        3
    } else if inner_w >= 160.0 {
        2
    } else {
        1
    };
    let rows = tile_count.div_ceil(cols);
    let tile_h = 46.0;
    let grid_h = (rows as f32) * tile_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
    ctl_h + ROW_GAP + chart_h + ROW_GAP + portrait_pipe_h + grid_h
}

/// Draws Tab 4 (`Stats`) unconditionally inside the scrollable body: direct Floating Stats
/// Overlay selector (`set:stats_overlay:0..2`), `modal:diagnostics`, live FPS + RTT
/// `area_sparkline`, 5-stage `stacked_waterfall_bar`, real `stream_info` pipeline rows, and
/// dynamic 12 WS / 16 WebRTC telemetry tiles.
fn draw_tab_stats(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = start_y;
    let wide = w >= 580.0;
    let ctl_h = ctx.control_h();

    // 1. Direct Floating Stats Overlay selector (`set:stats_overlay:0..2`) + Diagnostics Export.
    {
        let mode = ctx.state.stats_overlay.mode;
        let items: [(&str, Option<&str>, &str, bool); 4] = [
            (
                "set:stats_overlay:0",
                None,
                "HUD Off",
                mode == StatsOverlayMode::Off,
            ),
            (
                "set:stats_overlay:1",
                None,
                "Strip",
                mode == StatsOverlayMode::CompactStrip,
            ),
            (
                "set:stats_overlay:2",
                None,
                "Full",
                mode == StatsOverlayMode::FullPanel,
            ),
            ("modal:diagnostics", Some(icon::INFO), "Diagnostics", false),
        ];
        let item_w = ((w - TIGHT_GAP * 3.0) / 4.0)
            .max(MIN_TOUCH_PX.min(w))
            .min(w);
        for (idx, &(id, glyph, lbl, active)) in items.iter().enumerate() {
            let bx = x + (idx as f32) * (item_w + TIGHT_GAP);
            if bx + item_w > x + w + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                parent_bg,
                CeramicBtn {
                    id,
                    role: if id.starts_with("modal:") {
                        ElementRole::Button
                    } else {
                        ElementRole::Chip
                    },
                    icon: if item_w >= 86.0 { glyph } else { None },
                    label: lbl,
                    rect: [bx, y, item_w, ctl_h],
                    active,
                    gradient_active: active,
                    danger: false,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
        y += ctl_h + ROW_GAP;
    }

    // 2. Visual Band: Live FPS + RTT Area Sparklines & 5-stage Waterfall + Real `stream_info`.
    let chart_h = 124.0;
    {
        let spark_w = if wide { w * 0.60 } else { w };
        let chart_rect = [x, y, spark_w, chart_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, chart_rect, 16.0);
        let fg = best_ink(card_bg, ctx.palette);
        let amber_ink = wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette);
        let sky_ink = wcag_accent_ink(ctx.theme.sky, card_bg, ctx.palette);

        let fps = current_fps(ctx.state);
        let rtt = ctx
            .state
            .telemetry
            .latest()
            .map_or(ctx.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
        let stages = ctx.state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms.max(0.0)).sum();
        let readout = format!("{fps:.0} FPS | {rtt:.1} ms RTT | {total_ms:.1} ms pipeline");

        let pad = 9.0;
        let ix = chart_rect[0] + pad;
        let iw = (chart_rect[2] - pad * 2.0).max(20.0);
        let hbox = [ix, chart_rect[1] + pad, iw, 15.0];
        let fit_head = canvas.fit_text_face(Face::MonoBold, 11.0, &readout, iw);
        let _ = canvas.text_clipped_face(
            hbox,
            11.0,
            Face::MonoBold,
            amber_ink,
            TextAlign::Left,
            &fit_head,
        );

        let spark_top = chart_rect[1] + pad + 19.0;
        let wf_reserve = 22.0;
        let spark_h = (chart_rect[1] + chart_rect[3] - pad - wf_reserve - spark_top).max(18.0);

        let fps_series = ctx.state.telemetry.fps_series();
        let rtt_series = ctx.state.telemetry.latency_series();

        if iw >= 240.0 {
            let half = (iw - GAP) * 0.5;
            let fps_rect = [ix, spark_top, half, spark_h];
            let rtt_rect = [ix + half + GAP, spark_top, half, spark_h];
            if !fps_series.is_empty() {
                let max_fps = fps_series
                    .iter()
                    .copied()
                    .fold(60.0_f32, f32::max)
                    .max(30.0);
                canvas.area_sparkline(
                    fps_rect,
                    &fps_series,
                    max_fps,
                    ctx.theme.accent_hi,
                    ctx.theme.accent_hi.with_alpha(92),
                );
            } else {
                canvas.area_sparkline(
                    fps_rect,
                    &[fps.max(1.0)],
                    60.0,
                    ctx.theme.accent_hi,
                    ctx.theme.accent_hi.with_alpha(92),
                );
            }

            if !rtt_series.is_empty() {
                let max_rtt = rtt_series
                    .iter()
                    .copied()
                    .fold(25.0_f32, f32::max)
                    .max(10.0);
                canvas.area_sparkline(
                    rtt_rect,
                    &rtt_series,
                    max_rtt,
                    ctx.theme.sky,
                    ctx.theme.sky.with_alpha(86),
                );
            } else {
                canvas.area_sparkline(
                    rtt_rect,
                    &[rtt.max(1.0)],
                    25.0,
                    ctx.theme.sky,
                    ctx.theme.sky.with_alpha(86),
                );
            }
            let rtt_tag = format!("RTT {rtt:.1} ms");
            let fit_r = canvas.fit_text_face(Face::Mono, 9.0, &rtt_tag, half);
            let _ = canvas.text_clipped_face(
                [rtt_rect[0], rtt_rect[1], half, 12.0],
                9.0,
                Face::Mono,
                sky_ink,
                TextAlign::Right,
                &fit_r,
            );
        } else {
            let fps_rect = [ix, spark_top, iw, spark_h];
            let max_fps = fps_series
                .iter()
                .copied()
                .fold(60.0_f32, f32::max)
                .max(30.0);
            if !fps_series.is_empty() {
                canvas.area_sparkline(
                    fps_rect,
                    &fps_series,
                    max_fps,
                    ctx.theme.accent_hi,
                    ctx.theme.accent_hi.with_alpha(92),
                );
            } else {
                canvas.area_sparkline(
                    fps_rect,
                    &[fps.max(1.0)],
                    60.0,
                    ctx.theme.accent_hi,
                    ctx.theme.accent_hi.with_alpha(92),
                );
            }
        }

        let segs = [
            (stages[0].duration_ms, ctx.theme.sky),
            (stages[1].duration_ms, ctx.theme.accent_hi),
            (stages[2].duration_ms, ctx.theme.amber),
            (stages[3].duration_ms, ctx.theme.jade),
            (stages[4].duration_ms, ctx.palette.text_secondary),
        ];
        let wf_y = chart_rect[1] + chart_rect[3] - pad - 18.0;
        ui_kit::stacked_waterfall_bar(canvas, [ix, wf_y, iw, 7.0], &segs, 3.5);
        let wf_lbl = format!(
            "Cap {:.1} | Enc {:.1} | Wire {:.1} | Dec {:.1} | Pres {:.1}",
            stages[0].duration_ms,
            stages[1].duration_ms,
            stages[2].duration_ms,
            stages[3].duration_ms,
            stages[4].duration_ms,
        );
        let fit_w = canvas.fit_text_face(Face::Mono, 9.0, &wf_lbl, iw);
        let _ = canvas.text_clipped_face(
            [ix, wf_y + 9.0, iw, 11.0],
            9.0,
            Face::Mono,
            secondary_ink(card_bg, ctx.palette),
            TextAlign::Left,
            &fit_w,
        );

        canvas.tag_element(
            "stats_sparkline",
            ElementRole::Chart,
            &readout,
            chart_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );

        // Right-side real `state.stream_info` pipeline rows on wide viewports.
        if wide {
            let info_x = x + spark_w + ROW_GAP;
            let info_w = (w - spark_w - ROW_GAP).max(80.0);
            draw_stream_pipeline_card(canvas, ctx, parent_bg, [info_x, y, info_w, chart_h]);
        }

        y += chart_h + ROW_GAP;
    }

    // Portrait `stream_info` card rendered unconditionally below sparklines.
    if !wide {
        draw_stream_pipeline_card(canvas, ctx, parent_bg, [x, y, w, 96.0]);
        y += 96.0 + ROW_GAP;
    }

    // 3. Dynamic 12 WebSockets / 16 WebRTC Telemetry Tile Grid.
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    let cols: usize = if w >= 600.0 {
        4
    } else if w >= 400.0 {
        3
    } else if w >= 160.0 {
        2
    } else {
        1
    };
    let tile_h = 46.0;
    let tile_w = ((w - TIGHT_GAP * ((cols - 1) as f32)) / (cols as f32)).max(24.0);
    let rows = tiles.len().div_ceil(cols);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ty = y + (row as f32) * (tile_h + TIGHT_GAP);
        let tx = x + (col as f32) * (tile_w + TIGHT_GAP);
        let tile_rect = [tx, ty, tile_w, tile_h];
        let tile_bg = ctx.theme.card_top.blend_over(parent_bg);
        let fg = best_ink(tile_bg, ctx.palette);
        let val_fg = if tile.warn {
            wcag_accent_ink(ctx.theme.amber, tile_bg, ctx.palette)
        } else {
            fg
        };

        canvas.rounded_rect(tile_rect, 11.0, ctx.theme.card_top);
        canvas.outline(
            tile_rect,
            11.0,
            1.0,
            if tile.warn {
                ctx.theme.amber
            } else {
                ctx.palette.border_subtle
            },
        );

        let lbl = ctx.translator.tl(tile.label_key);
        let val = if tile.unit.is_empty() {
            tile.value.clone()
        } else {
            format!("{} {}", tile.value, tile.unit)
        };
        let top_box = [tx + 8.0, ty + 4.0, (tile_w - 16.0).max(12.0), 14.0];
        let bot_box = [
            tx + 8.0,
            ty + tile_h - 19.0,
            (tile_w - 16.0).max(12.0),
            15.0,
        ];
        let fit_lbl = canvas.fit_text_face(Face::Regular, 9.5, &lbl, top_box[2]);
        let fit_val = canvas.fit_text_face(Face::MonoBold, 11.5, &val, bot_box[2]);

        let _ = canvas.text_clipped_face(
            top_box,
            9.5,
            Face::Regular,
            secondary_ink(tile_bg, ctx.palette),
            TextAlign::Left,
            &fit_lbl,
        );
        let _ = canvas.text_clipped_face(
            bot_box,
            11.5,
            Face::MonoBold,
            val_fg,
            TextAlign::Left,
            &fit_val,
        );
        canvas.tag_element(
            &format!("stat:{}", tile.key),
            ElementRole::Label,
            &format!("{lbl}: {val}"),
            tile_rect,
            false,
            false,
            Some(val_fg),
            Some(tile_bg),
        );
    }

    let grid_h = (rows as f32) * tile_h + (rows.saturating_sub(1) as f32) * TIGHT_GAP;
    (y - start_y) + grid_h
}

/// Renders real `state.stream_info` pipeline rows (Capture/Backend, Encoder, Decoder, GPU/Res).
fn draw_stream_pipeline_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, rect, 16.0);
    let pad = 9.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let mut y = rect[1] + pad;
    let info = &ctx.state.stream_info;

    let zc_tag = if info.zero_copy {
        Some((
            "ZERO-COPY",
            wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette),
        ))
    } else {
        None
    };
    ui_kit::section_kicker(
        canvas,
        [ix, y, iw, 14.0],
        "STREAM PIPELINE",
        zc_tag,
        secondary_ink(card_bg, ctx.palette),
    );
    y += 18.0;

    let capture_val = match (info.backend.trim(), info.capture.trim()) {
        ("", "") => "Auto".to_owned(),
        (b, "") => b.to_owned(),
        ("", c) => c.to_owned(),
        (b, c) => format!("{b} / {c}"),
    };
    let enc_val = if info.encoder_name.trim().is_empty() {
        let cond = conditional_ctx(ctx.state);
        encoder_short_label(&active_encoder_value(ctx.state, &cond)).to_owned()
    } else if info.hardware_encode {
        format!("{} (HW)", info.encoder_name.trim())
    } else {
        format!("{} (SW)", info.encoder_name.trim())
    };
    let dec_val = if info.decoder_name.trim().is_empty() {
        "Auto".to_owned()
    } else if info.hardware_decode {
        format!("{} (HW)", info.decoder_name.trim())
    } else {
        format!("{} (SW)", info.decoder_name.trim())
    };
    let gpu_val = if !info.gpu_name.trim().is_empty() {
        info.gpu_name.trim().to_owned()
    } else if !info.resolution_label.trim().is_empty() {
        info.resolution_label.trim().to_owned()
    } else {
        format!(
            "{}x{}",
            ctx.state.snapshot.telemetry.width.max(1280),
            ctx.state.snapshot.telemetry.height.max(720)
        )
    };

    let rows = [
        ("Capture", capture_val),
        ("Encoder", enc_val),
        ("Decoder", dec_val),
        ("Output", gpu_val),
    ];
    let avail_h = (rect[1] + rect[3] - pad - y).max(16.0);
    let row_h = (avail_h / (rows.len() as f32)).clamp(15.0, 22.0);
    let fg = best_ink(card_bg, ctx.palette);
    let sub = secondary_ink(card_bg, ctx.palette);
    let k_w = 56.0_f32.min(iw * 0.35);
    let v_w = (iw - k_w - 6.0).max(20.0);

    for (key, val) in rows {
        if y + 14.0 > rect[1] + rect[3] - pad + 0.5 {
            break;
        }
        let fit_k = canvas.fit_text_face(Face::Regular, 10.0, key, k_w);
        let fit_v = canvas.fit_text_face(Face::MonoBold, 10.0, &val, v_w);
        let _ = canvas.text_clipped_face(
            [ix, y, k_w, row_h],
            10.0,
            Face::Regular,
            sub,
            TextAlign::Left,
            &fit_k,
        );
        let _ = canvas.text_clipped_face(
            [ix + k_w + 6.0, y, v_w, row_h],
            10.0,
            Face::MonoBold,
            fg,
            TextAlign::Right,
            &fit_v,
        );
        y += row_h;
    }

    canvas.tag_element(
        "stats_pipeline_info",
        ElementRole::Label,
        &format!("Pipeline: {}/{}", info.encoder_name, info.decoder_name),
        rect,
        false,
        false,
        Some(fg),
        Some(card_bg),
    );
}

/// Renders a 1- or 2-column grid of animated boolean toggle switches (`(id, setting_key, label)`)
/// unconditionally and returns its total vertical height.
fn draw_toggle_switch_grid(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    switches: &[(&str, &str, &str)],
) -> f32 {
    let row_h = ctx.control_h();
    if switches.is_empty() {
        return 0.0;
    }
    let cols: usize = if w >= 540.0 { 2 } else { 1 };
    let col_w = (w - GAP * ((cols - 1) as f32)) / (cols as f32);
    let rows = switches.len().div_ceil(cols);
    let cond = conditional_ctx(ctx.state);

    for (idx, &(id, key, label)) in switches.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let y = start_y + (row as f32) * (row_h + ROW_GAP);
        let sx = x + (col as f32) * (col_w + GAP);
        let on = setting_bool(ctx.state, &cond, key, false);
        draw_compact_toggle_chip(
            canvas,
            ctx,
            parent_bg,
            ToggleChipSpec {
                id,
                motion_key: key,
                label,
                on,
                rect: [sx, y, col_w, row_h],
                focused: ctx.focused_id == Some(id),
            },
        );
    }

    (rows as f32) * row_h + (rows.saturating_sub(1) as f32) * ROW_GAP
}

/// Draws a ceramic container card with subtle vertical gradient, 1px top specular hairline, and
/// crisp border, returning its opaque blended interior color.
fn draw_ceramic_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    radius: f32,
) -> Color {
    canvas.grad_v(rect, radius, ctx.theme.card_top, ctx.theme.card_bot);
    if ctx.theme.specular_alpha > 0 {
        let max_inset = (rect[2] * 0.25).max(0.0);
        let inset = radius.min(max_inset);
        let lw = (rect[2] - inset * 2.0).max(0.0);
        if lw > 1.0 {
            canvas.hairline_h(
                rect[0] + inset,
                rect[1] + 1.0,
                lw,
                Color::rgba(255, 255, 255, ctx.theme.specular_alpha / 2),
            );
        }
    }
    canvas.outline(rect, radius, 1.0, ctx.palette.border_subtle);
    ctx.theme
        .card_top
        .lerp(ctx.theme.card_bot, 0.5)
        .blend_over(parent_bg)
}

/// Parameters for a header-bar icon/label pill button.
struct HeaderPill<'a> {
    id: &'a str,
    icon: &'a str,
    label: &'a str,
    accessible: &'a str,
    rect: [f32; 4],
    focused: bool,
}

/// Draws a compact rounded pill button in the header bar with hover glow.
fn draw_header_pill(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    pill: HeaderPill<'_>,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(pill.id);
    let fill = ctx.apply_hover_fill(ctx.theme.card_top, hover_t);
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if ctx.is_gpu {
        if pill.focused {
            canvas.focus_glow(
                pill.rect,
                radius,
                7.0,
                ctx.palette.focus_halo.with_alpha(120),
            );
        } else {
            ctx.emit_hover_glow(canvas, pill.rect, radius, hover_t);
        }
    }
    canvas.rounded_rect(pill.rect, radius, fill);
    canvas.outline(
        pill.rect,
        radius,
        if pill.focused { 2.0 } else { 1.0 },
        if pill.focused {
            ctx.palette.focus_halo
        } else if hover_t > 0.1 {
            ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.55)
        } else {
            ctx.palette.border_subtle
        },
    );

    if pill.label.is_empty() {
        canvas.icon(pill.rect, 16.5, pill.icon, fg);
    } else {
        let icon_box = [
            pill.rect[0] + 10.0,
            pill.rect[1] + (pill.rect[3] - 18.0) * 0.5,
            16.0,
            18.0,
        ];
        canvas.icon(icon_box, 15.0, pill.icon, fg);
        let tx = icon_box[0] + icon_box[2] + 5.0;
        let tbox = [
            tx,
            pill.rect[1] + 5.0,
            (pill.rect[0] + pill.rect[2] - tx - 8.0).max(12.0),
            pill.rect[3] - 10.0,
        ];
        let fit = canvas.fit_text_face(Face::Bold, 11.5, pill.label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, 11.5, Face::Bold, fg, TextAlign::Left, &fit);
    }

    canvas.tag_element(
        pill.id,
        ElementRole::Button,
        pill.accessible,
        pill.rect,
        pill.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters for a dropdown trigger button (`dropdown:open:<key>`).
struct DropdownTriggerSpec<'a> {
    id: &'a str,
    label: &'a str,
    value: &'a str,
    rect: [f32; 4],
    focused: bool,
}

/// Draws a ceramic dropdown trigger showing a label, current value badge, and chevron-down icon.
fn draw_dropdown_trigger(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    spec: DropdownTriggerSpec<'_>,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(spec.id);
    let fill = ctx.apply_hover_fill(ctx.palette.surface_2, hover_t);
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);
    let amber_ink = wcag_accent_ink(ctx.theme.amber, bg_solid, ctx.palette);

    if ctx.is_gpu {
        if spec.focused {
            canvas.focus_glow(
                spec.rect,
                radius,
                7.0,
                ctx.palette.focus_halo.with_alpha(120),
            );
        } else {
            ctx.emit_hover_glow(canvas, spec.rect, radius, hover_t);
        }
    }
    canvas.rounded_rect(spec.rect, radius, fill);
    canvas.outline(
        spec.rect,
        radius,
        if spec.focused { 2.0 } else { 1.0 },
        if spec.focused {
            ctx.palette.focus_halo
        } else if hover_t > 0.1 {
            ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.55)
        } else {
            ctx.palette.border_subtle
        },
    );

    let chev_w = 18.0;
    let chev_x = spec.rect[0] + spec.rect[2] - chev_w - 6.0;
    canvas.icon(
        [
            chev_x,
            spec.rect[1] + (spec.rect[3] - 16.0) * 0.5,
            chev_w,
            16.0,
        ],
        13.0,
        icon::CHEVRON_DOWN,
        secondary_ink(bg_solid, ctx.palette),
    );

    let inner_w = (chev_x - spec.rect[0] - 12.0).max(20.0);
    if inner_w >= 120.0 {
        let lbl_w = (inner_w * 0.44).clamp(44.0, 92.0);
        let val_w = (inner_w - lbl_w - 6.0).max(20.0);
        let fit_l = canvas.fit_text_face(Face::Regular, 11.0, spec.label, lbl_w);
        let fit_v = canvas.fit_text_face(Face::MonoBold, 11.0, spec.value, val_w);
        let _ = canvas.text_clipped_face(
            [
                spec.rect[0] + 10.0,
                spec.rect[1] + 6.0,
                lbl_w,
                spec.rect[3] - 12.0,
            ],
            11.0,
            Face::Regular,
            secondary_ink(bg_solid, ctx.palette),
            TextAlign::Left,
            &fit_l,
        );
        let _ = canvas.text_clipped_face(
            [
                spec.rect[0] + 10.0 + lbl_w + 6.0,
                spec.rect[1] + 6.0,
                val_w,
                spec.rect[3] - 12.0,
            ],
            11.0,
            Face::MonoBold,
            amber_ink,
            TextAlign::Right,
            &fit_v,
        );
    } else {
        let fit_v = canvas.fit_text_face(Face::Bold, 11.0, spec.value, inner_w);
        let _ = canvas.text_clipped_face(
            [
                spec.rect[0] + 9.0,
                spec.rect[1] + 6.0,
                inner_w,
                spec.rect[3] - 12.0,
            ],
            11.0,
            Face::Bold,
            fg,
            TextAlign::Left,
            &fit_v,
        );
    }

    canvas.tag_element(
        spec.id,
        ElementRole::Chip,
        &format!("{}: {}", spec.label, spec.value),
        spec.rect,
        spec.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters for an animated compact toggle chip.
struct ToggleChipSpec<'a> {
    id: &'a str,
    motion_key: &'a str,
    label: &'a str,
    on: bool,
    rect: [f32; 4],
    focused: bool,
}

/// Draws a compact horizontal toggle chip containing a label and [`ui_kit::toggle_switch_animated`].
fn draw_compact_toggle_chip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    spec: ToggleChipSpec<'_>,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(spec.id);
    let base_fill = if spec.on {
        ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
    } else {
        ctx.palette.surface_2
    };
    let fill = ctx.apply_hover_fill(base_fill, hover_t);
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if ctx.is_gpu {
        if spec.focused {
            canvas.focus_glow(
                spec.rect,
                radius,
                7.0,
                ctx.palette.focus_halo.with_alpha(120),
            );
        } else {
            ctx.emit_hover_glow(canvas, spec.rect, radius, hover_t);
        }
    }
    canvas.rounded_rect(spec.rect, radius, fill);
    let border = if spec.focused {
        ctx.palette.focus_halo
    } else if spec.on {
        ctx.palette.accent
    } else if hover_t > 0.1 {
        ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.5)
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(
        spec.rect,
        radius,
        if spec.focused { 2.0 } else { 1.0 },
        border,
    );

    let sw_w = if spec.rect[2] < 104.0 { 28.0 } else { 34.0 };
    let sw_h = 18.0;
    let sw_rect = [
        spec.rect[0] + spec.rect[2] - sw_w - 8.0,
        spec.rect[1] + (spec.rect[3] - sw_h) * 0.5,
        sw_w,
        sw_h,
    ];
    let tbox = [
        spec.rect[0] + 9.0,
        spec.rect[1] + 6.0,
        (sw_rect[0] - spec.rect[0] - 12.0).max(16.0),
        spec.rect[3] - 12.0,
    ];
    let font_sz = if spec.rect[2] < 104.0 { 10.5 } else { 11.5 };
    let fit = canvas.fit_text_face(Face::Bold, font_sz, spec.label, tbox[2]);
    let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Left, &fit);

    let slide_t = ctx.toggle_slide(spec.motion_key, spec.on);
    ui_kit::toggle_switch_animated(
        canvas,
        sw_rect,
        slide_t,
        ctx.theme.accent_hi,
        ctx.theme.amber,
        ctx.theme.trough,
        spec.focused && ctx.is_gpu,
        hover_t > 0.1,
    );

    canvas.tag_element(
        spec.id,
        ElementRole::Toggle,
        &format!("{}: {}", spec.label, if spec.on { "ON" } else { "OFF" }),
        spec.rect,
        spec.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters for a media pipeline toggle card.
struct PipelineCardSpec<'a> {
    id: &'a str,
    motion_key: &'a str,
    glyph: &'a str,
    label: &'a str,
    active: bool,
    rect: [f32; 4],
    focused: bool,
}

/// Draws a media pipeline toggle card (Audio / Microphone / Webcam) with Phosphor icon and
/// [`ui_kit::toggle_switch_animated`].
fn draw_pipeline_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    spec: PipelineCardSpec<'_>,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(spec.id);
    let base_fill = if spec.active {
        ctx.theme.jade_soft.blend_over(ctx.theme.card_top)
    } else {
        ctx.palette.surface_2
    };
    let fill = ctx.apply_hover_fill(base_fill, hover_t);
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if ctx.is_gpu {
        if spec.focused || spec.active {
            let glow = if spec.focused {
                ctx.palette.focus_halo.with_alpha(120)
            } else {
                ctx.theme.jade.with_alpha(70)
            };
            canvas.focus_glow(spec.rect, radius, 6.0, glow);
        } else {
            ctx.emit_hover_glow(canvas, spec.rect, radius, hover_t);
        }
    }
    canvas.rounded_rect(spec.rect, radius, fill);
    canvas.outline(
        spec.rect,
        radius,
        if spec.focused { 2.0 } else { 1.0 },
        if spec.focused {
            ctx.palette.focus_halo
        } else if spec.active {
            ctx.theme.jade
        } else {
            ctx.palette.border_subtle
        },
    );

    let show_switch = spec.rect[2] >= 126.0;
    let icon_col = if spec.active {
        wcag_accent_ink(ctx.theme.jade, bg_solid, ctx.palette)
    } else {
        secondary_ink(bg_solid, ctx.palette)
    };
    let icon_box = [
        spec.rect[0] + 10.0,
        spec.rect[1] + (spec.rect[3] - 18.0) * 0.5,
        18.0,
        18.0,
    ];
    canvas.icon(icon_box, 16.0, spec.glyph, icon_col);

    let sw_reserve = if show_switch { 42.0 } else { 8.0 };
    let tx = icon_box[0] + icon_box[2] + 6.0;
    let tbox = [
        tx,
        spec.rect[1] + 6.0,
        (spec.rect[0] + spec.rect[2] - tx - sw_reserve).max(16.0),
        spec.rect[3] - 12.0,
    ];
    let fit = canvas.fit_text_face(Face::Bold, 11.5, spec.label, tbox[2]);
    let _ = canvas.text_clipped_face(tbox, 11.5, Face::Bold, fg, TextAlign::Left, &fit);

    if show_switch {
        let sw_rect = [
            spec.rect[0] + spec.rect[2] - 38.0,
            spec.rect[1] + (spec.rect[3] - 18.0) * 0.5,
            30.0,
            18.0,
        ];
        let slide_t = ctx.toggle_slide(spec.motion_key, spec.active);
        ui_kit::toggle_switch_animated(
            canvas,
            sw_rect,
            slide_t,
            ctx.theme.jade,
            ctx.theme.sky,
            ctx.theme.trough,
            spec.focused && ctx.is_gpu,
            hover_t > 0.1,
        );
    }

    canvas.tag_element(
        spec.id,
        ElementRole::Toggle,
        &format!("{}: {}", spec.label, if spec.active { "ON" } else { "OFF" }),
        spec.rect,
        spec.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters describing one interactive ceramic button or chip.
struct CeramicBtn<'a> {
    id: &'a str,
    role: ElementRole,
    icon: Option<&'a str>,
    label: &'a str,
    rect: [f32; 4],
    active: bool,
    gradient_active: bool,
    danger: bool,
    focused: bool,
}

/// Draws a single ceramic button/chip with optional Phosphor icon, gradient active state, hover
/// glow, WCAG-verified contrast, and GPU focus halo.
fn draw_ceramic_button(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    btn: CeramicBtn<'_>,
) {
    let radius = 12.0;
    let hover_t = ctx.hover(btn.id);
    let (bg_solid, fg) = if btn.gradient_active && !btn.danger {
        let hi = ctx.apply_hover_fill(ctx.theme.accent_hi, hover_t);
        let lo = ctx.apply_hover_fill(ctx.theme.accent_lo, hover_t);
        let mid = hi.lerp(lo, 0.5);
        if ctx.is_gpu {
            canvas.focus_glow(
                btn.rect,
                radius,
                9.0 + hover_t * 3.0,
                if btn.focused {
                    ctx.palette.focus_halo.with_alpha(140)
                } else {
                    ctx.theme.accent_hi.with_alpha(96)
                },
            );
        }
        canvas.grad_h(btn.rect, radius, hi, lo);
        if btn.focused {
            canvas.outline(btn.rect, radius, 2.0, Color::WHITE);
        }
        (mid, contrast_on_accent(mid))
    } else {
        let base_fill = if btn.danger {
            ctx.theme.crimson_soft.blend_over(ctx.theme.card_top)
        } else if btn.active {
            ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
        } else {
            ctx.theme.card_top
        };
        let fill = ctx.apply_hover_fill(base_fill, hover_t);
        let solid = fill.blend_over(parent_bg);
        if ctx.is_gpu {
            if btn.focused {
                canvas.focus_glow(
                    btn.rect,
                    radius,
                    7.0,
                    ctx.palette.focus_halo.with_alpha(120),
                );
            } else {
                ctx.emit_hover_glow(canvas, btn.rect, radius, hover_t);
            }
        }
        canvas.rounded_rect(btn.rect, radius, fill);
        let border = if btn.focused {
            ctx.palette.focus_halo
        } else if btn.danger {
            ctx.theme.crimson
        } else if btn.active {
            ctx.palette.accent
        } else if hover_t > 0.1 {
            ui_kit::lerp_color(ctx.palette.border_subtle, ctx.theme.amber, hover_t * 0.55)
        } else {
            ctx.palette.border_subtle
        };
        canvas.outline(
            btn.rect,
            radius,
            if btn.focused { 2.0 } else { 1.0 },
            border,
        );
        let ink = if btn.danger {
            wcag_accent_ink(ctx.theme.crimson, solid, ctx.palette)
        } else {
            best_ink(solid, ctx.palette)
        };
        (solid, ink)
    };

    let font_sz = if btn.rect[2] < 76.0 { 10.5 } else { 11.5 };
    if btn.label.is_empty() {
        if let Some(glyph) = btn.icon {
            canvas.icon(btn.rect, 17.0, glyph, fg);
        }
    } else if let Some(glyph) = btn.icon
        && btn.rect[2] >= 64.0
    {
        let icon_w = 15.0;
        let gap = 5.0;
        let fit = canvas.fit_text_face(
            Face::Bold,
            font_sz,
            btn.label,
            (btn.rect[2] - 14.0 - icon_w - gap).max(8.0),
        );
        let text_w = canvas.measure_text_face(Face::Bold, font_sz, &fit).0;
        let total_w = icon_w + gap + text_w;
        let start_x = btn.rect[0] + ((btn.rect[2] - total_w) * 0.5).max(7.0);
        canvas.icon(
            [
                start_x,
                btn.rect[1] + (btn.rect[3] - 18.0) * 0.5,
                icon_w,
                18.0,
            ],
            14.5,
            glyph,
            fg,
        );
        let tbox = [
            start_x + icon_w + gap,
            btn.rect[1] + 5.0,
            (btn.rect[0] + btn.rect[2] - (start_x + icon_w + gap) - 6.0).max(8.0),
            btn.rect[3] - 10.0,
        ];
        let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Left, &fit);
    } else {
        let tbox = [
            btn.rect[0] + 6.0,
            btn.rect[1] + 5.0,
            (btn.rect[2] - 12.0).max(8.0),
            btn.rect[3] - 10.0,
        ];
        let fit = canvas.fit_text_face(Face::Bold, font_sz, btn.label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Center, &fit);
    }

    let accessible = if btn.label.is_empty() {
        btn.id
    } else {
        btn.label
    };
    canvas.tag_element(
        btn.id,
        btn.role,
        accessible,
        btn.rect,
        btn.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Returns the semantic element ID for switching to `shell`.
fn shell_button_id(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "shell:tactile",
        UiShellId::Aura => "shell:aura",
        UiShellId::Vector01 => "shell:vector01",
        UiShellId::Pulse => "shell:pulse",
    }
}

/// Returns the localized short name of `shell` for the Appearance Theme Switcher row.
fn shell_display_name(shell: UiShellId, translator: &Translator) -> String {
    let key = match shell {
        UiShellId::Tactile => "shell.tactile",
        UiShellId::Aura => "shell.aura",
        UiShellId::Vector01 => "shell.vector01",
        UiShellId::Pulse => "shell.pulse",
    };
    translator.tl(key)
}

/// Picks a concise tab label that uses English short names or localized `Translator` lookups.
fn terse_tab_label(translator: &Translator, en_short: &str, key: &str) -> String {
    if translator.locale() == Locale::En {
        en_short.to_owned()
    } else {
        translator.tl(key)
    }
}

/// Formats `secs` as `MM:SS`.
fn format_elapsed(secs: u32) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{m:02}:{s:02}")
}

/// Returns the latest observed stream FPS (falling back to snapshot telemetry).
fn current_fps(state: &UiState) -> f32 {
    state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps)
        .max(0.0)
}

/// Resolves the active encoder identifier string from `state`.
fn active_encoder_value(state: &UiState, cond: &ConditionalContext) -> String {
    state
        .settings
        .resolve("encoder", cond)
        .value
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("h264enc")
        .to_ascii_lowercase()
}

/// Maps a canonical Selkies encoder identifier to a concise human-readable chip label.
fn encoder_short_label(enc: &str) -> &str {
    let lower = enc.trim();
    if lower.eq_ignore_ascii_case("h264enc") || lower.eq_ignore_ascii_case("x264enc") {
        "H.264"
    } else if lower.eq_ignore_ascii_case("h265enc") || lower.eq_ignore_ascii_case("hevc") {
        "H.265"
    } else if lower.eq_ignore_ascii_case("vp8enc") {
        "VP8"
    } else if lower.eq_ignore_ascii_case("vp9enc") {
        "VP9"
    } else if lower.eq_ignore_ascii_case("av1enc") {
        "AV1"
    } else if lower.eq_ignore_ascii_case("jpeg") {
        "JPEG"
    } else {
        lower
    }
}

/// Returns `true` when resolved encoder `active` corresponds to candidate `enc`.
fn encoder_matches(active: &str, enc: &str) -> bool {
    if active.eq_ignore_ascii_case(enc) {
        return true;
    }
    (active.eq_ignore_ascii_case("x264enc") && enc.eq_ignore_ascii_case("h264enc"))
        || (active.eq_ignore_ascii_case("h264enc") && enc.eq_ignore_ascii_case("x264enc"))
}

/// Resolves the active audio device display label from enumerated `devices` and `selected_id`.
fn selected_audio_device_label(
    devices: &[crate::state::AudioDeviceEntry],
    selected_id: &str,
) -> String {
    if selected_id.is_empty() || selected_id == "default" {
        return "System Default".to_owned();
    }
    devices
        .iter()
        .find(|d| d.id == selected_id)
        .map(|d| {
            if d.label.trim().is_empty() {
                d.id.clone()
            } else {
                d.label.clone()
            }
        })
        .unwrap_or_else(|| selected_id.to_owned())
}

/// Builds the live monospaced stream subtitle displayed under `state.app_title()` in the header.
fn header_stream_subtitle(state: &UiState) -> String {
    let cond = conditional_ctx(state);
    let enc = active_encoder_value(state, &cond);
    let codec = encoder_short_label(&enc);
    let chroma = if setting_bool(state, &cond, "video_fullcolor", false) {
        "4:4:4"
    } else {
        "4:2:0"
    };
    let fps = current_fps(state).max(1.0);
    let kbps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.video_bitrate_kbps, |s| {
            s.video_bitrate_kbps
        })
        .max(100);
    let mbps = (kbps as f32) / 1000.0;
    let w = state.snapshot.telemetry.width.max(1280);
    let h = state.snapshot.telemetry.height.max(720);
    format!("{codec} {chroma} | {fps:.0} fps | {mbps:.1} Mbps | {w}x{h}")
}

/// Formats a compact monospaced specification summary line for one [`QualityPreset`].
fn preset_spec_summary(preset: &QualityPreset, compact: bool) -> String {
    let mut parts = Vec::new();
    if preset.chroma_444 == Some(true) {
        parts.push("4:4:4".to_owned());
    } else if preset.ten_bit == Some(true) {
        parts.push("10-bit".to_owned());
    }
    if let Some(kbps) = preset.video_bitrate_kbps {
        if kbps >= 1_000 {
            parts.push(format!("{:.1}M", (kbps as f32) / 1_000.0));
        } else {
            parts.push(format!("{kbps}k"));
        }
    }
    if !compact && let Some(crf) = preset.crf {
        parts.push(format!("CRF {crf}"));
    }
    if let Some(fps) = preset.framerate {
        parts.push(format!("{fps} fps"));
    }
    if parts.is_empty() {
        preset.summary.clone()
    } else {
        parts.join(" | ")
    }
}

/// Maps connection status to a palette indicator color.
fn status_color(status: ConnectionStatus, palette: &ShellPalette) -> Color {
    match status {
        ConnectionStatus::Connected => palette.success,
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => palette.warning,
        ConnectionStatus::Failed => palette.danger,
        ConnectionStatus::Disconnected => palette.text_muted,
    }
}

/// Builds a [`ConditionalContext`] snapshot from `state`.
fn conditional_ctx(state: &UiState) -> ConditionalContext {
    ConditionalContext {
        width: state.snapshot.telemetry.width.max(1280),
        height: state.snapshot.telemetry.height.max(720),
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    }
}

/// Resolves a boolean setting value with `default` fallback.
fn setting_bool(state: &UiState, ctx: &ConditionalContext, key: &str, default: bool) -> bool {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_bool()
        .unwrap_or(default)
}

/// Resolves a numeric setting value with `default` fallback.
fn setting_f64(state: &UiState, ctx: &ConditionalContext, key: &str, default: f64) -> f64 {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_f64()
        .unwrap_or(default)
}

/// Selects WCAG AA (`>= 4.5`) primary foreground ink against opaque `bg`.
fn best_ink(bg: Color, palette: &ShellPalette) -> Color {
    if palette.text_primary.contrast_ratio(bg) >= 4.5 {
        return palette.text_primary;
    }
    if Color::WHITE.contrast_ratio(bg) >= Color::BLACK.contrast_ratio(bg) {
        Color::WHITE
    } else {
        Color::BLACK
    }
}

/// Selects WCAG-compliant secondary ink (`>= 4.5`, falling back to [`best_ink`]) against `bg`.
fn secondary_ink(bg: Color, palette: &ShellPalette) -> Color {
    if palette.text_secondary.contrast_ratio(bg) >= 4.5 {
        return palette.text_secondary;
    }
    best_ink(bg, palette)
}

/// Ensures an accent ink meets WCAG AA (`>= 4.5`) against `bg`, falling back to [`best_ink`].
fn wcag_accent_ink(accent: Color, bg: Color, palette: &ShellPalette) -> Color {
    if accent.contrast_ratio(bg) >= 4.5 {
        accent
    } else {
        best_ink(bg, palette)
    }
}

/// Picks crisp white or deep obsidian ink against an accent gradient fill (`>= 4.5` contrast).
fn contrast_on_accent(bg: Color) -> Color {
    if Color::WHITE.contrast_ratio(bg) >= 4.5 {
        return Color::WHITE;
    }
    let obsidian = Color::hex(0x120d10);
    if Color::WHITE.contrast_ratio(bg) >= obsidian.contrast_ratio(bg) {
        Color::WHITE
    } else {
        obsidian
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
    use crate::settings::ServerSettingState;
    use crate::state::GamepadSnapshot;
    use serde_json::json;

    #[test]
    fn zero_lints_and_full_reachability_across_all_presets_themes_states_and_tabs() {
        for dark in [true, false] {
            for preset in ViewportPreset::ALL {
                let mut ui = SelkiesUi::demo_desktop();
                ui.state.active_shell = UiShellId::Tactile;
                ui.state.snapshot.active_shell = UiShellId::Tactile;
                ui.state.theme_dark = dark;
                ui.metrics = preset.metrics();

                // Idle state: resting and hovered morphing activator cleanly inside safe_rect.
                ui.state.dashboard_open = false;
                ui.state.motion.open_spring.snap(0.0);
                for hovered in [false, true] {
                    ui.state.hovered_id = if hovered {
                        Some("activator".to_owned())
                    } else {
                        None
                    };
                    ui.state
                        .motion
                        .activator_hover
                        .snap(if hovered { 1.0 } else { 0.0 });
                    let idle_tree = ui.inspect();
                    let idle_lints = idle_tree.lints();
                    assert!(
                        idle_lints.is_empty(),
                        "tactile idle dark={dark} hovered={hovered} preset={preset:?} lints={idle_lints:?}"
                    );
                    let act = idle_tree
                        .find_id("activator")
                        .expect("idle activator element");
                    assert!(!act.label.to_ascii_uppercase().contains("TACTILE"));
                    assert!(act.label.contains("Selkies"));
                    let idle_nav = ui.audit_nav();
                    assert_eq!(
                        idle_nav.reachable, idle_nav.total_interactive,
                        "tactile idle nav dark={dark} hovered={hovered} preset={preset:?}: {idle_nav:?}"
                    );
                    assert!(idle_nav.dead_ends.is_empty());
                }
                ui.state.hovered_id = None;
                ui.state.motion.activator_hover.snap(0.0);

                // Open state across all 5 tabs.
                ui.state.dashboard_open = true;
                ui.state.motion.open_spring.snap(1.0);
                for tab in 0..5 {
                    ui.state.active_tab = tab;
                    ui.state.motion.tab_spring.snap(tab as f32);
                    ui.focused_id = None;
                    let tree = ui.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "tactile tab={tab} dark={dark} preset={preset:?} lints={lints:?}"
                    );
                    let nav = ui.audit_nav();
                    assert!(
                        nav.total_interactive > 0,
                        "tab={tab} preset={preset:?} must expose interactive controls"
                    );
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "tactile nav unreachable tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                    assert!(
                        nav.dead_ends.is_empty(),
                        "tactile nav dead ends tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                    assert_eq!(
                        nav.direction_mismatches, 0,
                        "tactile nav mismatches tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn selkies_branding_direct_encoders_and_no_fake_mpris_card() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.snapshot.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        ui.state.motion.open_spring.snap(1.0);
        ui.state.active_tab = 0;

        let stream_tree = ui.inspect();
        let title = stream_tree
            .find_id("selkies_title")
            .expect("header title element");
        assert!(title.label.starts_with("Selkies"));
        assert!(!title.label.to_ascii_uppercase().contains("TACTILE"));

        // Apps and Files are promoted into the top Quick Action Strip on Tab 0 (1 click away).
        let apps_el = stream_tree
            .find_id("apps:open")
            .expect("Apps in top Quick Action Strip");
        let files_el = stream_tree
            .find_id("files:open")
            .expect("Files in top Quick Action Strip");
        assert_eq!(apps_el.region, Some(RegionKind::Chrome));
        assert_eq!(files_el.region, Some(RegionKind::Chrome));
        assert!(apps_el.label.contains("Catalog"));
        assert!(files_el.label.contains("Manager"));

        // Tab 3 (Tools) never duplicates apps:open or files:open when promoted in the Quick Strip.
        ui.state.active_tab = 3;
        let tools_tree = ui.inspect();
        assert!(tools_tree.lints().is_empty());
        assert_eq!(
            tools_tree
                .elements
                .iter()
                .filter(|e| e.id == "apps:open")
                .count(),
            1
        );
        assert_eq!(
            tools_tree
                .elements
                .iter()
                .filter(|e| e.id == "files:open")
                .count(),
            1
        );

        // Disabling both file upload and download hides files:open cleanly.
        ui.state.settings.set_server_setting(
            "file_transfers",
            ServerSettingState {
                value: json!([]),
                ..Default::default()
            },
        );
        let no_xfer_tree = ui.inspect();
        assert!(no_xfer_tree.find_id("files:open").is_none());
        assert!(no_xfer_tree.find_id("apps:open").is_some());
        assert!(no_xfer_tree.lints().is_empty());
        ui.state.settings.set_server_setting(
            "file_transfers",
            ServerSettingState {
                value: json!(["upload", "download"]),
                ..Default::default()
            },
        );
        ui.state.active_tab = 0;

        // Direct encoder chips exist for allowed encoders (no blind +1 cycling).
        assert!(stream_tree.find_id("set:encoder:h264enc").is_some());
        assert!(stream_tree.find_id("set:encoder:h265enc").is_some());
        assert!(stream_tree.find_id("set:encoder:vp9enc").is_some());
        assert!(stream_tree.find_id("control:video.encoder").is_none());

        // Dual-mode transport buttons are hidden unless enable_dual_mode=true.
        assert!(stream_tree.find_id("set:transport:websockets").is_none());
        ui.state.settings.set_server_setting(
            "enable_dual_mode",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        let dual_tree = ui.inspect();
        assert!(dual_tree.find_id("set:transport:websockets").is_some());
        assert!(dual_tree.find_id("set:transport:webrtc").is_some());

        // Audio tab omits MPRIS card when media_player is None, renders it when present.
        ui.state.active_tab = 2;
        ui.state.media_player = None;
        let audio_no_media = ui.inspect();
        assert!(audio_no_media.find_id("media:now_playing").is_none());
        assert!(audio_no_media.find_id("media:play").is_none());
        assert!(audio_no_media.find_id("media:pause").is_none());
        assert!(
            audio_no_media
                .find_id("dropdown:open:audio_output")
                .is_some()
        );
        assert!(
            audio_no_media
                .find_id("dropdown:open:audio_input")
                .is_some()
        );

        ui.state.media_player = Some(MediaPlayerInfo {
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
        let audio_with_media = ui.inspect();
        assert!(audio_with_media.find_id("media:now_playing").is_some());
        assert!(audio_with_media.find_id("media:pause").is_some());
        assert!(audio_with_media.find_id("media:previous").is_some());
        assert!(audio_with_media.find_id("media:next").is_some());
        assert!(audio_with_media.find_id("media:stop").is_some());
        assert!(audio_with_media.lints().is_empty());
    }

    #[test]
    fn respects_shell_policy_renderable_flags_and_platform_capability_gates() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.snapshot.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        ui.state.motion.open_spring.snap(1.0);

        // Web capabilities omit Seamless, Hub, and Pair QR; recording hidden without server enable.
        ui.state.active_tab = 1;
        let display_tree = ui.inspect();
        assert!(display_tree.find_id("mode:seamless").is_none());
        assert!(display_tree.find_id("recording:toggle").is_none());
        assert!(display_tree.find_id("display2:open_picker").is_none());
        assert!(display_tree.find_id("dropdown:open:scaling_dpi").is_some());
        assert!(display_tree.find_id("dropdown:open:resolution").is_some());

        // Enabling second_screen shows the prominent Multi-Monitor card on Display tab.
        ui.state.settings.set_server_setting(
            "second_screen",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        let multi_tree = ui.inspect();
        assert!(multi_tree.find_id("display2:open_picker").is_some());

        ui.state.active_tab = 3;
        ui.state.shell_policy = ShellPolicy::locked(UiShellId::Tactile);
        let locked_tools = ui.inspect();
        assert!(locked_tools.find_id("hub:open").is_none());
        assert!(locked_tools.find_id("modal:pair").is_none());
        assert!(locked_tools.find_id("shell:tactile").is_none());
        assert!(locked_tools.find_id("shell:aura").is_none());
        assert!(locked_tools.find_id("gamepad_empty_hint").is_some());

        // Live gamepad snapshot renders the live visualizer instead of the empty hint.
        ui.state.live_gamepads.push(GamepadSnapshot {
            index: 0,
            name: "DualSense".to_owned(),
            buttons: [0.0; 16],
            axes: [0.4, -0.3, 0.0, 0.0],
        });
        ui.state.snapshot.capabilities = ClientCapabilities::desktop_native();
        ui.state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        let unlocked_tools = ui.inspect();
        assert!(unlocked_tools.find_id("hub:open").is_some());
        assert!(unlocked_tools.find_id("modal:pair").is_some());
        assert!(unlocked_tools.find_id("shell:tactile").is_some());
        assert!(unlocked_tools.find_id("shell:aura").is_some());
        assert!(unlocked_tools.find_id("gamepad_live_visualizer").is_some());
        assert!(unlocked_tools.lints().is_empty());

        ui.state.active_tab = 1;
        let desktop_display = ui.inspect();
        assert!(desktop_display.find_id("mode:seamless").is_some());
    }

    #[test]
    fn renders_cleanly_on_gpu_and_cpu_targets_including_mid_animation() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        ui.metrics = ViewportPreset::Desktop720p.metrics();

        // Mid-open GPU animation frame renders cleanly without panics.
        ui.state.motion.open_spring.snap(0.45);
        let mid_gpu = ui.draw_gpu();
        assert!(!mid_gpu.is_empty());

        // Settled open GPU and CPU targets render cleanly.
        ui.state.motion.open_spring.snap(1.0);
        let gpu_frame = ui.draw_gpu();
        assert!(!gpu_frame.is_empty());

        let cpu_surface = ui.draw_cpu();
        assert!(cpu_surface.pixels.iter().any(|&b| b != 0));
    }

    #[test]
    fn secondary_display_extreme_viewports_and_all_four_activator_edges_have_zero_panics_and_zero_lints()
     {
        // 1. Secondary display (`#display2`) across all 5 tabs and both themes, including with
        //    video_toggle disabled so the stream channel slice is completely empty.
        for dark in [true, false] {
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.active_shell = UiShellId::Tactile;
            ui.state.snapshot.active_shell = UiShellId::Tactile;
            ui.state.theme_dark = dark;
            ui.metrics = ViewportPreset::Desktop1080p.metrics();
            ui.state.dashboard_open = true;
            ui.state.motion.open_spring.snap(1.0);

            // Measure primary Display tab height with second_screen enabled.
            ui.state.settings.set_server_setting(
                "second_screen",
                ServerSettingState {
                    value: json!(true),
                    ..Default::default()
                },
            );
            ui.state.active_tab = 1;
            let primary_tree = ui.inspect();
            let primary_h = primary_tree
                .regions
                .iter()
                .map(|r| r.rect[1] + r.rect[3])
                .fold(0.0_f32, f32::max)
                - primary_tree
                    .regions
                    .iter()
                    .map(|r| r.rect[1])
                    .fold(f32::INFINITY, f32::min);

            ui.state.is_secondary_display = true;
            ui.state.settings.set_server_setting(
                "video_toggle",
                ServerSettingState {
                    value: json!(false),
                    ..Default::default()
                },
            );
            for tab in 0..5 {
                ui.state.active_tab = tab;
                ui.state.motion.tab_spring.snap(tab as f32);
                let tree = ui.inspect();
                let lints = tree.lints();
                assert!(
                    lints.is_empty(),
                    "secondary display dark={dark} tab={tab} lints={lints:?}"
                );
                assert!(tree.find_id("display2:open_picker").is_none());
                assert!(tree.find_id("stream:audio").is_none());
                let gpu = ui.draw_gpu();
                assert!(!gpu.is_empty());
            }

            // Secondary Display tab must shrink tightly rather than keeping an empty void.
            ui.state.active_tab = 1;
            let sec_tree = ui.inspect();
            let sec_h = sec_tree
                .regions
                .iter()
                .map(|r| r.rect[1] + r.rect[3])
                .fold(0.0_f32, f32::max)
                - sec_tree
                    .regions
                    .iter()
                    .map(|r| r.rect[1])
                    .fold(f32::INFINITY, f32::min);
            assert!(
                sec_h < primary_h,
                "secondary display sheet height ({sec_h}) should tighten below primary ({primary_h})"
            );
        }

        // 2. Extreme viewports (1x1, 64x64, 200x120, 2560x1440, 3840x2160) in idle and open states.
        for &(w, h) in &[
            (1_u32, 1_u32),
            (64, 64),
            (200, 120),
            (2560, 1440),
            (3840, 2160),
        ] {
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.active_shell = UiShellId::Tactile;
            ui.state.snapshot.active_shell = UiShellId::Tactile;
            ui.metrics = DisplayMetrics {
                width: w,
                height: h,
                scale: 1.0,
                insets: [0.0; 4],
                touch: false,
                dark_mode: true,
            };

            // Idle resting and hovered.
            ui.state.dashboard_open = false;
            ui.state.motion.open_spring.snap(0.0);
            for hovered in [false, true] {
                ui.state.hovered_id = if hovered {
                    Some("activator".to_owned())
                } else {
                    None
                };
                ui.state
                    .motion
                    .activator_hover
                    .snap(if hovered { 1.0 } else { 0.0 });
                let tree = ui.inspect();
                assert!(
                    tree.lints().is_empty(),
                    "extreme idle {w}x{h} hovered={hovered} lints={:?}",
                    tree.lints()
                );
                let _ = ui.draw_gpu();
            }

            // Open across all 5 tabs.
            ui.state.hovered_id = None;
            ui.state.motion.activator_hover.snap(0.0);
            ui.state.dashboard_open = true;
            ui.state.motion.open_spring.snap(1.0);
            for tab in 0..5 {
                ui.state.active_tab = tab;
                ui.state.motion.tab_spring.snap(tab as f32);
                let tree = ui.inspect();
                assert!(
                    tree.lints().is_empty(),
                    "extreme open {w}x{h} tab={tab} lints={:?}",
                    tree.lints()
                );
                let _ = ui.draw_gpu();
            }
        }

        // 3. All 4 activator edges: Top/Bottom rest horizontally (w > h), Left/Right rest
        //    vertically (h > w), and all 4 expand cleanly inward on hover with zero lints.
        for edge in [
            ActivatorEdge::Top,
            ActivatorEdge::Bottom,
            ActivatorEdge::Left,
            ActivatorEdge::Right,
        ] {
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.active_shell = UiShellId::Tactile;
            ui.state.snapshot.active_shell = UiShellId::Tactile;
            ui.metrics = ViewportPreset::Desktop1080p.metrics();
            ui.state.dashboard_open = false;
            ui.state.motion.open_spring.snap(0.0);
            ui.state.activator.user_positioned = true;
            ui.state.activator.edge = edge;
            ui.state.activator.x_frac = 0.5;
            ui.state.activator.y_frac = 0.5;

            // Resting handle orientation & zero lints.
            ui.state.hovered_id = None;
            ui.state.motion.activator_hover.snap(0.0);
            let rest_tree = ui.inspect();
            assert!(
                rest_tree.lints().is_empty(),
                "edge={edge:?} resting lints={:?}",
                rest_tree.lints()
            );
            let rest_rect = rest_tree
                .find_id("activator")
                .expect("resting activator")
                .rect;
            match edge {
                ActivatorEdge::Left | ActivatorEdge::Right => {
                    assert!(
                        rest_rect[3] > rest_rect[2],
                        "edge={edge:?} resting nub must be vertical (h > w), got {rest_rect:?}"
                    );
                }
                ActivatorEdge::Top | ActivatorEdge::Bottom => {
                    assert!(
                        rest_rect[2] > rest_rect[3],
                        "edge={edge:?} resting nub must be horizontal (w > h), got {rest_rect:?}"
                    );
                }
                ActivatorEdge::Free => {}
            }
            let _ = ui.draw_gpu();

            // Hovered pill expands smoothly inward into horizontal 136x32 pill with zero lints.
            ui.state.hovered_id = Some("activator".to_owned());
            ui.state.motion.activator_hover.snap(1.0);
            let hover_tree = ui.inspect();
            assert!(
                hover_tree.lints().is_empty(),
                "edge={edge:?} hovered lints={:?}",
                hover_tree.lints()
            );
            let hover_rect = hover_tree
                .find_id("activator")
                .expect("hovered activator")
                .rect;
            assert!(
                hover_rect[2] > hover_rect[3] && hover_rect[2] >= 120.0,
                "edge={edge:?} hovered pill must expand horizontally, got {hover_rect:?}"
            );
            match edge {
                ActivatorEdge::Left => assert!((hover_rect[0] - rest_rect[0]).abs() < 0.5),
                ActivatorEdge::Right => {
                    let rest_right = rest_rect[0] + rest_rect[2];
                    let hover_right = hover_rect[0] + hover_rect[2];
                    assert!((hover_right - rest_right).abs() < 0.5);
                }
                ActivatorEdge::Top => assert!((hover_rect[1] - rest_rect[1]).abs() < 0.5),
                ActivatorEdge::Bottom => {
                    let rest_bot = rest_rect[1] + rest_rect[3];
                    let hover_bot = hover_rect[1] + hover_rect[3];
                    assert!((hover_bot - rest_bot).abs() < 0.5);
                }
                ActivatorEdge::Free => {}
            }
            let _ = ui.draw_gpu();
        }
    }

    #[test]
    fn mobile_portrait_and_landscape_scroll_exposes_all_controls_with_zero_lints() {
        let mobile_cases: [(&str, DisplayMetrics); 5] = [
            (
                "mobile_portrait_390",
                ViewportPreset::MobilePortrait.metrics(),
            ),
            (
                "mobile_landscape_844",
                ViewportPreset::MobileLandscape.metrics(),
            ),
            (
                "mobile_portrait_360",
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
                "mobile_portrait_412",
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
                "mobile_landscape_915",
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

        for (label, metrics) in mobile_cases {
            let safe = metrics.safe_rect();
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.active_shell = UiShellId::Tactile;
            ui.state.snapshot.active_shell = UiShellId::Tactile;
            ui.metrics = metrics;

            // 1. Minimized touch activator stays >= 48x48 and >= 8px inset from every safe edge.
            ui.state.dashboard_open = false;
            ui.state.motion.open_spring.snap(0.0);
            let idle_tree = ui.inspect();
            assert!(
                idle_tree.lints().is_empty(),
                "{label} idle lints: {:?}",
                idle_tree.lints()
            );
            let act = idle_tree
                .find_id("activator")
                .expect("mobile activator element")
                .rect;
            assert!(
                act[2] >= MIN_TOUCH_PX - 0.5 && act[3] >= MIN_TOUCH_PX - 0.5,
                "{label} activator hit target too small: {act:?}"
            );
            assert!(
                act[0] >= safe[0] + 8.0 - 0.5
                    && act[1] >= safe[1] + 8.0 - 0.5
                    && (act[0] + act[2]) <= safe[0] + safe[2] - 8.0 + 0.5
                    && (act[1] + act[3]) <= safe[1] + safe[3] - 8.0 + 0.5,
                "{label} activator {act:?} must sit >= 8px inside safe_rect {safe:?}"
            );

            // 2. Open Tab 0 (Stream) registers scrollable "shell" area and reveals every control.
            ui.state.dashboard_open = true;
            ui.state.motion.open_spring.snap(1.0);
            ui.state.active_tab = 0;
            ui.state.motion.tab_spring.snap(0.0);
            ui.state
                .settings
                .set_client_override("use_paint_over_quality", json!(true), true);
            ui.state.shell_scroll.reset();

            let top_tree = ui.inspect();
            assert!(
                top_tree.lints().is_empty(),
                "{label} tab=0 top lints: {:?}",
                top_tree.lints()
            );
            let area = top_tree
                .scroll_area("shell")
                .expect("TACTILE must register shell scroll area")
                .clone();
            assert!(
                area.max_scroll() > 0.0,
                "{label} tab=0 expected max_scroll() > 0, got {area:?}"
            );
            if metrics.is_phone_landscape() {
                assert!(
                    area.viewport[3] >= 220.0,
                    "{label} landscape scrollable body height must be >= 220px, got {:.1}",
                    area.viewport[3]
                );
            }

            // Sweep shell_scroll across top, mid, and bottom to verify all cards and sliders appear.
            let mut seen_ids = std::collections::HashSet::new();
            for frac in [0.0_f32, 0.35, 0.7, 1.0] {
                ui.state.shell_scroll.pos = area.max_scroll() * frac;
                ui.state.shell_scroll.overscroll.offset = 0.0;
                let tree = ui.inspect();
                assert!(
                    tree.lints().is_empty(),
                    "{label} tab=0 scroll frac={frac} lints: {:?}",
                    tree.lints()
                );
                for el in &tree.elements {
                    seen_ids.insert(el.id.clone());
                }
            }

            for required in [
                "preset:placeholder_balanced",
                "set:encoder:h264enc",
                "set:rate_control_mode:cbr",
                "control:video.chroma_444",
                "control:video.paint_over",
                "control:video.framerate",
                "control:video.bitrate",
                "control:video.paint_over_jpeg_quality",
                "stream:video",
                "stream:audio",
            ] {
                assert!(
                    seen_ids.contains(required),
                    "{label} missing scrolled control '{required}'; seen={seen_ids:?}"
                );
            }

            // 3. Elastic rubber-band overscroll at top and bottom produces zero lints.
            for (pos, over) in [(0.0, -24.0), (area.max_scroll(), 24.0)] {
                ui.state.shell_scroll.pos = pos;
                ui.state.shell_scroll.overscroll.offset = over;
                let bounce_tree = ui.inspect();
                assert!(
                    bounce_tree.lints().is_empty(),
                    "{label} overscroll pos={pos} over={over} lints: {:?}",
                    bounce_tree.lints()
                );
            }

            // 4. All 5 tabs render cleanly at top and bottom scroll positions with zero lints.
            for tab in 0..5 {
                ui.state.active_tab = tab;
                ui.state.motion.tab_spring.snap(tab as f32);
                ui.state.shell_scroll.reset();
                let t0 = ui.inspect();
                assert!(
                    t0.lints().is_empty(),
                    "{label} tab={tab} top lints: {:?}",
                    t0.lints()
                );
                if let Some(a) = t0.scroll_area("shell") {
                    ui.state.shell_scroll.pos = a.max_scroll();
                    let t1 = ui.inspect();
                    assert!(
                        t1.lints().is_empty(),
                        "{label} tab={tab} bottom lints: {:?}",
                        t1.lints()
                    );
                }
            }
        }
    }
}
