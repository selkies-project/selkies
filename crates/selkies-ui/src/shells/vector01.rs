/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VECTOR-01 shell (Proposal 03 by Dr. Kenji Takahashi): Precision Telemetry & Control Deck.
//!
//! Renders an anodized-carbon and phosphor-telemetry instrument HUD with 45-degree chamfered
//! panels, procedural dot-grid side wings, and high-density live oscilloscopes:
//! - **Idle (`!state.dashboard_open`)**: a full-width top safe-area Micro-Telemetry Ticker
//!   (`micro_ticker`, 28px desktop / 48px touch) with a cyan bottom hairline, live emerald tally
//!   dot, `VECTOR-01` monospace branding, transport pill, live codec/FPS/bitrate/pipeline/GPU
//!   readout, and `CMD ^P` / `HUD ^M` keycap hints.
//! - **Open on Desktop / Wide (`safe_w >= 900`)**: a true perimeter instrument HUD that leaves the
//!   center live desktop aperture completely transparent between the docked Left Knob Matrix wing
//!   and the docked Right Telemetry & Scopes wing. Includes a full-width Top Telemetry Ribbon with
//!   five live stream toggles (`VID`, `AUD`, `MIC`, `CAM`, `PAD`), a center-aperture floating
//!   display-mode bar, and a full-width Bottom Utility Dock.
//! - **Open on Narrow / Mobile (`safe_w < 900`)**: a single-column tabbed instrument deck
//!   (`tab:0..4`) with touch targets at least 48x48 px, placing the Pipeline Latency Waterfall,
//!   three live area sparkline scopes, Pipeline Audit, and metric tiles cleanly inside Tab 4
//!   (`Stats`).

use serde_json::Value;

use crate::contract::{DisplayMode, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{
    ControlCategory, ControlSpec, ControlWidgetKind, TransportSupport, filter_controls,
};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::i18n::Translator;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{PerfOsdLevel, TelemetrySample, TelemetryTile, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;

/// Minimum interactive hit-target extent on touch viewports.
const TOUCH_MIN_PX: f32 = 48.0;

/// Standard horizontal and vertical gutter between sibling interactive elements.
const GAP: f32 = 6.0;

/// Compact gutter used inside dense instrument ribbons and wing toolbars.
const TIGHT_GAP: f32 = 4.0;

/// Safe-area width threshold separating the wide perimeter HUD from the narrow mobile deck.
const WIDE_BREAKPOINT: f32 = 900.0;

/// Frame-budget reference ceiling in milliseconds for the 60 Hz waterfall history chart.
const WATERFALL_MAX_MS: f32 = 25.0;

/// Target 60 Hz frame budget hairline in milliseconds.
const FRAME_BUDGET_MS: f32 = 16.7;

/// Full category tab titles (`tab:0..4`).
const TAB_TITLES: [&str; 5] = ["VIDEO", "DISPLAY", "AUDIO", "TOOLS", "STATS"];

/// Compact category tab titles for narrow wings and portrait phones.
const TAB_SHORT: [&str; 5] = ["VID", "DSP", "AUD", "TLS", "STS"];

/// Resolved dark or light VECTOR-01 anodized-carbon and phosphor telemetry color tokens.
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
    amber_soft: Color,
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
                amber_soft: Color::rgba(245, 158, 11, 46),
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
                amber_soft: Color::rgba(146, 77, 4, 34),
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
}

/// Shared per-frame drawing context threaded through VECTOR-01 render helpers.
struct DrawCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    theme: VectorTheme,
    focused_id: Option<&'a str>,
    cond: ConditionalContext,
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
    /// Crimson/magenta danger or active recording button.
    Danger,
}

/// Compact button descriptor for horizontal ribbons and docks.
struct ButtonItem<'a> {
    id: String,
    label: String,
    icon: Option<&'a str>,
    role: ElementRole,
    active: bool,
    tone: ButtonTone,
}

/// Renders one complete VECTOR-01 frame onto `canvas` for `state`, `metrics`, and `focused_id`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let safe = metrics.safe_rect();
    if safe[2] < 48.0 || safe[3] < 48.0 {
        return;
    }

    let ctx = DrawCtx {
        state,
        metrics,
        theme: VectorTheme::new(state.theme_dark, state.translucency),
        focused_id,
        cond: conditional_context(state),
    };

    if !state.dashboard_open {
        draw_idle_ticker(canvas, &ctx, safe);
        return;
    }

    if safe[2] >= WIDE_BREAKPOINT {
        draw_wide_perimeter_hud(canvas, &ctx, safe);
    } else {
        draw_narrow_deck(canvas, &ctx, safe);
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

/// Renders the full-width top safe-area Micro-Telemetry Ticker when the dashboard is closed.
fn draw_idle_ticker(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        28.0
    };
    let rect = [safe[0], safe[1], safe[2], h.min(safe[3])];
    if rect[3] < 20.0 {
        return;
    }

    let theme = &ctx.theme;
    let bg_opaque = theme.opaque(theme.panel_header_bg);
    let focused = ctx.focused_id == Some("micro_ticker");

    canvas.begin_region(RegionKind::IdleIndicator, "Vector-01 Micro Ticker", rect);

    if focused && canvas.is_gpu() {
        canvas.focus_glow(rect, 2.0, 8.0, theme.cyan.with_alpha(120));
    }
    canvas.fill_rect(rect, theme.panel_header_bg);
    canvas.hairline_h(
        rect[0],
        rect[1] + rect[3] - 1.0,
        rect[2],
        if focused {
            theme.cyan
        } else {
            theme.cyan.with_alpha(168)
        },
    );
    if focused {
        canvas.outline(rect, 0.0, 2.0, theme.cyan);
    }

    let cy = rect[1] + rect[3] * 0.5;
    let pad_x = 10.0;
    let mut cursor_x = rect[0] + pad_x;
    let right_edge = rect[0] + rect[2] - pad_x;

    // Live emerald (or crimson recording) LED dot.
    let led_col = if ctx.state.recording.active {
        theme.crimson
    } else {
        theme.emerald
    };
    let led_center = [cursor_x + 4.0, cy];
    if canvas.is_gpu() {
        canvas.radial_glow(led_center, 10.0, led_col.with_alpha(120));
    }
    canvas.circle(led_center, 3.5, led_col);
    cursor_x += 13.0;

    // Brand mark: VECTOR-01.
    let brand_sz = if ctx.metrics.touch { 12.0 } else { 11.0 };
    let brand_w = canvas
        .measure_text_face(Face::MonoBold, brand_sz, "VECTOR-01")
        .0
        .ceil()
        + 4.0;
    let brand_rect = [
        cursor_x,
        rect[1] + 2.0,
        brand_w.min((right_edge - cursor_x).max(0.0)),
        rect[3] - 4.0,
    ];
    draw_fitted_text_face(
        canvas,
        brand_rect,
        brand_sz,
        Face::MonoBold,
        theme.cyan,
        TextAlign::Left,
        "VECTOR-01",
    );
    cursor_x += brand_rect[2] + 6.0;

    // Transport pill (`WS` / `WR`).
    let (tp_text, tp_fg, tp_bg) = transport_pill_style(ctx.state.snapshot.transport, theme);
    let tp_w = 28.0;
    let tp_h = if ctx.metrics.touch { 20.0 } else { 17.0 };
    if cursor_x + tp_w + 8.0 < right_edge {
        ui_kit::badge_pill(
            canvas,
            [cursor_x, cy - tp_h * 0.5, tp_w, tp_h],
            tp_text,
            tp_fg,
            tp_bg,
            tp_fg.with_alpha(110),
        );
        cursor_x += tp_w + 8.0;
    }

    // Right keycap tags (`CMD ^P` / `HUD ^M`) when space permits.
    let mut telemetry_right = right_edge;
    if rect[2] >= 540.0 {
        let tag_h = if ctx.metrics.touch { 22.0 } else { 18.0 };
        let tag_y = cy - tag_h * 0.5;
        let hud_w = 58.0;
        let cmd_w = 58.0;
        let hud_x = right_edge - hud_w;
        let cmd_x = hud_x - TIGHT_GAP - cmd_w;
        ui_kit::badge_pill(
            canvas,
            [cmd_x, tag_y, cmd_w, tag_h],
            "CMD ^P",
            theme.cyan,
            theme.cyan_soft,
            theme.cyan.with_alpha(120),
        );
        ui_kit::badge_pill(
            canvas,
            [hud_x, tag_y, hud_w, tag_h],
            "HUD ^M",
            theme.text_primary,
            theme.card_bg,
            theme.border_strong,
        );
        telemetry_right = cmd_x - 10.0;
    }

    // Center live pipeline telemetry readout.
    let avail_w = (telemetry_right - cursor_x).max(0.0);
    if avail_w >= 48.0 {
        let ticker_text = format_ticker_metrics(ctx.state, avail_w);
        let font_sz = if ctx.metrics.touch { 11.5 } else { 10.5 };
        draw_fitted_text_face(
            canvas,
            [cursor_x, rect[1] + 2.0, avail_w, rect[3] - 4.0],
            font_sz,
            Face::Mono,
            theme.text_secondary,
            TextAlign::Left,
            &ticker_text,
        );
    }

    let summary = format_ticker_metrics(ctx.state, 800.0);
    canvas.tag_element(
        "micro_ticker",
        ElementRole::Beacon,
        &summary,
        rect,
        focused,
        true,
        Some(theme.text_primary),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the true perimeter instrument HUD on wide viewports (`safe_w >= 900`), leaving the
/// center live desktop aperture completely transparent between left and right docked wings.
fn draw_wide_perimeter_hud(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let is_touch = ctx.metrics.touch;
    let top_h = if is_touch { 56.0 } else { 36.0 };
    let dock_h = if is_touch { 56.0 } else { 34.0 };
    let body_y = safe[1] + top_h;
    let body_h = (safe[3] - top_h - dock_h).max(0.0);
    let dock_y = body_y + body_h;

    let (left_w, right_w) = if safe[2] >= 1600.0 {
        (340.0_f32, 380.0_f32)
    } else if safe[2] >= 1200.0 {
        (316.0_f32, 348.0_f32)
    } else {
        (312.0_f32, 328.0_f32)
    };

    // 1. Top Telemetry Ribbon spanning full width.
    let top_rect = [safe[0], safe[1], safe[2], top_h];
    draw_wide_top_ribbon(canvas, ctx, top_rect);

    // 2. Left Docked Knob Matrix Wing + Right Docked Telemetry & Scopes Wing.
    // The center aperture between `safe[0] + left_w` and `safe[0] + safe[2] - right_w` stays
    // completely unpainted so the live remote desktop shines through unobstructed.
    if body_h >= 120.0 {
        let left_rect = [safe[0], body_y, left_w, body_h];
        let right_rect = [safe[0] + safe[2] - right_w, body_y, right_w, body_h];

        draw_knob_matrix_wing(canvas, ctx, left_rect, true);
        draw_telemetry_scopes_wing(canvas, ctx, right_rect);

        // 3. Center Aperture top stream tag + bottom floating mode bar (strictly clear of wings).
        let center_x = safe[0] + left_w;
        let center_w = (safe[2] - left_w - right_w).max(0.0);
        if center_w >= 240.0 {
            draw_center_aperture_overlays(canvas, ctx, [center_x, body_y, center_w, body_h]);
        }
    }

    // 4. Bottom Utility Dock spanning full width.
    let dock_rect = [safe[0], dock_y, safe[2], dock_h];
    draw_wide_bottom_dock(canvas, ctx, dock_rect);
}

/// Renders the full-width Top Telemetry Ribbon with branding, 5 stream toggles, and utility actions.
fn draw_wide_top_ribbon(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let parent_bg = theme.opaque(theme.panel_header_bg);

    canvas.begin_region(RegionKind::Chrome, "Vector-01 Top Ribbon", rect);
    canvas.fill_rect(rect, theme.panel_header_bg);
    canvas.hairline_h(
        rect[0],
        rect[1] + rect[3] - 1.0,
        rect[2],
        theme.border_hairline,
    );

    let pad_x = 10.0;
    let cy = rect[1] + rect[3] * 0.5;

    // Right utility buttons (`CMD ^P`, `REC`, `DARK/LITE`, `HIDE ^M`).
    let mut right_btns: Vec<ButtonItem<'_>> = Vec::with_capacity(4);
    right_btns.push(ButtonItem {
        id: "modal:palette".to_owned(),
        label: if is_touch {
            "CMD".to_owned()
        } else {
            "CMD ^P".to_owned()
        },
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Cyan,
    });
    if ctx.state.snapshot.capabilities.supports_recording {
        let rec_lbl = if ctx.state.recording.active {
            if is_touch {
                "REC*".to_owned()
            } else {
                format!("REC {}s", ctx.state.recording.elapsed_secs)
            }
        } else {
            "REC".to_owned()
        };
        right_btns.push(ButtonItem {
            id: "recording:toggle".to_owned(),
            label: rec_lbl,
            icon: if is_touch {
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
        });
    }
    right_btns.push(ButtonItem {
        id: "theme:toggle".to_owned(),
        label: if ctx.state.theme_dark {
            "DARK".to_owned()
        } else {
            "LITE".to_owned()
        },
        icon: if is_touch {
            None
        } else if ctx.state.theme_dark {
            Some(icons::ui::MOON)
        } else {
            Some(icons::ui::SUN)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    right_btns.push(ButtonItem {
        id: "close_dashboard".to_owned(),
        label: if is_touch {
            "HIDE".to_owned()
        } else {
            "HIDE ^M".to_owned()
        },
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });

    let right_btn_w = if is_touch { 56.0 } else { 68.0 };
    let right_total_w = (right_btns.len() as f32) * right_btn_w
        + (right_btns.len().saturating_sub(1) as f32) * TIGHT_GAP;
    let right_start_x = rect[0] + rect[2] - pad_x - right_total_w;

    for (idx, item) in right_btns.iter().enumerate() {
        let bx = right_start_x + (idx as f32) * (right_btn_w + TIGHT_GAP);
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [bx, btn_y, right_btn_w, btn_h],
            item,
            if is_touch { 10.5 } else { 10.0 },
        );
    }

    // Center 5 compact stream toggles (`VID`, `AUD`, `MIC`, `CAM`, `PAD`).
    let stream_specs = [
        ("stream:video", "VID", "video_enabled", true),
        ("stream:audio", "AUD", "audio_enabled", true),
        ("stream:microphone", "MIC", "microphone_enabled", false),
        ("stream:webcam", "CAM", "webcam_enabled", false),
        ("stream:gamepad", "PAD", "gamepad_enabled", true),
    ];
    let stream_w = if is_touch { 48.0 } else { 42.0 };
    let streams_total_w = 5.0 * stream_w + 4.0 * TIGHT_GAP;
    let left_brand_min = if rect[2] >= 1180.0 { 268.0 } else { 142.0 };
    let ideal_center_x = rect[0] + (rect[2] - streams_total_w) * 0.5;
    let min_center_x = rect[0] + pad_x + left_brand_min;
    let max_center_x = right_start_x - 10.0 - streams_total_w;
    let streams_x = ideal_center_x.clamp(min_center_x.min(max_center_x), max_center_x);

    for (idx, &(id, lbl, setting_key, default_on)) in stream_specs.iter().enumerate() {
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
            if is_touch { 11.0 } else { 10.0 },
        );
    }

    // Left brand + pipeline health indicator.
    let mut lx = rect[0] + pad_x;
    let left_limit = (streams_x - 10.0).max(lx);
    let led_col = if ctx.state.recording.active {
        theme.crimson
    } else {
        theme.emerald
    };
    let led_pos = [lx + 4.0, cy];
    if canvas.is_gpu() {
        canvas.radial_glow(led_pos, 10.0, led_col.with_alpha(120));
    }
    canvas.circle(led_pos, 3.5, led_col);
    lx += 14.0;

    let brand_w = 82.0_f32.min((left_limit - lx).max(0.0));
    if brand_w >= 40.0 {
        draw_fitted_text_face(
            canvas,
            [lx, rect[1] + 2.0, brand_w, rect[3] - 4.0],
            12.0,
            Face::MonoBold,
            theme.cyan,
            TextAlign::Left,
            "VECTOR-01",
        );
        lx += brand_w + 6.0;
    }

    if left_limit - lx >= 90.0 {
        canvas.hairline_v(lx, rect[1] + 8.0, rect[3] - 16.0, theme.border_hairline);
        lx += 8.0;
        let nominal = if ctx.state.recording.active {
            "4/4 PIPELINE REC"
        } else {
            "4/4 PIPELINE NOMINAL"
        };
        let status_rect = [lx, rect[1] + 2.0, (left_limit - lx).max(0.0), rect[3] - 4.0];
        draw_fitted_text_face(
            canvas,
            status_rect,
            10.0,
            Face::Mono,
            theme.text_muted,
            TextAlign::Left,
            nominal,
        );
        canvas.tag_element(
            "v01_pipeline_status",
            ElementRole::Label,
            nominal,
            status_rect,
            false,
            false,
            Some(theme.text_muted),
            Some(parent_bg),
        );
    }

    canvas.end_region();
}

/// Renders the transparent center aperture's subtle top stream tag and bottom floating mode bar,
/// keeping the entire center area unobstructed for the live remote desktop.
fn draw_center_aperture_overlays(canvas: &mut Canvas, ctx: &DrawCtx<'_>, aperture: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let pad = 10.0;

    // Top-left subtle non-interactive stream tag over the live viewport.
    let tag_h = 22.0;
    let tag_w = (aperture[2] - pad * 2.0).min(380.0);
    if tag_w >= 140.0 && aperture[3] >= 120.0 {
        let tag_rect = [aperture[0] + pad, aperture[1] + pad, tag_w, tag_h];
        let tag_bg = theme.panel_header_bg.with_alpha(204);
        canvas.chamfer_rect(tag_rect, 3.0, tag_bg);
        canvas.chamfer_outline(tag_rect, 3.0, 1.0, theme.border_hairline);
        let dot_pos = [tag_rect[0] + 10.0, tag_rect[1] + tag_h * 0.5];
        canvas.circle(dot_pos, 3.0, theme.cyan);
        let stream_info = format_aperture_stream_label(ctx.state);
        draw_fitted_text_face(
            canvas,
            [
                tag_rect[0] + 18.0,
                tag_rect[1] + 2.0,
                tag_rect[2] - 24.0,
                tag_h - 4.0,
            ],
            9.5,
            Face::Mono,
            theme.text_secondary,
            TextAlign::Left,
            &stream_info,
        );
    }

    // Bottom floating display-mode & translucency bar strictly clear of side wings.
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let bar_pad = 4.0;
    let bar_h = btn_h + bar_pad * 2.0;
    let mut items: Vec<ButtonItem<'_>> = Vec::with_capacity(4);
    items.push(ButtonItem {
        id: "mode:windowed".to_owned(),
        label: if is_touch {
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
    items.push(ButtonItem {
        id: "mode:fullscreen".to_owned(),
        label: if is_touch {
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
    if ctx.state.snapshot.capabilities.supports_seamless {
        items.push(ButtonItem {
            id: "mode:seamless".to_owned(),
            label: if is_touch {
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
        id: "translucency:cycle".to_owned(),
        label: format!("GLS {}%", ctx.state.translucency),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });

    let count = items.len();
    let max_bar_w = (aperture[2] - pad * 2.0).max(0.0);
    let ideal_btn_w = if is_touch { 82.0 } else { 88.0 };
    let ideal_bar_w =
        (count as f32) * ideal_btn_w + (count.saturating_sub(1) as f32) * TIGHT_GAP + bar_pad * 2.0;
    let bar_w = ideal_bar_w.min(max_bar_w);
    let min_needed = (count as f32) * if is_touch { TOUCH_MIN_PX } else { 48.0 }
        + (count.saturating_sub(1) as f32) * TIGHT_GAP
        + bar_pad * 2.0;
    if bar_w < min_needed || aperture[3] < bar_h + pad * 2.0 {
        return;
    }

    let bar_x = aperture[0] + (aperture[2] - bar_w) * 0.5;
    let bar_y = aperture[1] + aperture[3] - pad - bar_h;
    let bar_rect = [bar_x, bar_y, bar_w, bar_h];
    let parent_bg = theme.opaque(theme.panel_header_bg);

    canvas.begin_region(RegionKind::Chrome, "Vector-01 Aperture Bar", bar_rect);
    if canvas.is_gpu() {
        canvas.shadow(bar_rect, 4.0, 12.0, 4.0, Color::rgba(0, 0, 0, 140));
    }
    ui_kit::chamfer_panel(
        canvas,
        bar_rect,
        5.0,
        theme.panel_header_bg,
        theme.border_strong,
        None,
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
            if is_touch { 10.5 } else { 9.5 },
        );
    }
    canvas.end_region();
}

/// Renders the full-width Bottom Utility Dock (`FILES`, `APPS`, `PRESETS`, `PAIR`, `HUB`, `DISC`).
fn draw_wide_bottom_dock(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 24.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let parent_bg = theme.opaque(theme.panel_header_bg);

    canvas.begin_region(RegionKind::Chrome, "Vector-01 Utility Dock", rect);
    canvas.fill_rect(rect, theme.panel_header_bg);
    canvas.hairline_h(rect[0], rect[1], rect[2], theme.border_hairline);

    let mut items: Vec<ButtonItem<'_>> = Vec::with_capacity(6);
    items.push(ButtonItem {
        id: "modal:files".to_owned(),
        label: "FILES".to_owned(),
        icon: if is_touch {
            None
        } else {
            Some(icons::ui::FOLDER)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    items.push(ButtonItem {
        id: "modal:apps".to_owned(),
        label: "APPS".to_owned(),
        icon: if is_touch {
            None
        } else {
            Some(icons::ui::GRID)
        },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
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
    items.push(ButtonItem {
        id: "modal:pair".to_owned(),
        label: "PAIR".to_owned(),
        icon: if is_touch { None } else { Some(icons::ui::QR) },
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    if ctx.state.snapshot.capabilities.supports_sealskin_hub {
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

    let pad_x = 10.0;
    let count = items.len();
    let max_btns_w = (rect[2] - pad_x * 2.0).max(0.0);
    let ideal_w = if is_touch { 88.0 } else { 94.0 };
    let total_gap = GAP * (count.saturating_sub(1) as f32);
    let btn_w = ((max_btns_w - total_gap) / (count as f32))
        .floor()
        .min(ideal_w);

    for (idx, item) in items.iter().enumerate() {
        let bx = rect[0] + pad_x + (idx as f32) * (btn_w + GAP);
        draw_instrument_button(
            canvas,
            ctx,
            parent_bg,
            [bx, btn_y, btn_w, btn_h],
            item,
            if is_touch { 11.0 } else { 10.0 },
        );
    }

    // Right status hint when wide enough.
    let used_w = (count as f32) * btn_w + total_gap;
    let hint_x = rect[0] + pad_x + used_w + 16.0;
    let hint_w = (rect[0] + rect[2] - pad_x - hint_x).max(0.0);
    if hint_w >= 140.0 {
        let hint = format!(
            "VECTOR-01 DECK // {} {}x{}",
            transport_tag(ctx.state.snapshot.transport),
            ctx.state.snapshot.telemetry.width.max(1920),
            ctx.state.snapshot.telemetry.height.max(1080),
        );
        draw_fitted_text_face(
            canvas,
            [hint_x, rect[1] + 2.0, hint_w, rect[3] - 4.0],
            9.5,
            Face::Mono,
            theme.text_muted,
            TextAlign::Right,
            &hint,
        );
    }

    canvas.end_region();
}

/// Renders the Left Docked Knob Matrix wing (shared with the narrow tabbed deck body).
fn draw_knob_matrix_wing(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4], is_wide: bool) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let parent_bg = theme.opaque(theme.panel_bg);

    canvas.begin_region(RegionKind::Content, "Vector-01 Knob Matrix", rect);
    canvas.fill_rect(rect, theme.panel_bg);
    canvas.dot_grid(rect, 16.0, theme.dot_grid);
    if is_wide {
        canvas.hairline_v(
            rect[0] + rect[2] - 1.0,
            rect[1],
            rect[3],
            theme.border_hairline,
        );
    } else {
        canvas.chamfer_outline(rect, 6.0, 1.0, theme.border_hairline);
    }

    let pad = 8.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;
    let mut y = rect[1];

    let active_tab = ctx.state.active_tab % TAB_TITLES.len();
    let controls_for_tab = collect_tab_controls(ctx.state, active_tab);

    // Header strip (`KNOB MATRIX`, shown count pill, `#display1` cyan pill).
    let header_h = 30.0;
    if is_wide || rect[3] >= 360.0 {
        let head_rect = [rect[0], y, rect[2], header_h];
        canvas.fill_rect(head_rect, theme.panel_header_bg);
        canvas.hairline_h(rect[0], y + header_h - 1.0, rect[2], theme.border_hairline);

        let disp_w = 66.0;
        let count_w = 64.0;
        let pill_h = 18.0;
        let pill_y = y + (header_h - pill_h) * 0.5;
        let disp_x = x + w - disp_w;
        ui_kit::badge_pill(
            canvas,
            [disp_x, pill_y, disp_w, pill_h],
            "#display1",
            theme.cyan,
            theme.cyan_soft,
            theme.cyan.with_alpha(150),
        );

        let title_max_w = (disp_x - x - count_w - 10.0).max(48.0);
        let title_w = canvas
            .measure_text_face(Face::MonoBold, 10.5, "KNOB MATRIX")
            .0
            .ceil()
            .min(title_max_w);
        draw_fitted_text_face(
            canvas,
            [x, y + 2.0, title_w, header_h - 4.0],
            10.5,
            Face::MonoBold,
            theme.text_primary,
            TextAlign::Left,
            "KNOB MATRIX",
        );

        let count_x = x + title_w + 6.0;
        if count_x + count_w + 4.0 <= disp_x {
            let count_lbl = format!("{} SHOWN", controls_for_tab.len());
            ui_kit::badge_pill(
                canvas,
                [count_x, pill_y, count_w, pill_h],
                &count_lbl,
                theme.text_secondary,
                theme.card_bg,
                theme.border_hairline,
            );
        }
        y += header_h + GAP;
    } else {
        y += pad;
    }

    let tab_h = if is_touch { TOUCH_MIN_PX } else { 26.0 };
    let chip_h = if is_touch { TOUCH_MIN_PX } else { 24.0 };
    let row_h = if is_touch { TOUCH_MIN_PX } else { 46.0 };
    if y + tab_h > max_y || w < 48.0 {
        canvas.end_region();
        return;
    }

    // Category tabs (`tab:0..4`).
    let tab_gap = TIGHT_GAP;
    let tab_w = ((w - tab_gap * 4.0) / 5.0).floor();
    let tab_labels = if tab_w < 52.0 { TAB_SHORT } else { TAB_TITLES };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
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
    y += tab_h + GAP;

    let translator = ctx.state.translator();

    match active_tab {
        0 => {
            // Compact Presets strip (`preset:<id>`).
            y = draw_presets_strip(canvas, ctx, parent_bg, [x, y, w, chip_h], max_y);
            // Policy-gated Shell Switcher strip (`shell:*`, ONLY when `can_switch()`).
            if ctx.state.shell_policy.can_switch() {
                y = draw_shell_switcher_strip(canvas, ctx, parent_bg, [x, y, w, chip_h], max_y);
            }
            draw_sectioned_controls(
                canvas,
                ctx,
                parent_bg,
                &translator,
                &controls_for_tab,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                "VIDEO CODEC & ENGINE",
            );
        }
        1 => {
            // On compact portrait narrow views where top bar omitted translucency, surface it here.
            if !is_wide && w < 520.0 && y + chip_h <= max_y {
                let gls = ButtonItem {
                    id: "translucency:cycle".to_owned(),
                    label: format!("GLASS OPACITY: {}%", ctx.state.translucency),
                    icon: None,
                    role: ElementRole::Button,
                    active: false,
                    tone: ButtonTone::Neutral,
                };
                draw_instrument_button(
                    canvas,
                    ctx,
                    parent_bg,
                    [x, y, w, chip_h],
                    &gls,
                    if is_touch { 11.0 } else { 10.0 },
                );
                y += chip_h + GAP;
            }
            draw_sectioned_controls(
                canvas,
                ctx,
                parent_bg,
                &translator,
                &controls_for_tab,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                "DISPLAY & SCALING",
            );
        }
        2 => {
            // On narrow viewports, place the 5 stream toggles right at top of Audio tab.
            if !is_wide && y + chip_h <= max_y {
                let stream_specs = [
                    ("stream:video", "VID", "video_enabled", true),
                    ("stream:audio", "AUD", "audio_enabled", true),
                    ("stream:microphone", "MIC", "microphone_enabled", false),
                    ("stream:webcam", "CAM", "webcam_enabled", false),
                    ("stream:gamepad", "PAD", "gamepad_enabled", true),
                ];
                let sw = ((w - TIGHT_GAP * 4.0) / 5.0).floor();
                for (idx, &(id, lbl, key, def_on)) in stream_specs.iter().enumerate() {
                    let on = stream_is_enabled(ctx, key, def_on);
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
                        [x + (idx as f32) * (sw + TIGHT_GAP), y, sw, chip_h],
                        &item,
                        if is_touch { 10.5 } else { 9.5 },
                    );
                }
                y += chip_h + GAP;
            }
            draw_sectioned_controls(
                canvas,
                ctx,
                parent_bg,
                &translator,
                &controls_for_tab,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                "AUDIO & MEDIA PIPELINE",
            );
        }
        3 => {
            // On narrow viewports, place quick modal buttons here (bottom dock on wide already has them).
            if !is_wide && y + chip_h <= max_y {
                let modal_defs = [
                    ("modal:files", "FILES"),
                    ("modal:apps", "APPS"),
                    ("modal:pair", "PAIR"),
                    ("modal:presets", "PRSTS"),
                ];
                let mw = ((w - TIGHT_GAP * 3.0) / 4.0).floor();
                for (idx, &(id, lbl)) in modal_defs.iter().enumerate() {
                    let item = ButtonItem {
                        id: id.to_owned(),
                        label: lbl.to_owned(),
                        icon: None,
                        role: ElementRole::Button,
                        active: false,
                        tone: ButtonTone::Neutral,
                    };
                    draw_instrument_button(
                        canvas,
                        ctx,
                        parent_bg,
                        [x + (idx as f32) * (mw + TIGHT_GAP), y, mw, chip_h],
                        &item,
                        if is_touch { 10.5 } else { 9.5 },
                    );
                }
                y += chip_h + GAP;
            }
            // Viewer Grants (`grant_input:*`, `grant_pad:*`).
            y = draw_viewer_grants_section(canvas, ctx, parent_bg, [x, y, w, chip_h], max_y);
            draw_sectioned_controls(
                canvas,
                ctx,
                parent_bg,
                &translator,
                &controls_for_tab,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                "INPUT & WORKSPACE",
            );
        }
        _ => {
            if !is_wide {
                draw_telemetry_body(canvas, ctx, parent_bg, [x, y, w, (max_y - y).max(0.0)]);
            } else {
                draw_sectioned_controls(
                    canvas,
                    ctx,
                    parent_bg,
                    &translator,
                    &controls_for_tab,
                    [x, y, w, (max_y - y).max(0.0)],
                    row_h,
                    "TELEMETRY & DIAGNOSTICS",
                );
            }
        }
    }

    canvas.end_region();
}

/// Renders the Right Docked Telemetry & Scopes wing on wide viewports.
fn draw_telemetry_scopes_wing(canvas: &mut Canvas, ctx: &DrawCtx<'_>, rect: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let parent_bg = theme.opaque(theme.panel_bg);

    canvas.begin_region(RegionKind::Content, "Vector-01 Telemetry & Scopes", rect);
    canvas.fill_rect(rect, theme.panel_bg);
    canvas.dot_grid(rect, 16.0, theme.dot_grid);
    canvas.hairline_v(rect[0], rect[1], rect[3], theme.border_hairline);

    let pad = 8.0;
    let header_h = if is_touch { 56.0 } else { 32.0 };
    let head_rect = [rect[0], rect[1], rect[2], header_h];
    canvas.fill_rect(head_rect, theme.panel_header_bg);
    canvas.hairline_h(
        rect[0],
        rect[1] + header_h - 1.0,
        rect[2],
        theme.border_hairline,
    );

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

    let body_y = rect[1] + header_h + pad;
    let body_rect = [
        rect[0] + pad,
        body_y,
        (rect[2] - pad * 2.0).max(0.0),
        (rect[1] + rect[3] - pad - body_y).max(0.0),
    ];
    draw_telemetry_body(canvas, ctx, parent_bg, body_rect);

    canvas.end_region();
}

/// Renders the Pipeline Latency Waterfall, 3 live Area Sparkline Scopes, Pipeline Audit, and
/// dynamic WebSockets (12) / WebRTC (16) metric tiles inside `rect`.
fn draw_telemetry_body(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    if rect[2] < 100.0 || rect[3] < 64.0 {
        return;
    }

    // Compact horizontal split for very short landscape mobile viewports (e.g. 844x390).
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

    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    let card_gap = 7.0;

    // 1. Pipeline Latency Waterfall Card (stacked bar + 5-col legend + multi-frame vertical history).
    let wf_h = if rect[3] >= 540.0 {
        170.0
    } else if rect[3] >= 380.0 {
        148.0
    } else {
        (rect[3] * 0.44).clamp(96.0, 140.0)
    };
    if y + wf_h <= max_y + 0.5 {
        draw_waterfall_card(canvas, ctx, parent_bg, [rect[0], y, rect[2], wf_h]);
        y += wf_h + card_gap;
    }

    // 2. Three Live Area Sparkline Scopes (`FPS`, `BITRATE`, `RTT LATENCY`).
    let rem_after_wf = (max_y - y).max(0.0);
    let scopes_h = if rem_after_wf >= 380.0 {
        210.0
    } else if rem_after_wf >= 250.0 {
        166.0
    } else if rem_after_wf >= 150.0 {
        rem_after_wf.min(156.0)
    } else {
        rem_after_wf
    };
    if scopes_h >= 84.0 {
        draw_three_scopes_card(canvas, ctx, parent_bg, [rect[0], y, rect[2], scopes_h]);
        y += scopes_h + card_gap;
    }

    // 3. Pipeline Audit + Dynamic WS (12) / WebRTC (16) Metric Tiles.
    let rem = (max_y - y).max(0.0);
    if rem >= 74.0 {
        let audit_h = if rem >= 220.0 {
            116.0
        } else if rem >= 112.0 {
            106.0
        } else {
            rem
        };
        draw_pipeline_audit_card(canvas, ctx, parent_bg, [rect[0], y, rect[2], audit_h]);
        y += audit_h + card_gap;
    }

    let tiles_rem = (max_y - y).max(0.0);
    if tiles_rem >= 40.0 {
        draw_metric_tiles_grid(canvas, ctx, parent_bg, [rect[0], y, rect[2], tiles_rem]);
    }
}

/// Renders the Pipeline Latency Waterfall card: `stacked_waterfall_bar`, 5-column numeric legend,
/// and multi-frame stacked vertical bar history with a `16.7ms budget` hairline.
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

    // Header kicker.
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

    // Horizontal stacked bar with 16.7ms budget marker.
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
        // 16.7ms budget hairline proportional to max(total_ms, 25ms).
        let scale_max = total_ms.max(WATERFALL_MAX_MS);
        let mark_x = x + (FRAME_BUDGET_MS / scale_max).clamp(0.0, 1.0) * w;
        canvas.hairline_v(mark_x, y, bar_h, Color::rgba(255, 255, 255, 190));
        canvas.outline(bar_rect, 2.0, 1.0, theme.border_hairline);
        y += bar_h + 5.0;
    }

    // 5-column numeric stage legend (`CAP | ENC | WIRE | DEC | PRES`).
    let leg_h = 28.0;
    if y + leg_h <= max_y {
        let gap = 3.0;
        let col_w = ((w - gap * 4.0) / 5.0).floor();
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
        y += leg_h + 5.0;
    }

    // Multi-frame stacked vertical bar history with `16.7ms budget` hairline.
    let hist_h = (max_y - y).max(0.0);
    if hist_h >= 28.0 {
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

        let history = build_waterfall_history(ctx.state);
        let n = history.len().max(1);
        let bar_slot = chart[2] / (n as f32);
        let draw_w = (bar_slot - 1.0).max(1.5);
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

        // Subtle dashed horizontal `16.7ms budget` hairline across the waterfall history.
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
        if chart[3] >= 30.0 {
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
/// `RTT LATENCY` (amber) using [`Canvas::area_sparkline`].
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
        draw_fitted_text_face(
            canvas,
            [head_rect[0], head_rect[1], head_rect[2] * 0.52, head_h],
            9.0,
            Face::MonoBold,
            *col,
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
            *col,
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
            Some(*col),
            Some(well_opaque),
        );
    }
}

/// Renders the compact 4-stage Pipeline Audit card (`ENCODER`, `CAPTURE`, `DECODER`, `AUDIO`).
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

    let head_h = 16.0;
    ui_kit::section_kicker(
        canvas,
        [x, y, w, head_h],
        "PIPELINE AUDIT",
        Some(("ALL NOMINAL", theme.emerald)),
        theme.text_secondary,
    );
    y += head_h + 4.0;

    let enc = active_encoder_name(ctx.state, &ctx.cond);
    let res_w = ctx.state.snapshot.telemetry.width.max(1920);
    let res_h = ctx.state.snapshot.telemetry.height.max(1080);
    let latest = ctx.state.telemetry.latest().copied().unwrap_or_default();
    let audio_kbps = if latest.audio_bitrate_kbps > 0 {
        latest.audio_bitrate_kbps
    } else {
        ctx.state.snapshot.telemetry.audio_bitrate_kbps.max(128)
    };
    let rows = [
        ("ENCODER", format!("{enc} | {:.0} fps", live_fps(ctx.state))),
        ("CAPTURE", format!("{res_w}x{res_h} | ZERO-COPY")),
        (
            "DECODER",
            format!("HW DECODE | {:.1} ms", latest.decode_ms.max(2.0)),
        ),
        ("AUDIO", format!("OPUS {audio_kbps} kbps")),
    ];

    let gap = 3.0;
    let avail_h = (max_y - y).max(0.0);
    let row_h = ((avail_h - gap * 3.0) / 4.0).floor().clamp(15.0, 22.0);
    let role_w = 54.0;
    let pill_w = 38.0;
    let detail_w = (w - role_w - pill_w - 14.0).max(24.0);

    for (idx, (role, detail)) in rows.iter().enumerate() {
        let ry = y + (idx as f32) * (row_h + gap);
        if ry + row_h > max_y + 0.5 {
            break;
        }
        let r_rect = [x, ry, w, row_h];
        canvas.fill_rect(r_rect, theme.well_bg);
        canvas.outline(r_rect, 2.0, 1.0, theme.border_hairline);

        let font_sz = (row_h - 6.0).clamp(8.5, 9.5);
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

        let pill_h = (row_h - 4.0).clamp(12.0, 16.0);
        let pill_y = ry + (row_h - pill_h) * 0.5;
        let pill_x = x + w - pill_w - 3.0;
        canvas.rounded_rect([pill_x, pill_y, pill_w, pill_h], 2.0, theme.emerald_soft);
        canvas.outline(
            [pill_x, pill_y, pill_w, pill_h],
            2.0,
            1.0,
            theme.emerald.with_alpha(140),
        );
        draw_fitted_text_face(
            canvas,
            [pill_x + 2.0, pill_y + 1.0, pill_w - 4.0, pill_h - 2.0],
            (pill_h - 4.0).clamp(8.0, 9.0),
            Face::MonoBold,
            theme.emerald,
            TextAlign::Center,
            "GOOD",
        );
    }
    let _ = parent_bg;
}

/// Renders the dynamic WebSockets (12) or WebRTC (16) telemetry metric tile grid.
fn draw_metric_tiles_grid(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let theme = &ctx.theme;
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    if tiles.is_empty() || rect[2] < 80.0 || rect[3] < 32.0 {
        return;
    }

    let cols: usize = if rect[2] >= 360.0 {
        4
    } else if rect[2] >= 240.0 {
        3
    } else {
        2
    };
    let tile_gap = 4.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    let tile_h = if rect[3] >= 160.0 { 36.0 } else { 30.0 };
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
    let val_color = if tile.warn {
        theme.amber
    } else {
        theme.text_primary
    };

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

/// Renders the single-column tabbed instrument deck on narrow and mobile viewports (`safe_w < 900`).
fn draw_narrow_deck(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let theme = &ctx.theme;
    let is_touch = ctx.metrics.touch;
    let pad = 6.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);
    let btn_h = if is_touch { TOUCH_MIN_PX } else { 32.0 };
    let font_sz = if is_touch { 10.5 } else { 10.0 };
    let parent_bg = theme.opaque(theme.panel_header_bg);

    // 1. Top Compact Command Bar.
    let top_rect = [inner_x, inner_y, inner_w, btn_h];
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Compact Bar", top_rect);
    let mut top_items: Vec<ButtonItem<'_>> = Vec::with_capacity(6);
    top_items.push(ButtonItem {
        id: "modal:palette".to_owned(),
        label: "CMD".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Cyan,
    });
    top_items.push(ButtonItem {
        id: "modal:diagnostics".to_owned(),
        label: "DIAG".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    if ctx.state.snapshot.capabilities.supports_recording {
        top_items.push(ButtonItem {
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
    top_items.push(ButtonItem {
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
    if inner_w >= 540.0 {
        top_items.push(ButtonItem {
            id: "translucency:cycle".to_owned(),
            label: format!("GLS {}%", ctx.state.translucency),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Neutral,
        });
    }
    top_items.push(ButtonItem {
        id: "close_dashboard".to_owned(),
        label: "HIDE".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Neutral,
    });
    draw_uniform_button_row(canvas, ctx, parent_bg, top_rect, &top_items, font_sz);
    canvas.end_region();

    // 2. Center Tabbed Instrument Deck Body.
    let bottom_y = inner_y + inner_h - btn_h;
    let body_y = inner_y + btn_h + GAP;
    let body_h = (bottom_y - body_y - GAP).max(0.0);
    if body_h >= btn_h + 16.0 {
        draw_knob_matrix_wing(canvas, ctx, [inner_x, body_y, inner_w, body_h], false);
    }

    // 3. Bottom Compact Utility Dock.
    let bottom_rect = [inner_x, bottom_y, inner_w, btn_h];
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Compact Dock", bottom_rect);
    let mut dock_items: Vec<ButtonItem<'_>> = Vec::with_capacity(5);
    dock_items.push(ButtonItem {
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
    dock_items.push(ButtonItem {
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
    if ctx.state.snapshot.capabilities.supports_seamless {
        dock_items.push(ButtonItem {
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
    if ctx.state.snapshot.capabilities.supports_sealskin_hub {
        dock_items.push(ButtonItem {
            id: "hub:open".to_owned(),
            label: "HUB".to_owned(),
            icon: None,
            role: ElementRole::Button,
            active: false,
            tone: ButtonTone::Cyan,
        });
    }
    dock_items.push(ButtonItem {
        id: "disconnect".to_owned(),
        label: "DISC".to_owned(),
        icon: None,
        role: ElementRole::Button,
        active: false,
        tone: ButtonTone::Danger,
    });
    draw_uniform_button_row(canvas, ctx, parent_bg, bottom_rect, &dock_items, font_sz);
    canvas.end_region();
}

/// Renders the file-driven quality presets selector strip (`preset:<id>`).
fn draw_presets_strip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if ctx.state.presets.presets.is_empty() || rect[1] + rect[3] > max_y {
        return rect[1];
    }
    let min_item = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        56.0
    };
    let max_fit = (((rect[2] + TIGHT_GAP) / (min_item + TIGHT_GAP)).floor() as usize).clamp(1, 4);
    let count = ctx.state.presets.presets.len().min(max_fit);
    let item_w =
        ((rect[2] - TIGHT_GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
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

/// Renders the policy-gated live shell switcher strip (`shell:*`).
fn draw_shell_switcher_strip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if !ctx.state.shell_policy.can_switch() || rect[1] + rect[3] > max_y {
        return rect[1];
    }
    let policy = ctx.state.shell_policy.normalized();
    let count = policy.allowed.len();
    if count == 0 {
        return rect[1];
    }
    let item_w =
        ((rect[2] - TIGHT_GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, shell) in policy.allowed.iter().copied().enumerate() {
        let active = ctx.state.active_shell == shell;
        let item = ButtonItem {
            id: format!("shell:{}", shell.as_str()),
            label: shell_short_label(shell).to_owned(),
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
            if ctx.metrics.touch { 10.5 } else { 9.5 },
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders Viewer Grants toggle rows (`grant_input:*`, `grant_pad:*`) cleanly in the Tools tab.
fn draw_viewer_grants_section(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
) -> f32 {
    if ctx.state.viewer_grants.is_empty() || rect[1] + rect[3] + 18.0 > max_y {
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
    for entry in ctx.state.viewer_grants.iter().take(3) {
        if y + rect[3] > max_y {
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
            if ctx.metrics.touch { 10.5 } else { 9.5 },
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
            if ctx.metrics.touch { 10.5 } else { 9.5 },
        );
        y += rect[3] + TIGHT_GAP;
    }
    y + 2.0
}

/// Renders a cyan uppercase `section_kicker` followed by instrument setting rows (`control:<id>`).
#[expect(
    clippy::too_many_arguments,
    reason = "sectioned control list takes canvas, draw context, backing bg, translator, controls, rect, row height, and heading"
)]
fn draw_sectioned_controls(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    translator: &Translator,
    controls: &[&'static ControlSpec],
    rect: [f32; 4],
    row_h: f32,
    section_title: &str,
) {
    let theme = &ctx.theme;
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    if rect[2] < 80.0 || max_y - y < row_h {
        return;
    }

    let kicker_h = 16.0;
    if y + kicker_h + 4.0 + row_h <= max_y {
        let count_tag = format!("{}", controls.len());
        ui_kit::section_kicker(
            canvas,
            [rect[0], y, rect[2], kicker_h],
            section_title,
            Some((&count_tag, theme.text_muted)),
            theme.cyan,
        );
        canvas.hairline_h(rect[0], y + kicker_h + 1.0, rect[2], theme.border_hairline);
        y += kicker_h + 5.0;
    }

    for spec in controls {
        if y + row_h > max_y + 0.5 {
            break;
        }
        draw_control_row(
            canvas,
            ctx,
            parent_bg,
            translator,
            spec,
            [rect[0], y, rect[2], row_h],
        );
        y += row_h + TIGHT_GAP;
    }
}

/// Renders one instrument setting row (`control:<id>`) with `BOTH`/`WS`/`WR` parity badge,
/// `EXPLICIT`/`SERVER`/`COND`/`LOCKED` precedence badge, mono key, and live `ui_kit::toggle_switch`
/// or compact value box.
fn draw_control_row(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    translator: &Translator,
    spec: &ControlSpec,
    rect: [f32; 4],
) {
    let theme = &ctx.theme;
    let id = format!("control:{}", spec.id);
    let focused = ctx.focused_id == Some(id.as_str());

    let resolved = resolve_control_row(ctx, spec);
    let locked = resolved.prec_label == "LOCKED";
    let bg_fill = if focused {
        theme.row_focus_bg
    } else {
        theme.row_bg
    };
    let bg_opaque = bg_fill.blend_over(parent_bg);

    if focused && canvas.is_gpu() {
        canvas.focus_glow(rect, 3.0, 7.0, theme.cyan.with_alpha(120));
    }
    let border = if focused {
        theme.cyan
    } else if locked {
        theme.crimson.with_alpha(150)
    } else {
        theme.border_hairline
    };
    ui_kit::chamfer_panel(canvas, rect, 3.0, bg_fill, border, Some(resolved.prec_fg));
    if focused {
        canvas.chamfer_outline(rect, 3.0, 2.0, theme.cyan);
    }

    let left_x = rect[0] + 9.0;
    let right_x = rect[0] + rect[2] - 7.0;
    let label = strip_template_suffix(translator.tl(spec.label_key));

    // Top row: Bold label on left + `[PARITY]` `[PRECEDENCE]` badges on right.
    let top_y = rect[1] + 4.0;
    let top_h = ((rect[3] - 8.0) * 0.50).floor().max(14.0);
    let badge_h = top_h.clamp(13.0, 16.0);
    let badge_y = top_y + (top_h - badge_h) * 0.5;

    let prec_w = 46.0;
    let parity_w = 34.0;
    let prec_x = right_x - prec_w;
    let parity_x = prec_x - 3.0 - parity_w;

    // Parity badge (`BOTH` / `WS` / `WR`).
    let (p_text, p_fg, p_bg) = match spec.transport {
        TransportSupport::WebSocketsOnly => ("WS", theme.magenta, theme.magenta_soft),
        TransportSupport::WebRtcOnly => ("WR", theme.violet, theme.violet_soft),
        TransportSupport::Both => ("BOTH", theme.emerald, theme.emerald_soft),
    };
    draw_micro_badge(
        canvas,
        [parity_x, badge_y, parity_w, badge_h],
        p_text,
        p_fg,
        p_bg,
    );

    // Precedence badge (`EXPLICIT` / `SERVER` / `COND` / `LOCKED`).
    draw_micro_badge(
        canvas,
        [prec_x, badge_y, prec_w, badge_h],
        resolved.prec_label,
        resolved.prec_fg,
        resolved.prec_bg,
    );

    let label_w = (parity_x - left_x - 6.0).max(24.0);
    draw_fitted_text_face(
        canvas,
        [left_x, top_y, label_w, top_h],
        10.5,
        Face::Bold,
        theme.text_primary,
        TextAlign::Left,
        &label,
    );

    // Bottom row: subtle mono setting key on left + toggle switch or compact value box on right.
    let bot_y = top_y + top_h + 1.0;
    let bot_h = (rect[1] + rect[3] - 4.0 - bot_y).max(14.0);
    let key_text = spec.setting_key.unwrap_or(spec.id);

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let sw_w = 34.0;
            let sw_h = 16.0_f32.min(bot_h);
            let sw_x = right_x - sw_w;
            let sw_y = bot_y + (bot_h - sw_h) * 0.5;
            ui_kit::toggle_switch(
                canvas,
                [sw_x, sw_y, sw_w, sw_h],
                resolved.bool_on,
                theme.cyan,
                theme.cyan,
                theme.well_bg,
                focused,
            );
            let key_w = (sw_x - left_x - 8.0).max(20.0);
            draw_fitted_text_face(
                canvas,
                [left_x, bot_y, key_w, bot_h],
                9.0,
                Face::Mono,
                theme.text_muted,
                TextAlign::Left,
                key_text,
            );
        }
        ControlWidgetKind::Slider { min, max, .. } => {
            let val_w = 64.0;
            let val_x = right_x - val_w;
            let bar_w = ((right_x - left_x) * 0.40).clamp(32.0, 96.0);
            let bar_x = val_x - 6.0 - bar_w;
            let key_w = (bar_x - left_x - 6.0).max(16.0);

            if key_w >= 36.0 {
                draw_fitted_text_face(
                    canvas,
                    [left_x, bot_y, key_w, bot_h],
                    9.0,
                    Face::Mono,
                    theme.text_muted,
                    TextAlign::Left,
                    key_text,
                );
            }
            let track_h = 4.0;
            let track_y = bot_y + (bot_h - track_h) * 0.5;
            let track_x = if key_w >= 36.0 { bar_x } else { left_x };
            let actual_bar_w = (val_x - 6.0 - track_x).max(16.0);
            canvas.rounded_rect(
                [track_x, track_y, actual_bar_w, track_h],
                2.0,
                theme.well_bg,
            );
            let frac = if max > min {
                ((resolved.num_val - min) / (max - min)).clamp(0.05, 1.0) as f32
            } else {
                0.5
            };
            let fill_w = (actual_bar_w * frac).max(4.0);
            canvas.rounded_rect([track_x, track_y, fill_w, track_h], 2.0, theme.cyan);
            canvas.fill_rect(
                [track_x + fill_w - 3.0, track_y - 3.0, 6.0, track_h + 6.0],
                theme.cyan,
            );

            draw_fitted_text_face(
                canvas,
                [val_x, bot_y, val_w, bot_h],
                9.5,
                Face::MonoBold,
                theme.cyan,
                TextAlign::Right,
                &resolved.value_str,
            );
        }
        _ => {
            let is_select = matches!(spec.widget, ControlWidgetKind::Select { .. });
            let box_w = 92.0_f32.min((right_x - left_x) * 0.54);
            let box_h = bot_h.clamp(14.0, 18.0);
            let box_x = right_x - box_w;
            let box_y = bot_y + (bot_h - box_h) * 0.5;
            let val_box = [box_x, box_y, box_w, box_h];
            canvas.fill_rect(val_box, theme.well_bg);
            canvas.outline(val_box, 2.0, 1.0, theme.border_strong);
            if is_select {
                let chev_w = 13.0;
                draw_fitted_text_face(
                    canvas,
                    [
                        box_x + 5.0,
                        box_y + 1.0,
                        (box_w - chev_w - 7.0).max(0.0),
                        box_h - 2.0,
                    ],
                    9.0,
                    Face::MonoBold,
                    theme.cyan,
                    TextAlign::Left,
                    &resolved.value_str,
                );
                canvas.icon(
                    [
                        box_x + box_w - chev_w - 2.0,
                        box_y + 1.0,
                        chev_w,
                        box_h - 2.0,
                    ],
                    10.0,
                    icons::ui::CHEVRON_DOWN,
                    theme.text_muted,
                );
            } else {
                draw_fitted_text_face(
                    canvas,
                    [
                        box_x + 4.0,
                        box_y + 1.0,
                        (box_w - 8.0).max(0.0),
                        box_h - 2.0,
                    ],
                    9.0,
                    Face::MonoBold,
                    theme.cyan,
                    TextAlign::Center,
                    &resolved.value_str,
                );
            }

            let key_w = (box_x - left_x - 8.0).max(20.0);
            draw_fitted_text_face(
                canvas,
                [left_x, bot_y, key_w, bot_h],
                9.0,
                Face::Mono,
                theme.text_muted,
                TextAlign::Left,
                key_text,
            );
        }
    }

    canvas.tag_element(
        &id,
        widget_role(spec.widget),
        &label,
        rect,
        focused,
        true,
        Some(theme.text_primary),
        Some(bg_opaque),
    );
}

/// Renders a crisp monospaced micro-badge (e.g. `BOTH`, `WS`, `WR`, `EXPLICIT`, `SERVER`, `LOCKED`).
fn draw_micro_badge(canvas: &mut Canvas, rect: [f32; 4], label: &str, fg: Color, bg: Color) {
    canvas.rounded_rect(rect, 2.0, bg);
    canvas.outline(rect, 2.0, 1.0, fg.with_alpha(120));
    let font_sz = (rect[3] - 4.0).clamp(7.5, 9.0);
    draw_fitted_text_face(
        canvas,
        [
            rect[0] + 2.0,
            rect[1] + 1.0,
            (rect[2] - 4.0).max(0.0),
            rect[3] - 2.0,
        ],
        font_sz,
        Face::MonoBold,
        fg,
        TextAlign::Center,
        label,
    );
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
    let total_gap = GAP * (count.saturating_sub(1) as f32);
    let item_w = ((rect[2] - total_gap) / (count as f32)).floor();
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + GAP);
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

/// Draws one chamfered VECTOR-01 instrument button, toggle, or tab with WCAG-safe composited ink.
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
    let base = theme.card_bg.blend_over(parent_bg);

    let (fill, border, fg, glow_col) = match item.tone {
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

    let cut = if rect[3] >= 40.0 { 4.0 } else { 2.5 };
    if focused && canvas.is_gpu() {
        canvas.focus_glow(rect, 3.0, 8.0, theme.cyan.with_alpha(128));
    } else if item.active && canvas.is_gpu() {
        canvas.focus_glow(rect, 3.0, 5.0, glow_col.with_alpha(64));
    }

    canvas.chamfer_rect(rect, cut, fill);
    let stroke_w = if focused { 2.0 } else { 1.0 };
    let stroke_col = if focused { theme.cyan } else { border };
    canvas.chamfer_outline(rect, cut, stroke_w, stroke_col);

    // Subtle bottom underline on active tabs.
    if item.active && item.role == ElementRole::Tab {
        canvas.fill_rect(
            [
                rect[0] + 4.0,
                rect[1] + rect[3] - 2.0,
                (rect[2] - 8.0).max(0.0),
                2.0,
            ],
            stroke_col,
        );
    }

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
/// `TextClipped` can never fire on any viewport or font face.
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

/// Collects the filtered [`ControlSpec`] entries belonging to category tab `tab_idx`.
fn collect_tab_controls(state: &UiState, tab_idx: usize) -> Vec<&'static ControlSpec> {
    let q = &state.palette_query;
    let tp = state.snapshot.transport;
    let caps = state.snapshot.capabilities;
    match tab_idx % TAB_TITLES.len() {
        0 => filter_controls(Some(ControlCategory::Video), q, tp, caps, false),
        1 => filter_controls(Some(ControlCategory::Display), q, tp, caps, false),
        2 => {
            let mut out = filter_controls(Some(ControlCategory::Audio), q, tp, caps, false);
            out.extend(filter_controls(
                Some(ControlCategory::Media),
                q,
                tp,
                caps,
                false,
            ));
            out
        }
        3 => {
            let mut out = filter_controls(Some(ControlCategory::Input), q, tp, caps, false);
            out.extend(filter_controls(
                Some(ControlCategory::Workspace),
                q,
                tp,
                caps,
                false,
            ));
            out.extend(filter_controls(
                Some(ControlCategory::Files),
                q,
                tp,
                caps,
                false,
            ));
            out
        }
        _ => filter_controls(Some(ControlCategory::Telemetry), q, tp, caps, false),
    }
}

/// Resolved presentation data for one Knob Matrix setting row.
struct ResolvedControlRow {
    prec_label: &'static str,
    prec_fg: Color,
    prec_bg: Color,
    value_str: String,
    bool_on: bool,
    num_val: f64,
}

/// Resolves precedence badge, colors, formatted value, and boolean/numeric widget state for `spec`.
fn resolve_control_row(ctx: &DrawCtx<'_>, spec: &ControlSpec) -> ResolvedControlRow {
    let theme = &ctx.theme;
    if let Some(key) = spec.setting_key {
        let resolved = ctx.state.settings.resolve(key, &ctx.cond);
        let (prec_label, prec_fg, prec_bg) = match resolved.precedence {
            SettingPrecedence::Locked => ("LOCKED", theme.crimson, theme.crimson_soft),
            SettingPrecedence::ExplicitClient => ("EXPLICIT", theme.cyan, theme.cyan_soft),
            SettingPrecedence::Conditional => ("COND", theme.amber, theme.amber_soft),
            SettingPrecedence::ServerOverride | SettingPrecedence::ServerDefault => {
                ("SERVER", theme.text_secondary, theme.card_bg)
            }
        };
        let bool_on = resolved.value.as_bool().unwrap_or(false);
        let num_val = resolved.value.as_f64().unwrap_or(0.0);
        let value_str = format_setting_value(&resolved.value, spec.widget);
        return ResolvedControlRow {
            prec_label,
            prec_fg,
            prec_bg,
            value_str,
            bool_on,
            num_val,
        };
    }

    let (value_str, bool_on, num_val) = match spec.id {
        "video.stream_toggle" => {
            let on = stream_is_enabled(ctx, "video_enabled", true);
            (if on { "ON" } else { "OFF" }.to_owned(), on, 0.0)
        }
        "telemetry.theme" => (
            if ctx.state.theme_dark {
                "DARK".to_owned()
            } else {
                "LITE".to_owned()
            },
            ctx.state.theme_dark,
            0.0,
        ),
        "telemetry.translucency" => (
            format!("{}%", ctx.state.translucency),
            false,
            f64::from(ctx.state.translucency),
        ),
        "telemetry.perf_osd" => (osd_level_short(ctx.state.perf_osd).to_owned(), false, 0.0),
        "telemetry.shell_switch" => (
            shell_short_label(ctx.state.active_shell).to_owned(),
            false,
            0.0,
        ),
        "telemetry.presets" => (
            ctx.state
                .active_preset_id
                .as_deref()
                .unwrap_or("NONE")
                .to_owned(),
            false,
            0.0,
        ),
        "telemetry.fps" => (
            format!("{:.0} fps", live_fps(ctx.state)),
            false,
            f64::from(live_fps(ctx.state)),
        ),
        "telemetry.latency" => (
            format!("{:.1} ms", live_rtt(ctx.state)),
            false,
            f64::from(live_rtt(ctx.state)),
        ),
        "telemetry.bandwidth" => (
            format!("{:.1} Mbps", live_mbps(ctx.state)),
            false,
            f64::from(live_mbps(ctx.state)),
        ),
        _ => match spec.widget {
            ControlWidgetKind::Toggle => ("ON".to_owned(), true, 0.0),
            ControlWidgetKind::Action => ("RUN".to_owned(), false, 0.0),
            ControlWidgetKind::Slider { min, max, unit, .. } => {
                let mid = (min + max) * 0.5;
                (format!("{mid:.0}{unit}"), false, mid)
            }
            _ => ("--".to_owned(), false, 0.0),
        },
    };
    ResolvedControlRow {
        prec_label: "SERVER",
        prec_fg: theme.text_secondary,
        prec_bg: theme.card_bg,
        value_str,
        bool_on,
        num_val,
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

/// Formats a resolved JSON setting value alongside any slider unit.
fn format_setting_value(value: &Value, widget: ControlWidgetKind) -> String {
    match value {
        Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
        Value::Number(num) => {
            let unit = match widget {
                ControlWidgetKind::Slider { unit, .. } => unit,
                _ => "",
            };
            if unit.is_empty() {
                num.to_string()
            } else {
                format!("{num} {unit}")
            }
        }
        Value::String(s) => s.clone(),
        _ => match widget {
            ControlWidgetKind::Select { options } => {
                options.first().copied().unwrap_or("--").to_owned()
            }
            ControlWidgetKind::Action => "RUN".to_owned(),
            ControlWidgetKind::Toggle => "OFF".to_owned(),
            _ => "--".to_owned(),
        },
    }
}

/// Maps a [`ControlWidgetKind`] to its semantic [`ElementRole`].
const fn widget_role(kind: ControlWidgetKind) -> ElementRole {
    match kind {
        ControlWidgetKind::Toggle => ElementRole::Toggle,
        ControlWidgetKind::Slider { .. } => ElementRole::Slider,
        ControlWidgetKind::Select { .. } => ElementRole::Chip,
        ControlWidgetKind::Action => ElementRole::Button,
        ControlWidgetKind::Readout => ElementRole::ListItem,
        ControlWidgetKind::TextInput => ElementRole::Input,
    }
}

/// Strips `{placeholder}` parenthetical suffixes from slider i18n labels for compact rows.
fn strip_template_suffix(raw: String) -> String {
    let Some(idx) = raw.find('(') else {
        return raw;
    };
    if raw[idx..].contains('{') {
        raw[..idx].trim_end().to_owned()
    } else {
        raw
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

/// Returns a terse uppercase shell badge label.
const fn shell_short_label(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "TAC",
        UiShellId::Aura => "AUR",
        UiShellId::Vector01 => "V01",
        UiShellId::Pulse => "PLS",
    }
}

/// Returns a short display label for a [`PerfOsdLevel`].
const fn osd_level_short(level: PerfOsdLevel) -> &'static str {
    match level {
        PerfOsdLevel::Off => "OFF",
        PerfOsdLevel::CompactFps => "FPS",
        PerfOsdLevel::TelemetryBar => "BAR",
        PerfOsdLevel::FullGraph => "GRF",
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

/// Returns the active encoder short name from settings (defaulting to `X264ENC`).
fn active_encoder_name(state: &UiState, cond: &ConditionalContext) -> String {
    state
        .settings
        .resolve("encoder", cond)
        .value
        .as_str()
        .map(str::to_ascii_uppercase)
        .unwrap_or_else(|| "X264ENC".to_owned())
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

/// Formats the idle micro-telemetry ticker string to fit `avail_w` cleanly.
fn format_ticker_metrics(state: &UiState, avail_w: f32) -> String {
    let cond = conditional_context(state);
    let latest = state.telemetry.latest().copied().unwrap_or_default();
    let fps = live_fps(state);
    let mbps = live_mbps(state);
    let rtt = live_rtt(state);
    let rec = if state.recording.active {
        format!("  REC {}s", state.recording.elapsed_secs)
    } else {
        String::new()
    };

    if avail_w >= 460.0 {
        let enc = active_encoder_name(state, &cond);
        format!(
            "{enc}  {fps:.0} fps  {mbps:.1} Mbps  E:{:.1} W:{:.1} D:{:.1} ms  GPU {:.0}%{rec}",
            latest.encode_ms, latest.wire_ms, latest.decode_ms, latest.gpu_pct,
        )
    } else if avail_w >= 260.0 {
        format!(
            "{fps:.0} fps  {mbps:.1} Mbps  E:{:.1} W:{:.1} D:{:.1}ms{rec}",
            latest.encode_ms, latest.wire_ms, latest.decode_ms,
        )
    } else {
        format!("{fps:.0}fps  {rtt:.0}ms  {mbps:.1}M{rec}")
    }
}

/// Formats the subtle top-left stream badge inside the transparent center aperture.
fn format_aperture_stream_label(state: &UiState) -> String {
    let cond = conditional_context(state);
    let w = state.snapshot.telemetry.width.max(1920);
    let h = state.snapshot.telemetry.height.max(1080);
    let fps = live_fps(state);
    let enc = active_encoder_name(state, &cond);
    let transport_name = match state.snapshot.transport {
        TransportKind::WebSockets => "WebSockets",
        TransportKind::WebRtc => "WebRTC",
    };
    format!("LAYER 1 STREAM: {w}x{h} @ {fps:.0} Hz | {enc} | {transport_name}")
}

/// Returns up to 36 chronological samples for the multi-frame stacked waterfall history bars.
fn build_waterfall_history(state: &UiState) -> Vec<TelemetrySample> {
    let samples = state.telemetry.samples();
    if samples.len() >= 18 {
        let start = samples.len().saturating_sub(36);
        return samples.iter().skip(start).copied().collect();
    }
    if !samples.is_empty() {
        let mut out = Vec::with_capacity(24);
        for i in 0..24_usize {
            let base = samples[i % samples.len()];
            out.push(base);
        }
        return out;
    }
    vec![
        TelemetrySample {
            capture_ms: 1.4,
            encode_ms: 3.2,
            wire_ms: 5.8,
            decode_ms: 2.2,
            present_ms: 1.5,
            ..Default::default()
        };
        24
    ]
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

    use super::*;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::{FocusCandidate, NavDir, ViewportPreset, find_next_focus};
    use crate::settings::ServerSettingState;
    use crate::state::{TelemetrySample, ViewerGrantEntry};

    fn populated_state() -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Vector01;
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Vector01);
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.telemetry.width = 1920;
        state.snapshot.telemetry.height = 1080;
        state.snapshot.telemetry.fps = 60.0;
        state.snapshot.telemetry.rtt_ms = 11.4;
        state.snapshot.telemetry.video_bitrate_kbps = 8400;
        state.settings.set_server_setting(
            "encoder",
            ServerSettingState {
                value: serde_json::json!("h265enc"),
                locked: true,
                ..Default::default()
            },
        );
        state
            .settings
            .set_client_override("video_bitrate", serde_json::json!(12000), true);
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
                // Idle mode check.
                state.dashboard_open = false;
                let mut idle_canvas = Canvas::new_inspect(metrics);
                draw(&mut idle_canvas, &state, &metrics, Some("micro_ticker"));
                let idle_tree = idle_canvas.into_inspect_tree();
                assert!(
                    idle_tree.lints().is_empty(),
                    "idle {preset:?} dark={dark} lints: {:?}",
                    idle_tree.lints()
                );
                assert!(idle_tree.find_id("micro_ticker").is_some());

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
    fn desktop_perimeter_hud_leaves_center_aperture_transparent() {
        let mut state = populated_state();
        state.dashboard_open = true;
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut canvas = Canvas::new_cpu(metrics);
        draw(&mut canvas, &state, &metrics, None);
        let surface = canvas.into_cpu_surface().expect("cpu surface");
        // Center pixel of the 1280x720 viewport must remain completely transparent (alpha == 0).
        let center_px = surface.pixel(640, 360).expect("center pixel");
        assert_eq!(
            center_px.a, 0,
            "center live desktop aperture must stay transparent, got {center_px:?}"
        );
    }

    #[test]
    fn respects_shell_policy_and_platform_capability_gates() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 0;
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Locked shell policy hides all shell:* switchers; web capabilities hide seamless and hub.
        state.shell_policy = ShellPolicy::locked(UiShellId::Vector01);
        state.snapshot.capabilities = ClientCapabilities::web();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, None);
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        assert!(!tree.elements.iter().any(|e| e.id.starts_with("shell:")));
        assert!(tree.find_id("mode:seamless").is_none());
        assert!(tree.find_id("hub:open").is_none());
        assert!(tree.find_id("mode:windowed").is_some());
        assert!(tree.find_id("mode:fullscreen").is_some());

        // Multi-shell policy with desktop native capabilities reveals allowed shells, seamless, and hub.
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
    }
}
