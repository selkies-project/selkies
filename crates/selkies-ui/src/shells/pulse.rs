/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PULSE shell (Proposal 04): Unified-Input Console & Native OSD.
//!
//! Renders a kinetic-obsidian console overlay designed for effortless 4-way gamepad, keyboard,
//! mouse, and touch operation:
//! - **Idle (`!state.dashboard_open`)**: a compact top-right corner notch (`corner_notch`) plus an
//!   optional 4-level MangoHud-style performance OSD in the top-left safe area when
//!   `state.perf_osd` is [`PerfOsdLevel::CompactFps`], [`PerfOsdLevel::TelemetryBar`], or
//!   [`PerfOsdLevel::FullGraph`].
//! - **Open (`state.dashboard_open`)**: a Dual-Wing Native OSD with glowing GPU focus halos
//!   (`canvas.glow_rect`), an Input Ownership banner (`STREAMING` / `OSD` / `LOCK`), a Left Quick
//!   Session Rail aligned row-for-row with a Right Bumper-Tabbed Config Blade (`Video`, `Display`,
//!   `Audio`, `Tools`, `Stats`), Viewer Grants P1-P4 slots, and a bottom adaptive input legend.
//!   Narrow portrait viewports (`width < 760`) stack the Quick Session Rail above the Config Blade
//!   strictly inside the safe area with at least 48x48 px touch targets.

use serde_json::Value;

use crate::contract::{DisplayMode, InputOwnership, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::i18n::Translator;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{PerfOsdLevel, TelemetryTile, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};

/// Minimum interactive hit-target extent on touch viewports.
const TOUCH_MIN_PX: f32 = 48.0;

/// Minimum spacing between adjacent interactive elements to guarantee zero hit overlap.
const GAP: f32 = 6.0;

/// Width threshold below which PULSE stacks the Quick Session Rail above the Config Blade.
const DUAL_WING_BREAKPOINT: u32 = 760;

/// Five bumper tab labels in canonical order (`0..5`).
const TAB_TITLES: [&str; 5] = ["Video", "Display", "Audio", "Tools", "Stats"];

/// Abbreviated bumper tab labels for narrow portrait screens.
const TAB_SHORT: [&str; 5] = ["Vid", "Dsp", "Aud", "Tls", "Sts"];

/// Single quick-action entry rendered inside the Left Quick Session Rail.
struct QuickBtn {
    id: &'static str,
    label: String,
    role: ElementRole,
    active: bool,
    danger: bool,
}

/// Renders one complete PULSE frame onto `canvas` for `state`, `metrics`, and `focused_id`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let mode = if state.theme_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    let palette = ShellPalette::for_shell(
        UiShellId::Pulse,
        mode,
        translucency_tier(state.translucency),
    );
    let safe = metrics.safe_rect();
    if safe[2] < 48.0 || safe[3] < 48.0 {
        return;
    }

    if !state.dashboard_open {
        draw_idle_overlay(canvas, state, metrics, &palette, safe, focused_id);
        return;
    }

    if metrics.width >= DUAL_WING_BREAKPOINT && safe[2] >= 680.0 {
        draw_dual_wing_osd(canvas, state, metrics, &palette, safe, focused_id);
    } else {
        draw_stacked_portrait_osd(canvas, state, metrics, &palette, safe, focused_id);
    }
}

/// Maps percentage translucency (`0..=100`) to a [`Translucency`] tier.
fn translucency_tier(pct: u8) -> Translucency {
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

/// Renders the idle top-right corner notch and optional 4-level MangoHud-style performance OSD.
fn draw_idle_overlay(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 6.0;
    let notch_w =
        if metrics.touch { 88.0_f32 } else { 74.0 }.min((safe[2] - pad * 2.0).max(TOUCH_MIN_PX));
    let notch_h =
        if metrics.touch { TOUCH_MIN_PX } else { 28.0 }.min((safe[3] - pad * 2.0).max(20.0));
    let notch_x = safe[0] + safe[2] - notch_w - pad;
    let notch_y = safe[1] + pad;
    let notch_rect = [notch_x, notch_y, notch_w, notch_h];

    // Optional MangoHud-style Performance OSD in top-left safe area, never overlapping corner_notch.
    if state.perf_osd != PerfOsdLevel::Off {
        let osd_x = safe[0] + pad;
        let osd_y = safe[1] + pad;
        let max_osd_w = (notch_x - osd_x - 8.0).max(0.0);
        let max_osd_h = (safe[3] - pad * 2.0).max(0.0);
        if max_osd_w >= 96.0 && max_osd_h >= 24.0 {
            draw_perf_osd(canvas, state, palette, [osd_x, osd_y, max_osd_w, max_osd_h]);
        }
    }

    // Top-right corner notch (`corner_notch`).
    canvas.begin_region(RegionKind::IdleIndicator, "Pulse Corner Notch", notch_rect);
    let bg_opaque = palette.surface_1.blend_over(palette.bg_canvas);
    let focused = focused_id == Some("corner_notch");
    if focused {
        canvas.glow_rect(notch_rect, 8.0, palette.focus_halo);
    }
    canvas.rounded_rect(notch_rect, 8.0, palette.surface_1);
    let border = if focused {
        palette.focus_halo
    } else if state.recording.active {
        palette.danger
    } else {
        palette.border_strong
    };
    canvas.outline(notch_rect, 8.0, if focused { 2.0 } else { 1.0 }, border);

    // Status accent dot.
    let dot_col = if state.recording.active {
        palette.danger
    } else {
        palette.accent
    };
    let dot_y = notch_rect[1] + (notch_rect[3] - 8.0) * 0.5;
    canvas.rounded_rect([notch_rect[0] + 10.0, dot_y, 8.0, 8.0], 4.0, dot_col);

    let notch_label = if state.recording.active { "REC" } else { "OSD" };
    draw_fitted_text(
        canvas,
        [
            notch_rect[0] + 22.0,
            notch_rect[1] + 2.0,
            (notch_rect[2] - 28.0).max(0.0),
            (notch_rect[3] - 4.0).max(0.0),
        ],
        if metrics.touch { 13.0 } else { 11.0 },
        palette.text_primary,
        TextAlign::Center,
        notch_label,
    );

    canvas.tag_element(
        "corner_notch",
        ElementRole::Beacon,
        notch_label,
        notch_rect,
        focused,
        true,
        Some(palette.text_primary),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the MangoHud-style Performance OSD for `CompactFps`, `TelemetryBar`, or `FullGraph`.
fn draw_perf_osd(canvas: &mut Canvas, state: &UiState, palette: &ShellPalette, bounds: [f32; 4]) {
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    let fps = live_fps(state);
    let rtt = live_rtt(state);
    let mbps = live_mbps(state);
    let (gpu, cpu, mem) = live_resource_pcts(state);

    match state.perf_osd {
        PerfOsdLevel::Off => {}
        PerfOsdLevel::CompactFps => {
            let rect = [
                bounds[0],
                bounds[1],
                bounds[2].min(176.0),
                28.0_f32.min(bounds[3]),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Compact FPS OSD", rect);
            canvas.rounded_rect(rect, 6.0, palette.surface_1);
            canvas.outline(rect, 6.0, 1.0, palette.border_subtle);
            let txt = format!("{fps:.0} FPS | {rtt:.0} ms");
            draw_fitted_text(
                canvas,
                [rect[0] + 8.0, rect[1] + 2.0, rect[2] - 16.0, rect[3] - 4.0],
                11.0,
                palette.success,
                TextAlign::Left,
                &txt,
            );
            canvas.tag_element(
                "pulse_perf_osd",
                ElementRole::Label,
                &txt,
                rect,
                false,
                false,
                Some(palette.success),
                Some(s1),
            );
            canvas.end_region();
        }
        PerfOsdLevel::TelemetryBar => {
            let rect = [
                bounds[0],
                bounds[1],
                bounds[2].min(430.0),
                30.0_f32.min(bounds[3]),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Telemetry Bar OSD", rect);
            canvas.rounded_rect(rect, 6.0, palette.surface_1);
            canvas.outline(rect, 6.0, 1.0, palette.border_strong);
            let txt =
                format!("{fps:.0} FPS | {rtt:.0}ms | {mbps:.1}M | GPU {gpu:.0}% | CPU {cpu:.0}%");
            draw_fitted_text(
                canvas,
                [rect[0] + 8.0, rect[1] + 2.0, rect[2] - 16.0, rect[3] - 4.0],
                11.0,
                palette.text_primary,
                TextAlign::Left,
                &txt,
            );
            canvas.tag_element(
                "pulse_perf_osd",
                ElementRole::Label,
                &txt,
                rect,
                false,
                false,
                Some(palette.text_primary),
                Some(s1),
            );
            canvas.end_region();
        }
        PerfOsdLevel::FullGraph => {
            let rect = [
                bounds[0],
                bounds[1],
                bounds[2].min(276.0),
                bounds[3].min(144.0),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Full Graph OSD", rect);
            canvas.rounded_rect(rect, 8.0, palette.surface_1);
            canvas.outline(rect, 8.0, 1.0, palette.border_strong);

            let pad = 8.0;
            let x = rect[0] + pad;
            let mut y = rect[1] + pad;
            let w = (rect[2] - pad * 2.0).max(0.0);
            let max_y = rect[1] + rect[3] - pad;

            let hdr = format!("{fps:.0} FPS  {rtt:.0}ms  {mbps:.1} Mbps");
            draw_fitted_text(
                canvas,
                [x, y, w, 14.0],
                10.5,
                palette.accent,
                TextAlign::Left,
                &hdr,
            );
            y += 18.0;

            let spark_h = (max_y - y - 54.0).clamp(24.0, 52.0);
            if y + spark_h <= max_y {
                let spark_rect = [x, y, w, spark_h];
                canvas.rounded_rect(spark_rect, 4.0, palette.surface_2);
                let series = state.telemetry.fps_series();
                let max_val = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
                if series.is_empty() {
                    canvas.sparkline(spark_rect, &[fps.max(1.0)], max_val, palette.focus_halo);
                } else {
                    let start = series.len().saturating_sub(48);
                    canvas.sparkline(spark_rect, &series[start..], max_val, palette.focus_halo);
                }
                y += spark_h + 6.0;
            }

            draw_resource_bars(
                canvas,
                palette,
                [x, y, w, (max_y - y).max(0.0)],
                gpu,
                cpu,
                mem,
            );

            canvas.tag_element(
                "pulse_perf_osd",
                ElementRole::Chart,
                "Pulse Performance Graph",
                rect,
                false,
                false,
                Some(palette.text_primary),
                Some(s1),
            );
            canvas.end_region();
        }
    }
}

/// Renders the Dual-Wing Native OSD (`width >= 760` and `safe_w >= 680`).
fn draw_dual_wing_osd(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = if safe[3] < 450.0 { 6.0 } else { 10.0 };
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let banner_h = 22.0;
    let legend_h = 18.0;
    let wings_y = inner_y + banner_h + 4.0;
    let wings_h = (inner_h - banner_h - legend_h - 8.0).max(0.0);
    let legend_y = wings_y + wings_h + 4.0;

    // 1. Top Input Ownership Banner (non-interactive).
    draw_ownership_banner(
        canvas,
        state,
        palette,
        [inner_x, inner_y, inner_w, banner_h],
    );

    // 2. Dual Wings aligned row-for-row so Left/Right gamepad moves stay strictly horizontal.
    let wing_gap = 8.0;
    let compact_h = wings_h < 420.0;
    let left_ratio = if compact_h { 0.36 } else { 0.34 };
    let left_w = ((inner_w - wing_gap) * left_ratio)
        .floor()
        .clamp(244.0, 380.0);
    let right_w = (inner_w - wing_gap - left_w).max(0.0);

    let row_h = if metrics.touch { TOUCH_MIN_PX } else { 36.0 };
    let left_cols = if compact_h { 3 } else { 2 };

    let left_rect = [inner_x, wings_y, left_w, wings_h];
    let right_rect = [inner_x + left_w + wing_gap, wings_y, right_w, wings_h];

    draw_left_quick_wing(
        canvas, state, metrics, palette, left_rect, row_h, left_cols, focused_id,
    );
    draw_right_config_wing(
        canvas, state, metrics, palette, right_rect, row_h, focused_id,
    );

    // 3. Bottom Adaptive Input Legend Bar (non-interactive).
    draw_input_legend(canvas, palette, [inner_x, legend_y, inner_w, legend_h]);
}

/// Renders the stacked portrait OSD on narrow viewports (`width < 760`).
fn draw_stacked_portrait_osd(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 6.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 34.0 };
    let banner_h = 22.0;
    let legend_h = 18.0;

    // 1. Top Input Ownership Banner.
    draw_ownership_banner(
        canvas,
        state,
        palette,
        [inner_x, inner_y, inner_w, banner_h],
    );

    // 2. Stacked Quick Session Rail (3 compact horizontal rows of 48px+ targets).
    let rail_y = inner_y + banner_h + 4.0;
    let rail_pad = 6.0;
    let rail_h = rail_pad * 2.0 + btn_h * 3.0 + GAP * 2.0;
    let rail_rect = [inner_x, rail_y, inner_w, rail_h];
    draw_portrait_quick_rail(
        canvas, state, metrics, palette, rail_rect, btn_h, focused_id,
    );

    // 3. Stacked Bumper-Tabbed Config Blade below Quick Rail.
    let legend_y = inner_y + inner_h - legend_h;
    let blade_y = rail_y + rail_h + GAP;
    let blade_h = (legend_y - blade_y - 4.0).max(0.0);
    if blade_h >= btn_h + 12.0 {
        draw_right_config_wing(
            canvas,
            state,
            metrics,
            palette,
            [inner_x, blade_y, inner_w, blade_h],
            btn_h,
            focused_id,
        );
    }

    // 4. Bottom Input Legend Bar.
    draw_input_legend(canvas, palette, [inner_x, legend_y, inner_w, legend_h]);
}

/// Renders the non-interactive Input Ownership status banner at the top of PULSE.
fn draw_ownership_banner(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Osd, "Pulse Ownership Banner", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.grad_h(rect, 6.0, palette.surface_1, palette.surface_2);
    canvas.outline(rect, 6.0, 1.0, palette.border_subtle);

    let (owner_label, owner_col) = match state.snapshot.input_ownership {
        InputOwnership::Streaming => ("STREAMING", palette.success),
        InputOwnership::OsdCaptured => ("OSD", palette.focus_halo),
        InputOwnership::GamingLock => ("LOCK", palette.warning),
        InputOwnership::Hub => ("HUB", palette.accent),
    };

    let pill_w = 88.0_f32.min(rect[2] * 0.35);
    let pill_rect = [rect[0] + 4.0, rect[1] + 2.0, pill_w, rect[3] - 4.0];
    canvas.rounded_rect(pill_rect, 4.0, palette.surface_3);
    draw_fitted_text(
        canvas,
        [
            pill_rect[0] + 4.0,
            pill_rect[1] + 1.0,
            pill_rect[2] - 8.0,
            pill_rect[3] - 2.0,
        ],
        10.0,
        owner_col,
        TextAlign::Center,
        owner_label,
    );

    let status = format!(
        "PULSE // {}  {:.0} FPS  {:.0}ms  OSD:{}",
        transport_tag(state.snapshot.transport),
        live_fps(state),
        live_rtt(state),
        osd_level_short(state.perf_osd),
    );
    draw_fitted_text(
        canvas,
        [
            pill_rect[0] + pill_rect[2] + 8.0,
            rect[1] + 2.0,
            (rect[2] - pill_rect[2] - 16.0).max(0.0),
            rect[3] - 4.0,
        ],
        10.0,
        palette.text_primary,
        TextAlign::Left,
        &status,
    );

    canvas.tag_element(
        "pulse_ownership_banner",
        ElementRole::Label,
        owner_label,
        rect,
        false,
        false,
        Some(palette.text_primary),
        Some(s1),
    );
    canvas.end_region();
}

/// Renders the Left Quick Session Rail in Dual-Wing mode using a clean `cols`-column row grid.
#[expect(
    clippy::too_many_arguments,
    reason = "wing renderer takes canvas, state, metrics, palette, rect, row height, column count, and focus"
)]
fn draw_left_quick_wing(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    row_h: f32,
    cols: usize,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Quick Rail", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.rounded_rect(rect, 10.0, palette.surface_1);
    canvas.outline(rect, 10.0, 1.0, palette.border_subtle);

    let pad = 6.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;
    let font_size = if cols >= 3 {
        10.0
    } else if metrics.touch {
        11.5
    } else {
        11.0
    };

    let buttons = build_quick_rail_buttons(state, cols >= 3);
    for chunk in buttons.chunks(cols.max(1)) {
        if y + row_h > max_y + 0.5 {
            break;
        }
        let n = chunk.len();
        let total_gap = GAP * (n.saturating_sub(1) as f32);
        let btn_w = ((w - total_gap) / (n as f32)).floor();
        for (idx, btn) in chunk.iter().enumerate() {
            let bx = x + (idx as f32) * (btn_w + GAP);
            let bw = if idx + 1 == n {
                (x + w - bx).max(btn_w)
            } else {
                btn_w
            };
            draw_pulse_button(
                canvas,
                palette,
                s1,
                [bx, y, bw, row_h],
                btn.id,
                &btn.label,
                btn.role,
                focused_id == Some(btn.id),
                btn.active,
                btn.danger,
                font_size,
            );
        }
        y += row_h + GAP;
    }

    canvas.end_region();
}

/// Renders the compact 3-row Quick Session Rail used on narrow portrait screens (`width < 760`).
fn draw_portrait_quick_rail(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Quick Rail", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.rounded_rect(rect, 10.0, palette.surface_1);
    canvas.outline(rect, 10.0, 1.0, palette.border_subtle);

    let pad = 6.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let font_size = if metrics.touch { 10.5 } else { 10.0 };

    // Row 1: 5 Stream Toggles.
    let row1 = [
        QuickBtn {
            id: "stream:video",
            label: "VID".to_owned(),
            role: ElementRole::Toggle,
            active: true,
            danger: false,
        },
        QuickBtn {
            id: "stream:audio",
            label: "AUD".to_owned(),
            role: ElementRole::Toggle,
            active: true,
            danger: false,
        },
        QuickBtn {
            id: "stream:microphone",
            label: "MIC".to_owned(),
            role: ElementRole::Toggle,
            active: false,
            danger: false,
        },
        QuickBtn {
            id: "stream:webcam",
            label: "CAM".to_owned(),
            role: ElementRole::Toggle,
            active: false,
            danger: false,
        },
        QuickBtn {
            id: "stream:gamepad",
            label: "PAD".to_owned(),
            role: ElementRole::Toggle,
            active: false,
            danger: false,
        },
    ];
    draw_quick_row(
        canvas,
        palette,
        s1,
        [x, y, w, btn_h],
        &row1,
        focused_id,
        font_size,
    );
    y += btn_h + GAP;

    // Row 2: OSD, Record, Pair, Theme, Close.
    let mut row2 = Vec::with_capacity(5);
    row2.push(QuickBtn {
        id: "osd:cycle",
        label: format!("OSD:{}", osd_level_short(state.perf_osd)),
        role: ElementRole::Button,
        active: state.perf_osd != PerfOsdLevel::Off,
        danger: false,
    });
    if state.snapshot.capabilities.supports_recording {
        row2.push(QuickBtn {
            id: "recording:toggle",
            label: if state.recording.active {
                "REC*".to_owned()
            } else {
                "REC".to_owned()
            },
            role: ElementRole::Toggle,
            active: state.recording.active,
            danger: true,
        });
    }
    row2.push(QuickBtn {
        id: "modal:pair",
        label: "PAIR".to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    row2.push(QuickBtn {
        id: "theme:toggle",
        label: if state.theme_dark {
            "DARK".to_owned()
        } else {
            "LITE".to_owned()
        },
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    row2.push(QuickBtn {
        id: "close_dashboard",
        label: "CLOSE".to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    draw_quick_row(
        canvas,
        palette,
        s1,
        [x, y, w, btn_h],
        &row2,
        focused_id,
        font_size,
    );
    y += btn_h + GAP;

    // Row 3: Display modes + optional Hub + Disconnect.
    let mut row3 = Vec::with_capacity(5);
    row3.push(QuickBtn {
        id: "mode:windowed",
        label: "WIN".to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
    });
    row3.push(QuickBtn {
        id: "mode:fullscreen",
        label: "FULL".to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Fullscreen,
        danger: false,
    });
    if state.snapshot.capabilities.supports_seamless {
        row3.push(QuickBtn {
            id: "mode:seamless",
            label: "SEAM".to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
        });
    }
    if state.snapshot.capabilities.supports_sealskin_hub {
        row3.push(QuickBtn {
            id: "hub:open",
            label: "HUB".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
        });
    }
    row3.push(QuickBtn {
        id: "disconnect",
        label: "DISC".to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: true,
    });
    draw_quick_row(
        canvas,
        palette,
        s1,
        [x, y, w, btn_h],
        &row3,
        focused_id,
        font_size,
    );

    canvas.end_region();
}

/// Renders the Right Bumper-Tabbed Config Blade (`Video`, `Display`, `Audio`, `Tools`, `Stats`).
fn draw_right_config_wing(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    row_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Content, "Pulse Config Blade", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.rounded_rect(rect, 10.0, palette.surface_1);
    canvas.outline(rect, 10.0, 1.0, palette.border_subtle);

    let pad = 6.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;
    let font_size = if metrics.touch { 11.5 } else { 11.0 };

    if y + row_h > max_y + 0.5 || w < 48.0 {
        canvas.end_region();
        return;
    }

    // Row 0: 5 Bumper Tabs (`tab:0`..`tab:4`).
    let active_tab = state.active_tab % TAB_TITLES.len();
    let labels = if w < 420.0 { TAB_SHORT } else { TAB_TITLES };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
    let tab_w = ((w - GAP * 4.0) / 5.0).floor();
    for idx in 0..5 {
        let tx = x + (idx as f32) * (tab_w + GAP);
        let tw = if idx == 4 {
            (x + w - tx).max(tab_w)
        } else {
            tab_w
        };
        draw_pulse_button(
            canvas,
            palette,
            s1,
            [tx, y, tw, row_h],
            tab_ids[idx],
            labels[idx],
            ElementRole::Tab,
            focused_id == Some(tab_ids[idx]),
            active_tab == idx,
            false,
            font_size,
        );
    }
    y += row_h + GAP;

    let translator = state.translator();
    let ctx = conditional_context(state);

    match active_tab {
        0 => {
            // Video tab: Presets row + Shell Switcher (if can_switch) + Video controls.
            y = draw_presets_row(
                canvas,
                state,
                palette,
                s1,
                [x, y, w, row_h],
                max_y,
                focused_id,
                font_size,
            );
            if state.shell_policy.can_switch() {
                y = draw_shell_switcher_row(
                    canvas,
                    state,
                    palette,
                    s1,
                    [x, y, w, row_h],
                    max_y,
                    focused_id,
                    font_size,
                );
            }
            let controls = filter_controls(
                Some(ControlCategory::Video),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            draw_control_rows(
                canvas,
                state,
                palette,
                s1,
                &translator,
                &ctx,
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        1 => {
            // Display tab: Display controls.
            let controls = filter_controls(
                Some(ControlCategory::Display),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            draw_control_rows(
                canvas,
                state,
                palette,
                s1,
                &translator,
                &ctx,
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        2 => {
            // Audio tab: Audio + Media controls.
            let mut controls = filter_controls(
                Some(ControlCategory::Audio),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            controls.extend(filter_controls(
                Some(ControlCategory::Media),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            ));
            draw_control_rows(
                canvas,
                state,
                palette,
                s1,
                &translator,
                &ctx,
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        3 => {
            // Tools tab: Quick modals + Viewer Grants P1-P4 + Input/Gamepad/Workspace controls.
            if y + row_h <= max_y + 0.5 {
                let modals = [
                    QuickBtn {
                        id: "modal:files",
                        label: "FILES".to_owned(),
                        role: ElementRole::Button,
                        active: false,
                        danger: false,
                    },
                    QuickBtn {
                        id: "modal:apps",
                        label: "APPS".to_owned(),
                        role: ElementRole::Button,
                        active: false,
                        danger: false,
                    },
                    QuickBtn {
                        id: "modal:diagnostics",
                        label: "DIAG".to_owned(),
                        role: ElementRole::Button,
                        active: false,
                        danger: false,
                    },
                    QuickBtn {
                        id: "modal:presets",
                        label: "PRSTS".to_owned(),
                        role: ElementRole::Button,
                        active: false,
                        danger: false,
                    },
                ];
                draw_quick_row(
                    canvas,
                    palette,
                    s1,
                    [x, y, w, row_h],
                    &modals,
                    focused_id,
                    font_size,
                );
                y += row_h + GAP;
            }
            y = draw_viewer_grants_p1_p4(
                canvas,
                state,
                palette,
                s1,
                [x, y, w, row_h],
                max_y,
                focused_id,
                font_size,
            );
            let mut controls = filter_controls(
                Some(ControlCategory::Gamepad),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            controls.extend(filter_controls(
                Some(ControlCategory::Input),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            ));
            controls.extend(filter_controls(
                Some(ControlCategory::Workspace),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            ));
            draw_control_rows(
                canvas,
                state,
                palette,
                s1,
                &translator,
                &ctx,
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        _ => {
            // Stats tab: Live FPS sparkline + resource bars + transport telemetry tiles.
            draw_stats_blade(canvas, state, palette, s1, [x, y, w, (max_y - y).max(0.0)]);
        }
    }

    canvas.end_region();
}

/// Renders the bottom non-interactive adaptive input legend bar.
fn draw_input_legend(canvas: &mut Canvas, palette: &ShellPalette, rect: [f32; 4]) {
    canvas.begin_region(RegionKind::Osd, "Pulse Input Legend", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.rounded_rect(rect, 5.0, palette.surface_1);
    canvas.outline(rect, 5.0, 1.0, palette.border_subtle);

    let legend = if rect[2] >= 460.0 {
        "D-Pad Move  |  A Select  |  B Back  |  LB/RB Tab"
    } else {
        "D-Pad Move  A Select  B Back  LB/RB Tab"
    };
    draw_fitted_text(
        canvas,
        [
            rect[0] + 8.0,
            rect[1] + 2.0,
            (rect[2] - 16.0).max(0.0),
            (rect[3] - 4.0).max(0.0),
        ],
        9.5,
        palette.text_secondary,
        TextAlign::Center,
        legend,
    );

    canvas.tag_element(
        "pulse_input_legend",
        ElementRole::Label,
        legend,
        rect,
        false,
        false,
        Some(palette.text_secondary),
        Some(s1),
    );
    canvas.end_region();
}

/// Builds the ordered list of Left Quick Session Rail buttons respecting platform capabilities.
fn build_quick_rail_buttons(state: &UiState, terse: bool) -> Vec<QuickBtn> {
    let mut btns = Vec::with_capacity(15);
    btns.push(QuickBtn {
        id: "stream:video",
        label: if terse { "VID" } else { "Video" }.to_owned(),
        role: ElementRole::Toggle,
        active: true,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "stream:audio",
        label: if terse { "AUD" } else { "Audio" }.to_owned(),
        role: ElementRole::Toggle,
        active: true,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "stream:microphone",
        label: if terse { "MIC" } else { "Mic" }.to_owned(),
        role: ElementRole::Toggle,
        active: false,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "stream:webcam",
        label: if terse { "CAM" } else { "Webcam" }.to_owned(),
        role: ElementRole::Toggle,
        active: false,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "stream:gamepad",
        label: if terse { "PAD" } else { "Gamepad" }.to_owned(),
        role: ElementRole::Toggle,
        active: false,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "osd:cycle",
        label: format!("OSD:{}", osd_level_short(state.perf_osd)),
        role: ElementRole::Button,
        active: state.perf_osd != PerfOsdLevel::Off,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "mode:windowed",
        label: if terse { "WIN" } else { "Windowed" }.to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "mode:fullscreen",
        label: if terse { "FULL" } else { "Fullscr" }.to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Fullscreen,
        danger: false,
    });
    if state.snapshot.capabilities.supports_seamless {
        btns.push(QuickBtn {
            id: "mode:seamless",
            label: if terse { "SEAM" } else { "Seamless" }.to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
        });
    }
    if state.snapshot.capabilities.supports_recording {
        btns.push(QuickBtn {
            id: "recording:toggle",
            label: if state.recording.active {
                "REC*".to_owned()
            } else if terse {
                "REC".to_owned()
            } else {
                "Record".to_owned()
            },
            role: ElementRole::Toggle,
            active: state.recording.active,
            danger: true,
        });
    }
    btns.push(QuickBtn {
        id: "modal:pair",
        label: if terse { "PAIR" } else { "QR Pair" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    btns.push(QuickBtn {
        id: "theme:toggle",
        label: if state.theme_dark {
            if terse { "DARK" } else { "Dark" }
        } else if terse {
            "LITE"
        } else {
            "Light"
        }
        .to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    if state.snapshot.capabilities.supports_sealskin_hub {
        btns.push(QuickBtn {
            id: "hub:open",
            label: if terse { "HUB" } else { "Hub" }.to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
        });
    }
    btns.push(QuickBtn {
        id: "disconnect",
        label: if terse { "DISC" } else { "Disconn" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: true,
    });
    btns.push(QuickBtn {
        id: "close_dashboard",
        label: if terse { "EXIT" } else { "Close" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
    });
    btns
}

/// Renders one horizontal row of [`QuickBtn`] items stretched evenly across `rect`.
fn draw_quick_row(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[QuickBtn],
    focused_id: Option<&str>,
    font_size: f32,
) {
    let n = items.len();
    if n == 0 || rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let total_gap = GAP * (n.saturating_sub(1) as f32);
    let item_w = ((rect[2] - total_gap) / (n as f32)).floor();
    for (idx, item) in items.iter().enumerate() {
        let bx = rect[0] + (idx as f32) * (item_w + GAP);
        let bw = if idx + 1 == n {
            (rect[0] + rect[2] - bx).max(item_w)
        } else {
            item_w
        };
        draw_pulse_button(
            canvas,
            palette,
            parent_bg,
            [bx, rect[1], bw, rect[3]],
            item.id,
            &item.label,
            item.role,
            focused_id == Some(item.id),
            item.active,
            item.danger,
            font_size,
        );
    }
}

/// Renders the file-driven quality presets selector row inside the Config Blade.
#[expect(
    clippy::too_many_arguments,
    reason = "row helper takes canvas, state, palette, backing bg, rect, vertical bound, focus, and font size"
)]
fn draw_presets_row(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
    focused_id: Option<&str>,
    font_size: f32,
) -> f32 {
    if state.presets.presets.is_empty() || rect[1] + rect[3] > max_y + 0.5 {
        return rect[1];
    }
    let max_fit = (((rect[2] + GAP) / (TOUCH_MIN_PX + GAP)).floor() as usize).clamp(1, 4);
    let count = state.presets.presets.len().min(max_fit);
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, preset) in state.presets.presets.iter().take(count).enumerate() {
        let id = format!("preset:{}", preset.id);
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        let pw = if idx + 1 == count {
            (rect[0] + rect[2] - px).max(item_w)
        } else {
            item_w
        };
        draw_pulse_button(
            canvas,
            palette,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            &preset.label,
            ElementRole::Chip,
            focused_id == Some(id.as_str()),
            state.active_preset_id.as_deref() == Some(preset.id.as_str()),
            false,
            font_size,
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders the live Rust shell switcher row when `state.shell_policy.can_switch()` is `true`.
#[expect(
    clippy::too_many_arguments,
    reason = "row helper takes canvas, state, palette, backing bg, rect, vertical bound, focus, and font size"
)]
fn draw_shell_switcher_row(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
    focused_id: Option<&str>,
    font_size: f32,
) -> f32 {
    if !state.shell_policy.can_switch() || rect[1] + rect[3] > max_y + 0.5 {
        return rect[1];
    }
    let policy = state.shell_policy.normalized();
    let count = policy.allowed.len();
    if count == 0 {
        return rect[1];
    }
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, shell) in policy.allowed.iter().copied().enumerate() {
        let id = format!("shell:{}", shell.as_str());
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        let pw = if idx + 1 == count {
            (rect[0] + rect[2] - px).max(item_w)
        } else {
            item_w
        };
        draw_pulse_button(
            canvas,
            palette,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            shell_display_name(shell),
            ElementRole::Chip,
            focused_id == Some(id.as_str()),
            state.active_shell == shell,
            false,
            font_size,
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders up to 4 Viewer Grants P1-P4 rows with input and gamepad toggles.
#[expect(
    clippy::too_many_arguments,
    reason = "row helper takes canvas, state, palette, backing bg, rect, vertical bound, focus, and font size"
)]
fn draw_viewer_grants_p1_p4(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
    focused_id: Option<&str>,
    font_size: f32,
) -> f32 {
    let mut y = rect[1];
    let col_w = ((rect[2] - GAP) * 0.5).floor();
    for (idx, entry) in state.viewer_grants.iter().take(4).enumerate() {
        if y + rect[3] > max_y + 0.5 {
            break;
        }
        let slot = entry.pad_slot.unwrap_or((idx as u8) + 1);
        let in_id = format!("grant_input:{}", entry.client_id);
        let pad_id = format!("grant_pad:{}", entry.client_id);
        let in_lbl = format!(
            "P{slot} {} IN:{}",
            entry.label,
            if entry.has_input { "ON" } else { "OFF" }
        );
        let pad_lbl = format!("P{slot} PAD:{}", if entry.has_pad { "ON" } else { "OFF" });

        draw_pulse_button(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, col_w, rect[3]],
            &in_id,
            &in_lbl,
            ElementRole::Toggle,
            focused_id == Some(in_id.as_str()),
            entry.has_input,
            false,
            font_size,
        );
        draw_pulse_button(
            canvas,
            palette,
            parent_bg,
            [rect[0] + col_w + GAP, y, rect[2] - col_w - GAP, rect[3]],
            &pad_id,
            &pad_lbl,
            ElementRole::Toggle,
            focused_id == Some(pad_id.as_str()),
            entry.has_pad,
            false,
            font_size,
        );
        y += rect[3] + GAP;
    }
    y
}

/// Renders filtered `CONTROL_CATALOG` rows inside the Config Blade.
#[expect(
    clippy::too_many_arguments,
    reason = "control list renderer takes canvas, state, palette, translator, context, controls, bounds, and focus"
)]
fn draw_control_rows(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    translator: &Translator,
    ctx: &ConditionalContext,
    controls: &[&'static ControlSpec],
    rect: [f32; 4],
    row_h: f32,
    focused_id: Option<&str>,
    font_size: f32,
) {
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    let s2 = palette.surface_2.blend_over(parent_bg);

    for spec in controls {
        if y + row_h > max_y + 0.5 {
            break;
        }
        let row_rect = [rect[0], y, rect[2], row_h];
        let id = format!("control:{}", spec.id);
        let focused = focused_id == Some(id.as_str());

        let fill = if focused {
            palette.accent_soft.blend_over(s2)
        } else {
            s2
        };

        if focused {
            canvas.glow_rect(row_rect, 8.0, palette.focus_halo);
        }
        canvas.rounded_rect(row_rect, 8.0, fill);
        let border = if focused {
            palette.focus_halo
        } else {
            palette.border_subtle
        };
        canvas.outline(row_rect, 8.0, if focused { 2.0 } else { 1.0 }, border);

        let label = strip_template_suffix(translator.tl(spec.label_key));
        let val_str = resolve_control_value(state, spec, ctx);
        let val_w = if row_rect[2] >= 340.0 { 92.0 } else { 64.0 };
        let label_w = (row_rect[2] - val_w - 20.0).max(40.0);

        draw_fitted_text(
            canvas,
            [row_rect[0] + 10.0, row_rect[1] + 2.0, label_w, row_h - 4.0],
            font_size,
            palette.text_primary,
            TextAlign::Left,
            &label,
        );
        draw_fitted_text(
            canvas,
            [
                row_rect[0] + row_rect[2] - val_w - 10.0,
                row_rect[1] + 2.0,
                val_w,
                row_h - 4.0,
            ],
            font_size,
            palette.focus_halo,
            TextAlign::Right,
            &val_str,
        );

        canvas.tag_element(
            &id,
            widget_role(spec.widget),
            &label,
            row_rect,
            focused,
            true,
            Some(palette.text_primary),
            Some(fill),
        );
        y += row_h + GAP;
    }
}

/// Renders live FPS sparkline, GPU/CPU/MEM bars, and dynamic transport tiles inside the Stats tab.
fn draw_stats_blade(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
) {
    if rect[2] < 80.0 || rect[3] < 48.0 {
        return;
    }
    let s2 = palette.surface_2.blend_over(parent_bg);
    let s3 = palette.surface_3.blend_over(parent_bg);
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    let (gpu, cpu, mem) = live_resource_pcts(state);

    // Top row: FPS Sparkline + Resource Utilization Bars side-by-side when wide enough.
    let top_h = if rect[3] >= 220.0 {
        86.0
    } else {
        (rect[3] * 0.45).clamp(52.0, 74.0)
    };
    if y + top_h <= max_y + 0.5 {
        if rect[2] >= 320.0 {
            let gap = 6.0;
            let spark_w = ((rect[2] - gap) * 0.58).floor();
            let res_w = (rect[2] - gap - spark_w).max(0.0);
            draw_spark_box(canvas, state, palette, s2, [rect[0], y, spark_w, top_h]);

            let res_rect = [rect[0] + spark_w + gap, y, res_w, top_h];
            canvas.rounded_rect(res_rect, 6.0, palette.surface_2);
            canvas.outline(res_rect, 6.0, 1.0, palette.border_subtle);
            draw_resource_bars(
                canvas,
                palette,
                [
                    res_rect[0] + 6.0,
                    res_rect[1] + 6.0,
                    res_rect[2] - 12.0,
                    res_rect[3] - 12.0,
                ],
                gpu,
                cpu,
                mem,
            );
            canvas.tag_element(
                "pulse_resource_bars",
                ElementRole::Chart,
                "Host Resource Utilization",
                res_rect,
                false,
                false,
                Some(palette.text_primary),
                Some(s2),
            );
        } else {
            draw_spark_box(canvas, state, palette, s2, [rect[0], y, rect[2], top_h]);
        }
        y += top_h + 6.0;
    }

    // Dynamic 12 WS / 16 WebRTC telemetry tiles.
    let rem_h = (max_y - y).max(0.0);
    if rem_h < 32.0 {
        return;
    }
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if rect[2] >= 440.0 {
        4
    } else if rect[2] >= 260.0 {
        3
    } else {
        2
    };
    let tile_gap = 5.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    let tile_h = if rem_h >= 180.0 { 38.0 } else { 30.0 };

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = rect[0] + (col as f32) * (tile_w + tile_gap);
        let ty = y + (row as f32) * (tile_h + tile_gap);
        if ty + tile_h > max_y + 0.5 {
            break;
        }
        draw_telemetry_tile(canvas, palette, s3, [tx, ty, tile_w, tile_h], tile);
    }
}

/// Draws the framed FPS sparkline box inside the Stats blade.
fn draw_spark_box(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    s2_opaque: Color,
    rect: [f32; 4],
) {
    canvas.rounded_rect(rect, 6.0, palette.surface_2);
    canvas.outline(rect, 6.0, 1.0, palette.border_subtle);

    let title = format!("FPS {:.0}  RTT {:.1}ms", live_fps(state), live_rtt(state));
    draw_fitted_text(
        canvas,
        [rect[0] + 6.0, rect[1] + 4.0, rect[2] - 12.0, 13.0],
        10.0,
        palette.text_secondary,
        TextAlign::Left,
        &title,
    );
    let chart_rect = [
        rect[0] + 6.0,
        rect[1] + 19.0,
        (rect[2] - 12.0).max(0.0),
        (rect[3] - 24.0).max(0.0),
    ];
    if chart_rect[2] > 8.0 && chart_rect[3] > 6.0 {
        let series = state.telemetry.fps_series();
        let max_val = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
        if series.is_empty() {
            canvas.sparkline(
                chart_rect,
                &[live_fps(state).max(1.0)],
                max_val,
                palette.focus_halo,
            );
        } else {
            let start = series.len().saturating_sub(60);
            canvas.sparkline(chart_rect, &series[start..], max_val, palette.focus_halo);
        }
    }
    canvas.tag_element(
        "pulse_fps_sparkline",
        ElementRole::Chart,
        "Pulse FPS Sparkline",
        rect,
        false,
        false,
        Some(palette.focus_halo),
        Some(s2_opaque),
    );
}

/// Draws horizontal GPU, CPU, and MEM utilization bars inside `rect`.
fn draw_resource_bars(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    rect: [f32; 4],
    gpu: f32,
    cpu: f32,
    mem: f32,
) {
    if rect[2] < 48.0 || rect[3] < 24.0 {
        return;
    }
    let rows = [
        ("GPU", gpu, palette.accent),
        ("CPU", cpu, palette.focus_halo),
        ("MEM", mem, palette.success),
    ];
    let row_gap = 4.0;
    let row_h = ((rect[3] - row_gap * 2.0) / 3.0).floor().max(8.0);
    let lbl_w = 28.0_f32.min(rect[2] * 0.25);
    let pct_w = 34.0_f32.min(rect[2] * 0.28);
    let bar_w = (rect[2] - lbl_w - pct_w - 8.0).max(12.0);
    let font_sz = (row_h - 1.0).clamp(8.0, 10.0);

    for (idx, (name, pct, col)) in rows.iter().enumerate() {
        let ry = rect[1] + (idx as f32) * (row_h + row_gap);
        if ry + row_h > rect[1] + rect[3] + 0.5 {
            break;
        }
        draw_fitted_text(
            canvas,
            [rect[0], ry, lbl_w, row_h],
            font_sz,
            palette.text_secondary,
            TextAlign::Left,
            name,
        );
        let bx = rect[0] + lbl_w + 4.0;
        let bh = (row_h - 4.0).clamp(4.0, 8.0);
        let by = ry + (row_h - bh) * 0.5;
        canvas.rounded_rect([bx, by, bar_w, bh], 2.0, palette.surface_3);
        let frac = (pct.clamp(0.0, 100.0)) / 100.0;
        canvas.rounded_rect([bx, by, (bar_w * frac).max(3.0), bh], 2.0, *col);

        let pct_str = format!("{pct:.0}%");
        draw_fitted_text(
            canvas,
            [bx + bar_w + 4.0, ry, pct_w, row_h],
            font_sz,
            palette.text_primary,
            TextAlign::Right,
            &pct_str,
        );
    }
}

/// Draws a single compact telemetry metric tile inside the Stats blade.
fn draw_telemetry_tile(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    bg_opaque: Color,
    rect: [f32; 4],
    tile: &TelemetryTile,
) {
    canvas.rounded_rect(rect, 5.0, palette.surface_3);
    let border = if tile.warn {
        palette.warning
    } else {
        palette.border_subtle
    };
    canvas.outline(rect, 5.0, 1.0, border);

    let key_label = short_tile_label(tile.key);
    let val_label = if tile.unit.is_empty() {
        tile.value.clone()
    } else {
        format!("{} {}", tile.value, tile.unit)
    };
    let val_color = if tile.warn {
        palette.warning
    } else {
        palette.text_primary
    };

    let pad = 4.0;
    let half_h = ((rect[3] - pad * 2.0) * 0.5).floor().max(8.0);
    draw_fitted_text(
        canvas,
        [rect[0] + pad, rect[1] + pad, rect[2] - pad * 2.0, half_h],
        8.5,
        palette.text_muted,
        TextAlign::Left,
        key_label,
    );
    draw_fitted_text(
        canvas,
        [
            rect[0] + pad,
            rect[1] + pad + half_h,
            rect[2] - pad * 2.0,
            half_h,
        ],
        10.0,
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

/// Draws a kinetic PULSE rounded button with GPU focus glow halo and WCAG-safe composited colors.
#[expect(
    clippy::too_many_arguments,
    reason = "button helper encapsulates style, role, focus, active, and danger state in one call"
)]
fn draw_pulse_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    role: ElementRole,
    focused: bool,
    active: bool,
    danger: bool,
    font_size: f32,
) {
    let s2 = palette.surface_2.blend_over(parent_bg);
    let fill = if danger && active {
        palette.danger.with_alpha(64).blend_over(s2)
    } else if active {
        palette.accent_soft.blend_over(s2)
    } else if focused {
        palette.surface_3.blend_over(s2)
    } else {
        s2
    };
    let fg = if danger && !active {
        palette.danger
    } else {
        palette.text_primary
    };

    if focused {
        canvas.glow_rect(rect, 8.0, palette.focus_halo);
    }
    canvas.rounded_rect(rect, 8.0, fill);

    let border = if focused {
        palette.focus_halo
    } else if danger && active {
        palette.danger
    } else if active {
        palette.accent
    } else {
        palette.border_subtle
    };
    canvas.outline(rect, 8.0, if focused || active { 2.0 } else { 1.0 }, border);

    if active {
        let dot_col = if danger {
            palette.danger
        } else {
            palette.accent
        };
        canvas.rounded_rect(
            [rect[0] + 5.0, rect[1] + (rect[3] - 6.0) * 0.5, 4.0, 6.0],
            2.0,
            dot_col,
        );
    }

    let text_rect = [
        rect[0] + 6.0,
        rect[1] + 2.0,
        (rect[2] - 12.0).max(0.0),
        (rect[3] - 4.0).max(0.0),
    ];
    draw_fitted_text(canvas, text_rect, font_size, fg, TextAlign::Center, label);

    canvas.tag_element(id, role, label, rect, focused, true, Some(fg), Some(fill));
}

/// Truncates `text` cleanly using [`Canvas::measure_text`] before [`Canvas::text_clipped`] so
/// text clipping is guaranteed to stay zero.
fn draw_fitted_text(
    canvas: &mut Canvas,
    rect: [f32; 4],
    size: f32,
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
    if canvas.measure_text(font_size, line).0 <= rect[2] {
        let _ = canvas.text_clipped(rect, font_size, color, align, line);
        return;
    }
    let advance = (font_size * 0.6).max(1.0);
    let max_chars = ((rect[2] - 1.0) / advance).floor().max(0.0) as usize;
    if max_chars == 0 {
        return;
    }
    let mut fitted: String = if max_chars <= 2 {
        line.chars().take(max_chars).collect()
    } else {
        let mut s: String = line.chars().take(max_chars - 2).collect();
        s.push_str("..");
        s
    };
    while !fitted.is_empty() && canvas.measure_text(font_size, &fitted).0 > rect[2] {
        fitted.pop();
    }
    if !fitted.is_empty() {
        let _ = canvas.text_clipped(rect, font_size, color, align, &fitted);
    }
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

/// Formats the active value readout for a control row inside PULSE.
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

fn resolve_control_value(state: &UiState, spec: &ControlSpec, ctx: &ConditionalContext) -> String {
    if let Some(key) = spec.setting_key {
        let resolved = state.settings.resolve(key, ctx);
        return match &resolved.value {
            Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
            Value::Number(num) => {
                let unit = match spec.widget {
                    ControlWidgetKind::Slider { unit, .. } => unit,
                    _ => "",
                };
                if unit.is_empty() {
                    num.to_string()
                } else {
                    format!("{num}{unit}")
                }
            }
            Value::String(s) => s.clone(),
            _ => match spec.widget {
                ControlWidgetKind::Select { options } => {
                    options.first().copied().unwrap_or("--").to_owned()
                }
                ControlWidgetKind::Action => "GO".to_owned(),
                ControlWidgetKind::Toggle => "OFF".to_owned(),
                _ => "--".to_owned(),
            },
        };
    }

    match spec.id {
        "telemetry.theme" => if state.theme_dark { "Dark" } else { "Light" }.to_owned(),
        "telemetry.translucency" => format!("{}%", state.translucency),
        "telemetry.perf_osd" => osd_level_short(state.perf_osd).to_owned(),
        "telemetry.shell_switch" => shell_display_name(state.active_shell).to_owned(),
        "telemetry.fps" => format!("{:.0}", live_fps(state)),
        "telemetry.latency" => format!("{:.1}ms", live_rtt(state)),
        "telemetry.bandwidth" => format!("{:.1}M", live_mbps(state)),
        _ => match spec.widget {
            ControlWidgetKind::Toggle => "ON".to_owned(),
            ControlWidgetKind::Action => "GO".to_owned(),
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

/// Returns a compact shell display name.
const fn shell_display_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "V01",
        UiShellId::Pulse => "Pulse",
    }
}

/// Returns the compact transport tag (`"WS"` or `"WR"`).
const fn transport_tag(transport: TransportKind) -> &'static str {
    match transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WR",
    }
}

/// Returns a terse label for a [`PerfOsdLevel`].
const fn osd_level_short(level: PerfOsdLevel) -> &'static str {
    match level {
        PerfOsdLevel::Off => "OFF",
        PerfOsdLevel::CompactFps => "FPS",
        PerfOsdLevel::TelemetryBar => "BAR",
        PerfOsdLevel::FullGraph => "GRF",
    }
}

/// Returns a terse uppercase tile header for a telemetry metric key.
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

/// Reads host GPU, CPU, and MEM utilization percentages from the latest telemetry sample.
fn live_resource_pcts(state: &UiState) -> (f32, f32, f32) {
    state
        .telemetry
        .latest()
        .map_or((0.0, 0.0, 0.0), |s| (s.gpu_pct, s.cpu_pct, s.mem_pct))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};

    use super::*;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::{FocusCandidate, NavDir, ViewportPreset, find_next_focus};
    use crate::state::{TelemetrySample, ViewerGrantEntry};

    fn populated_state() -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Pulse;
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Pulse);
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.input_ownership = InputOwnership::OsdCaptured;
        state.snapshot.telemetry.width = 1920;
        state.snapshot.telemetry.height = 1080;
        state.snapshot.telemetry.fps = 60.0;
        state.snapshot.telemetry.rtt_ms = 12.0;
        state.snapshot.telemetry.video_bitrate_kbps = 9000;
        for i in 0..24_u64 {
            state.telemetry.push(TelemetrySample {
                timestamp_ms: i * 1000,
                fps: 59.0 + ((i % 3) as f32),
                rtt_ms: 11.5,
                video_bitrate_kbps: 9000,
                audio_bitrate_kbps: 128,
                capture_ms: 1.2,
                encode_ms: 2.8,
                wire_ms: 6.0,
                decode_ms: 1.9,
                present_ms: 1.1,
                gpu_pct: 42.0,
                cpu_pct: 24.0,
                mem_pct: 51.0,
                ..Default::default()
            });
        }
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "p1".to_owned(),
            label: "Alex".to_owned(),
            has_input: true,
            has_pad: true,
            pad_slot: Some(1),
        });
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "p2".to_owned(),
            label: "Sam".to_owned(),
            has_input: false,
            has_pad: true,
            pad_slot: Some(2),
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
    fn zero_lints_and_full_reachability_across_all_presets_osd_levels_and_tabs() {
        let mut state = populated_state();

        for preset in ViewportPreset::ALL {
            let metrics = preset.metrics();
            for dark in [true, false] {
                state.theme_dark = dark;
                // Idle across all 4 MangoHud-style Perf OSD levels.
                state.dashboard_open = false;
                for osd in [
                    PerfOsdLevel::Off,
                    PerfOsdLevel::CompactFps,
                    PerfOsdLevel::TelemetryBar,
                    PerfOsdLevel::FullGraph,
                ] {
                    state.perf_osd = osd;
                    let mut idle_canvas = Canvas::new_inspect(metrics);
                    draw(&mut idle_canvas, &state, &metrics, Some("corner_notch"));
                    let idle_tree = idle_canvas.into_inspect_tree();
                    assert!(
                        idle_tree.lints().is_empty(),
                        "idle {preset:?} dark={dark} osd={osd:?} lints: {:?}",
                        idle_tree.lints()
                    );
                    assert!(idle_tree.find_id("corner_notch").is_some());
                }

                // Open across all 5 bumper tabs.
                state.dashboard_open = true;
                for tab in 0..5 {
                    state.active_tab = tab;
                    let mut canvas = Canvas::new_inspect(metrics);
                    draw(&mut canvas, &state, &metrics, Some("stream:video"));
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
    fn respects_shell_policy_and_platform_capability_gates() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 0;
        let metrics = ViewportPreset::Handheld800p.metrics();

        state.shell_policy = ShellPolicy::locked(UiShellId::Pulse);
        state.snapshot.capabilities = ClientCapabilities::mobile_native();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, Some("osd:cycle"));
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        assert!(!tree.elements.iter().any(|e| e.id.starts_with("shell:")));
        assert!(tree.find_id("mode:seamless").is_none());
        assert!(tree.find_id("hub:open").is_some());
        assert!(tree.find_id("osd:cycle").is_some());

        state.shell_policy = ShellPolicy::allow_all(UiShellId::Pulse);
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        let mut canvas2 = Canvas::new_gpu(metrics);
        draw(&mut canvas2, &state, &metrics, Some("stream:video"));
        let (frame, _, tree2) = canvas2.finish();
        assert!(frame.is_some_and(|f| !f.is_empty()));
        assert!(tree2.lints().is_empty());
        assert!(tree2.find_id("mode:seamless").is_some());
        assert!(tree2.find_id("shell:pulse").is_some());
        assert!(tree2.find_id("shell:vector01").is_some());
    }
}
