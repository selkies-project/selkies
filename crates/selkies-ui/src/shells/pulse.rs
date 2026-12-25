/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PULSE shell (Proposal 04 by Elena Vance): Kinetic Obsidian Console & Dual-Wing Native OSD.
//!
//! Renders a high-contrast console overlay built for unified 4-way gamepad, keyboard, mouse, and
//! touch operation over a live remote stream:
//! - **Idle (`!state.dashboard_open`)**: a sleek bottom-right corner notch (`corner_notch`) with
//!   a glowing magenta pulse emblem, bold `PULSE` wordmark, and `^M` keycap hint, plus a 4-level
//!   MangoHud-style corner performance OSD (`Off`, `CompactFps`, `TelemetryBar`, `FullGraph`) in
//!   the top-left safe area.
//! - **Desktop / Tablet Open (`safe_w >= 900`)**: a Dual-Wing Native OSD with a full-width top
//!   floating status bar (emblem, 3-state Input Ownership track, Display pill, glass/theme/close
//!   actions), a Left Quick Session Rail (~338 px) with a 2 px magenta top accent bar, a Right
//!   Configuration & Tools Blade (~516 px) with a 2 px ultraviolet-to-cyan top accent bar, a
//!   **clear transparent center aperture** between the wings so the live remote stream breathes
//!   through, and a bottom adaptive `PromptFont` input legend bar.
//! - **Landscape Phone (`680 <= safe_w < 900`)**: a compact side-by-side layout strictly inside
//!   safe-area insets with `>= 48x48` px touch targets.
//! - **Portrait Phone (`safe_w < 680`)**: a stacked Quick Session Rail above the Configuration &
//!   Tools Blade strictly inside `metrics.safe_rect()` with `>= 48x48` px touch targets.

use serde_json::Value;

use crate::contract::{DisplayMode, InputOwnership, SessionRole, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::i18n::Translator;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{PerfOsdLevel, TelemetryTile, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;

/// Minimum interactive hit-target extent on touch viewports.
const TOUCH_MIN_PX: f32 = 48.0;

/// Standard spacing between sibling interactive controls to guarantee zero hit overlap.
const GAP: f32 = 6.0;

/// Safe-area width threshold for the full Dual-Wing OSD with a clear center aperture.
const DUAL_WING_APERTURE_MIN_W: f32 = 900.0;

/// Safe-area width threshold below which PULSE stacks the Quick Rail above the Config Blade.
const COMPACT_SIDE_BY_SIDE_MIN_W: f32 = 680.0;

/// Five canonical bumper tab titles (`tab:0..=4`).
const TAB_TITLES: [&str; 5] = ["Video", "Display", "Audio", "Tools", "Telemetry"];

/// Abbreviated bumper tab titles for narrow viewports.
const TAB_SHORT: [&str; 5] = ["Vid", "Dsp", "Aud", "Tls", "Stat"];

/// Four MangoHud-style performance OSD segment labels.
const OSD_SEGMENTS: [(&str, PerfOsdLevel); 4] = [
    ("Off", PerfOsdLevel::Off),
    ("Badge", PerfOsdLevel::CompactFps),
    ("Strip", PerfOsdLevel::TelemetryBar),
    ("Scope", PerfOsdLevel::FullGraph),
];

/// Derived kinetic-obsidian (dark) or crisp-frost (light) visual tokens for PULSE.
#[derive(Clone, Copy, Debug)]
struct PulseTheme {
    palette: ShellPalette,
    dark: bool,
    violet: Color,
    pink_hi: Color,
    violet_hi: Color,
    panel_top: Color,
    panel_bot: Color,
    card_fill: Color,
    card_border: Color,
    btn_fill: Color,
    recess_fill: Color,
    shadow: Color,
    specular_alpha: u8,
}

impl PulseTheme {
    /// Builds the PULSE visual token set for `state`.
    fn from_state(state: &UiState) -> Self {
        let dark = state.theme_dark;
        let mode = if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let palette = ShellPalette::for_shell(
            UiShellId::Pulse,
            mode,
            translucency_tier(state.translucency),
        );
        let ga = palette.glass_alpha;
        let card_a = ga.saturating_add(8);
        let btn_a = ga.saturating_add(16);

        if dark {
            Self {
                palette,
                dark: true,
                violet: Color::hex(0x8b5cf6),
                pink_hi: Color::hex(0xf472b6),
                violet_hi: Color::hex(0xc4b5fd),
                panel_top: Color::hex(0x111524).with_alpha(ga),
                panel_bot: Color::hex(0x0b0e18).with_alpha(ga),
                card_fill: Color::hex(0x141929).with_alpha(card_a),
                card_border: Color::rgba(148, 163, 184, 42),
                btn_fill: Color::hex(0x1a2136).with_alpha(btn_a),
                recess_fill: Color::hex(0x090c14).with_alpha(card_a),
                shadow: Color::rgba(0, 0, 0, 155),
                specular_alpha: 28,
            }
        } else {
            Self {
                palette,
                dark: false,
                violet: Color::hex(0x7c3aed),
                pink_hi: Color::hex(0xba1668),
                violet_hi: Color::hex(0x6d28d9),
                panel_top: Color::hex(0xf9fbff).with_alpha(ga),
                panel_bot: Color::hex(0xedf1fa).with_alpha(ga),
                card_fill: Color::hex(0xeff3fb).with_alpha(card_a),
                card_border: Color::rgba(24, 30, 52, 42),
                btn_fill: Color::hex(0xe4eaf7).with_alpha(btn_a),
                recess_fill: Color::hex(0xdde4f4).with_alpha(card_a),
                shadow: Color::rgba(15, 23, 42, 48),
                specular_alpha: 150,
            }
        }
    }

    /// Returns the opaque panel backing color for WCAG contrast checks.
    fn panel_opaque(&self) -> Color {
        self.panel_top
            .lerp(self.panel_bot, 0.5)
            .blend_over(self.palette.bg_canvas)
    }

    /// Returns the opaque inner card backing color for WCAG contrast checks.
    fn card_opaque(&self) -> Color {
        self.card_fill.blend_over(self.panel_opaque())
    }

    /// Returns the magenta brand accent color.
    const fn magenta(&self) -> Color {
        self.palette.accent
    }

    /// Returns the cyan focus halo accent color.
    const fn cyan(&self) -> Color {
        self.palette.focus_halo
    }

    /// Returns the emerald live pipeline accent color.
    const fn emerald(&self) -> Color {
        self.palette.success
    }
}

/// Visual state and metadata for a single interactive PULSE pill button.
#[derive(Clone, Copy, Debug)]
struct PillStyle {
    role: ElementRole,
    focused: bool,
    active: bool,
    danger: bool,
    emerald: bool,
    icon: Option<&'static str>,
    font_size: f32,
}

/// Descriptor for one quick action item inside a horizontal button strip.
struct QuickItem {
    id: &'static str,
    label: String,
    role: ElementRole,
    active: bool,
    danger: bool,
    icon: Option<&'static str>,
}

/// Renders one complete PULSE frame onto `canvas` for `state`, `metrics`, and `focused_id`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let theme = PulseTheme::from_state(state);
    let safe = metrics.safe_rect();
    if safe[2] < 48.0 || safe[3] < 48.0 {
        return;
    }

    if !state.dashboard_open {
        draw_idle_overlay(canvas, state, metrics, &theme, safe, focused_id);
        return;
    }

    if safe[2] >= DUAL_WING_APERTURE_MIN_W && metrics.width >= 900 {
        draw_dual_wing_osd(canvas, state, metrics, &theme, safe, focused_id);
    } else if safe[2] >= COMPACT_SIDE_BY_SIDE_MIN_W {
        draw_compact_landscape_osd(canvas, state, metrics, &theme, safe, focused_id);
    } else {
        draw_stacked_portrait_osd(canvas, state, metrics, &theme, safe, focused_id);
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

/// Renders the idle bottom-right corner notch and optional 4-level MangoHud-style performance OSD.
fn draw_idle_overlay(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = if metrics.is_compact() { 8.0 } else { 12.0 };
    let notch_w =
        if metrics.touch { 134.0_f32 } else { 122.0 }.min((safe[2] - pad * 2.0).max(TOUCH_MIN_PX));
    let notch_h =
        if metrics.touch { TOUCH_MIN_PX } else { 32.0 }.min((safe[3] - pad * 2.0).max(24.0));
    let notch_x = safe[0] + safe[2] - notch_w - pad;
    let notch_y = safe[1] + safe[3] - notch_h - pad;
    let notch_rect = [notch_x, notch_y, notch_w, notch_h];

    // Top-left 4-level MangoHud-style corner performance OSD (never overlaps bottom-right notch).
    if state.perf_osd != PerfOsdLevel::Off {
        let osd_x = safe[0] + pad;
        let osd_y = safe[1] + pad;
        let max_osd_w = (safe[2] - pad * 2.0).max(0.0);
        let max_osd_h = (notch_y - osd_y - 8.0).max(0.0);
        if max_osd_w >= 110.0 && max_osd_h >= 24.0 {
            draw_perf_osd(canvas, state, theme, [osd_x, osd_y, max_osd_w, max_osd_h]);
        }
    }

    // Bottom-right sleek PULSE corner notch (`corner_notch`).
    canvas.begin_region(RegionKind::IdleIndicator, "Pulse Corner Notch", notch_rect);
    let radius = notch_rect[3] * 0.5;
    let focused = focused_id == Some("corner_notch");
    let bg_opaque = theme.panel_opaque();

    if canvas.is_gpu() {
        canvas.radial_glow(
            [notch_rect[0] + 18.0, notch_rect[1] + notch_rect[3] * 0.5],
            34.0,
            theme.magenta().with_alpha(52),
        );
        if focused {
            canvas.focus_glow(notch_rect, radius, 10.0, theme.cyan().with_alpha(150));
        }
    }

    let border = if focused {
        theme.cyan()
    } else if state.recording.active {
        theme.palette.danger
    } else {
        theme.palette.border_strong
    };

    ui_kit::glass_panel(
        canvas,
        notch_rect,
        radius,
        theme.panel_top,
        theme.panel_bot,
        border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    if focused {
        canvas.outline(notch_rect, radius, 2.0, theme.cyan());
    }

    // Glowing magenta-violet diamond emblem.
    let gem_sz = if metrics.touch { 22.0 } else { 18.0 };
    let gem_x = notch_rect[0] + 8.0;
    let gem_y = notch_rect[1] + (notch_rect[3] - gem_sz) * 0.5;
    let gem_rect = [gem_x, gem_y, gem_sz, gem_sz];
    let (gem_l, gem_r) = if state.recording.active {
        (theme.palette.danger, theme.magenta())
    } else {
        (theme.magenta(), theme.violet)
    };
    canvas.grad_h(gem_rect, 5.0, gem_l, gem_r);
    canvas.icon(
        gem_rect,
        gem_sz * 0.65,
        if state.recording.active {
            icons::ui::RECORD
        } else {
            icons::ui::ACTIVITY
        },
        Color::WHITE,
    );

    // Mini `^M` hint keycap on the right.
    let kbd_w = if notch_rect[2] >= 112.0 { 28.0 } else { 0.0 };
    let kbd_h = (notch_rect[3] - 12.0).clamp(16.0, 20.0);
    if kbd_w > 0.0 {
        let kbd_rect = [
            notch_rect[0] + notch_rect[2] - kbd_w - 8.0,
            notch_rect[1] + (notch_rect[3] - kbd_h) * 0.5,
            kbd_w,
            kbd_h,
        ];
        let kbd_bg = theme.cyan().with_alpha(30).blend_over(bg_opaque);
        canvas.rounded_rect(kbd_rect, 5.0, kbd_bg);
        canvas.outline(kbd_rect, 5.0, 1.0, theme.cyan().with_alpha(110));
        let kbd_ink = safe_ink(theme.cyan(), kbd_bg, &theme.palette);
        draw_fitted_face(
            canvas,
            [
                kbd_rect[0] + 2.0,
                kbd_rect[1] + 1.0,
                kbd_rect[2] - 4.0,
                kbd_rect[3] - 2.0,
            ],
            9.5,
            Face::MonoBold,
            kbd_ink,
            TextAlign::Center,
            "^M",
        );
    }

    let label = if state.recording.active {
        "REC"
    } else {
        "PULSE"
    };
    let label_x = gem_x + gem_sz + 6.0;
    let label_right = if kbd_w > 0.0 {
        notch_rect[0] + notch_rect[2] - kbd_w - 12.0
    } else {
        notch_rect[0] + notch_rect[2] - 8.0
    };
    let label_ink = safe_ink(
        if state.recording.active {
            theme.palette.danger
        } else {
            theme.palette.text_primary
        },
        bg_opaque,
        &theme.palette,
    );
    draw_fitted_face(
        canvas,
        [
            label_x,
            notch_rect[1] + 2.0,
            (label_right - label_x).max(0.0),
            notch_rect[3] - 4.0,
        ],
        if metrics.touch { 12.5 } else { 11.5 },
        Face::Bold,
        label_ink,
        TextAlign::Center,
        label,
    );

    canvas.tag_element(
        "corner_notch",
        ElementRole::Beacon,
        label,
        notch_rect,
        focused,
        true,
        Some(label_ink),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the MangoHud-style corner performance OSD for `CompactFps`, `TelemetryBar`, or
/// `FullGraph`.
fn draw_perf_osd(canvas: &mut Canvas, state: &UiState, theme: &PulseTheme, bounds: [f32; 4]) {
    let bg_opaque = theme.panel_opaque();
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
                30.0_f32.min(bounds[3]),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Compact FPS OSD", rect);
            ui_kit::glass_panel(
                canvas,
                rect,
                8.0,
                theme.panel_top,
                theme.panel_bot,
                theme.card_border,
                theme.specular_alpha,
                if canvas.is_gpu() {
                    theme.shadow
                } else {
                    Color::TRANSPARENT
                },
            );
            canvas.rounded_rect(
                [rect[0] + 1.0, rect[1] + 5.0, 2.5, (rect[3] - 10.0).max(4.0)],
                1.5,
                theme.magenta(),
            );
            let txt = format!("{fps:.0} FPS | {rtt:.0} ms");
            let ink = safe_ink(theme.emerald(), bg_opaque, &theme.palette);
            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 2.0, rect[2] - 16.0, rect[3] - 4.0],
                11.5,
                Face::MonoBold,
                ink,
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
                Some(ink),
                Some(bg_opaque),
            );
            canvas.end_region();
        }
        PerfOsdLevel::TelemetryBar => {
            let rect = [
                bounds[0],
                bounds[1],
                bounds[2].min(448.0),
                32.0_f32.min(bounds[3]),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Telemetry Bar OSD", rect);
            ui_kit::glass_panel(
                canvas,
                rect,
                8.0,
                theme.panel_top,
                theme.panel_bot,
                theme.palette.border_strong,
                theme.specular_alpha,
                if canvas.is_gpu() {
                    theme.shadow
                } else {
                    Color::TRANSPARENT
                },
            );
            canvas.rounded_rect(
                [rect[0] + 1.0, rect[1] + 5.0, 2.5, (rect[3] - 10.0).max(4.0)],
                1.5,
                theme.magenta(),
            );
            let txt = format!(
                "{fps:.0} FPS | {rtt:.0} ms | {mbps:.1} Mbps | GPU {gpu:.0}% | CPU {cpu:.0}%"
            );
            let ink = safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette);
            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 2.0, rect[2] - 16.0, rect[3] - 4.0],
                11.0,
                Face::MonoBold,
                ink,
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
                Some(ink),
                Some(bg_opaque),
            );
            canvas.end_region();
        }
        PerfOsdLevel::FullGraph => {
            let rect = [
                bounds[0],
                bounds[1],
                bounds[2].min(276.0),
                bounds[3].min(156.0),
            ];
            canvas.begin_region(RegionKind::Osd, "Pulse Full Graph OSD", rect);
            ui_kit::glass_panel(
                canvas,
                rect,
                10.0,
                theme.panel_top,
                theme.panel_bot,
                theme.palette.border_strong,
                theme.specular_alpha,
                if canvas.is_gpu() {
                    theme.shadow
                } else {
                    Color::TRANSPARENT
                },
            );
            canvas.rounded_rect(
                [rect[0] + 1.0, rect[1] + 8.0, 2.5, (rect[3] - 16.0).max(8.0)],
                1.5,
                theme.magenta(),
            );

            let pad = 10.0;
            let x = rect[0] + pad;
            let mut y = rect[1] + 8.0;
            let w = (rect[2] - pad * 2.0).max(0.0);
            let max_y = rect[1] + rect[3] - 8.0;

            let hdr = format!("{fps:.0} FPS  {rtt:.0} ms  {mbps:.1} Mbps");
            ui_kit::section_kicker(
                canvas,
                [x, y, w, 15.0],
                &hdr,
                Some((transport_label(state.snapshot.transport), theme.cyan())),
                safe_ink(theme.pink_hi, bg_opaque, &theme.palette),
            );
            y += 19.0;

            let spark_h = (max_y - y - 56.0).clamp(24.0, 48.0);
            if y + spark_h <= max_y {
                let spark_rect = [x, y, w, spark_h];
                canvas.rounded_rect(spark_rect, 5.0, theme.recess_fill);
                canvas.outline(spark_rect, 5.0, 1.0, theme.card_border);
                let series = state.telemetry.fps_series();
                let max_val = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
                let inner_spark = [
                    spark_rect[0] + 3.0,
                    spark_rect[1] + 3.0,
                    (spark_rect[2] - 6.0).max(2.0),
                    (spark_rect[3] - 6.0).max(2.0),
                ];
                if series.is_empty() {
                    canvas.area_sparkline(
                        inner_spark,
                        &[fps.max(1.0)],
                        max_val,
                        theme.cyan(),
                        theme.cyan().with_alpha(96),
                    );
                } else {
                    let start = series.len().saturating_sub(48);
                    canvas.area_sparkline(
                        inner_spark,
                        &series[start..],
                        max_val,
                        theme.cyan(),
                        theme.cyan().with_alpha(96),
                    );
                }
                y += spark_h + 6.0;
            }

            draw_resource_bars(
                canvas,
                theme,
                bg_opaque,
                [x, y, w, (max_y - y).max(0.0)],
                gpu,
                cpu,
                mem,
            );

            canvas.tag_element(
                "pulse_perf_osd",
                ElementRole::Chart,
                "Pulse Performance Scope",
                rect,
                false,
                false,
                Some(theme.palette.text_primary),
                Some(bg_opaque),
            );
            canvas.end_region();
        }
    }
}

/// Renders the full Dual-Wing Console Native OSD (`safe_w >= 900`) with a clean transparent
/// center aperture so the remote stream breathes between the two floating wings.
fn draw_dual_wing_osd(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 12.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let topbar_h = if metrics.touch { 58.0 } else { 44.0 };
    let footer_h = 34.0;
    let gap_v = 8.0;

    let wings_y = inner_y + topbar_h + gap_v;
    let wings_h = (inner_h - topbar_h - footer_h - gap_v * 2.0).max(0.0);
    let footer_y = wings_y + wings_h + gap_v;

    // 1. Full-width floating top status bar.
    draw_top_status_bar(
        canvas,
        state,
        metrics,
        theme,
        [inner_x, inner_y, inner_w, topbar_h],
        focused_id,
    );

    // 2. Dual Floating Wings pinned left and right, leaving a clean transparent center aperture.
    let left_w = if inner_w >= 1600.0 {
        356.0
    } else if inner_w >= 1180.0 {
        338.0
    } else {
        334.0
    };
    let right_w = if inner_w >= 1600.0 {
        564.0
    } else if inner_w >= 1180.0 {
        516.0
    } else {
        508.0
    };
    let left_rect = [inner_x, wings_y, left_w, wings_h];
    let right_rect = [inner_x + inner_w - right_w, wings_y, right_w, wings_h];

    draw_left_quick_wing(canvas, state, metrics, theme, left_rect, focused_id);
    draw_right_config_wing(canvas, state, metrics, theme, right_rect, focused_id, false);

    // 3. Bottom adaptive PromptFont input legend bar.
    draw_prompt_footer(
        canvas,
        metrics,
        theme,
        [inner_x, footer_y, inner_w, footer_h],
    );
}

/// Renders a compact side-by-side layout for landscape phones (`680 <= safe_w < 900`, e.g.
/// `844x390`) with `>= 48x48` px touch targets and zero inset collisions.
fn draw_compact_landscape_osd(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 6.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let topbar_h = if metrics.touch { 54.0 } else { 40.0 };
    let footer_h = 24.0;
    let gap_v = 5.0;
    let wings_y = inner_y + topbar_h + gap_v;
    let wings_h = (inner_h - topbar_h - footer_h - gap_v * 2.0).max(0.0);
    let footer_y = wings_y + wings_h + gap_v;

    draw_top_status_bar(
        canvas,
        state,
        metrics,
        theme,
        [inner_x, inner_y, inner_w, topbar_h],
        focused_id,
    );

    let wing_gap = 8.0;
    let left_w = ((inner_w - wing_gap) * 0.40).floor().clamp(284.0, 320.0);
    let right_w = (inner_w - wing_gap - left_w).max(0.0);

    draw_compact_left_wing(
        canvas,
        state,
        metrics,
        theme,
        [inner_x, wings_y, left_w, wings_h],
        focused_id,
    );
    draw_right_config_wing(
        canvas,
        state,
        metrics,
        theme,
        [inner_x + left_w + wing_gap, wings_y, right_w, wings_h],
        focused_id,
        true,
    );

    draw_prompt_footer(
        canvas,
        metrics,
        theme,
        [inner_x, footer_y, inner_w, footer_h],
    );
}

/// Renders the stacked portrait OSD on narrow viewports (`safe_w < 680`, e.g. `390x844`) matching
/// `pulse_ref_mobile.png` with `>= 48x48` px touch targets strictly inside `metrics.safe_rect()`.
fn draw_stacked_portrait_osd(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 8.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 34.0 };
    let topbar_h = btn_h + 10.0;
    let footer_h = 28.0;
    let gap_v = 8.0;

    // 1. Compact floating top bar.
    draw_portrait_top_bar(
        canvas,
        state,
        metrics,
        theme,
        [inner_x, inner_y, inner_w, topbar_h],
        btn_h,
        focused_id,
    );

    // 2. Stacked Quick Session Rail with magenta top accent bar.
    let rail_y = inner_y + topbar_h + gap_v;
    let tile_h = if metrics.touch { 48.0 } else { 42.0 };
    let rail_h = 34.0 + btn_h + 5.0 + btn_h + 5.0 + tile_h + 5.0 + btn_h + 10.0;
    let max_rail_h =
        (inner_h - topbar_h - footer_h - gap_v * 3.0 - (btn_h + 84.0)).max(btn_h * 3.0 + 40.0);
    let actual_rail_h = rail_h.min(max_rail_h);
    draw_portrait_quick_rail(
        canvas,
        state,
        metrics,
        theme,
        [inner_x, rail_y, inner_w, actual_rail_h],
        btn_h,
        focused_id,
    );

    // 3. Stacked Configuration & Tools Blade below Quick Rail.
    let footer_y = inner_y + inner_h - footer_h;
    let blade_y = rail_y + actual_rail_h + gap_v;
    let blade_h = (footer_y - blade_y - gap_v).max(0.0);
    if blade_h >= btn_h + 36.0 {
        draw_right_config_wing(
            canvas,
            state,
            metrics,
            theme,
            [inner_x, blade_y, inner_w, blade_h],
            focused_id,
            true,
        );
    }

    // 4. Bottom adaptive PromptFont legend bar.
    draw_prompt_footer(
        canvas,
        metrics,
        theme,
        [inner_x, footer_y, inner_w, footer_h],
    );
}

/// Renders the full-width top floating status bar with PULSE emblem, 3-state Input Ownership
/// track, Display badge, and right-aligned glass/theme/close actions.
fn draw_top_status_bar(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Top Status Bar", rect);
    let bg_opaque = theme.panel_opaque();

    if canvas.is_gpu() {
        canvas.radial_glow(
            [rect[0] + 54.0, rect[1] + rect[3] * 0.5],
            76.0,
            theme.magenta().with_alpha(36),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let btn_h = if metrics.touch {
        TOUCH_MIN_PX.min(rect[3] - 4.0)
    } else {
        30.0_f32.min(rect[3] - 10.0)
    };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let pad_x = 10.0;

    // Right interactive controls: translucency:cycle, theme:toggle, close_dashboard.
    let close_w = if metrics.touch {
        86.0
    } else if rect[2] >= 960.0 {
        112.0
    } else {
        78.0
    };
    let theme_w = if metrics.touch { 66.0 } else { 70.0 };
    let glass_w = if metrics.touch { 64.0 } else { 66.0 };

    let close_x = rect[0] + rect[2] - pad_x - close_w;
    let theme_x = close_x - GAP - theme_w;
    let glass_x = theme_x - GAP - glass_w;

    let glass_label = format!("{}%", state.translucency);
    draw_pill_button(
        canvas,
        theme,
        bg_opaque,
        [glass_x, btn_y, glass_w, btn_h],
        "translucency:cycle",
        &glass_label,
        PillStyle {
            role: ElementRole::Button,
            focused: focused_id == Some("translucency:cycle"),
            active: false,
            danger: false,
            emerald: false,
            icon: Some(icons::ui::LAYERS),
            font_size: 10.5,
        },
    );

    let theme_label = if state.theme_dark { "Dark" } else { "Light" };
    draw_pill_button(
        canvas,
        theme,
        bg_opaque,
        [theme_x, btn_y, theme_w, btn_h],
        "theme:toggle",
        theme_label,
        PillStyle {
            role: ElementRole::Button,
            focused: focused_id == Some("theme:toggle"),
            active: false,
            danger: false,
            emerald: false,
            icon: Some(if state.theme_dark {
                icons::ui::MOON
            } else {
                icons::ui::SUN
            }),
            font_size: 10.5,
        },
    );

    let close_label = if close_w >= 104.0 {
        "Guide / Close"
    } else {
        "Close"
    };
    draw_pill_button(
        canvas,
        theme,
        bg_opaque,
        [close_x, btn_y, close_w, btn_h],
        "close_dashboard",
        close_label,
        PillStyle {
            role: ElementRole::Button,
            focused: focused_id == Some("close_dashboard"),
            active: false,
            danger: false,
            emerald: false,
            icon: if close_w >= 104.0 {
                None
            } else {
                Some(icons::ui::CLOSE)
            },
            font_size: 10.5,
        },
    );

    // Display 1 glowing violet-magenta pill right of center.
    let mut left_limit = glass_x - 10.0;
    if rect[2] >= 840.0 {
        let disp_w = 78.0;
        let disp_h = 24.0;
        let disp_x = glass_x - 10.0 - disp_w;
        let disp_y = rect[1] + (rect[3] - disp_h) * 0.5;
        let disp_rect = [disp_x, disp_y, disp_w, disp_h];
        if canvas.is_gpu() {
            canvas.focus_glow(disp_rect, 8.0, 5.0, theme.magenta().with_alpha(90));
        }
        canvas.grad_h(disp_rect, 8.0, theme.magenta(), theme.violet);
        let disp_bg = theme.magenta().lerp(theme.violet, 0.5);
        let disp_ink = safe_ink(Color::WHITE, disp_bg, &theme.palette);
        draw_fitted_face(
            canvas,
            [disp_x + 4.0, disp_y + 2.0, disp_w - 8.0, disp_h - 4.0],
            10.5,
            Face::Bold,
            disp_ink,
            TextAlign::Center,
            "Display 1",
        );
        left_limit = disp_x - 10.0;
    }

    // Left brand mark: magenta-violet badge + bold PULSE wordmark.
    let emblem_sz = 26.0;
    let emblem_x = rect[0] + pad_x;
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    canvas.grad_h(
        [emblem_x, emblem_y, emblem_sz, emblem_sz],
        7.0,
        theme.magenta(),
        theme.violet,
    );
    canvas.icon(
        [emblem_x, emblem_y, emblem_sz, emblem_sz],
        15.0,
        icons::ui::ACTIVITY,
        Color::WHITE,
    );

    let word_x = emblem_x + emblem_sz + 8.0;
    let word_w = 64.0;
    let brand_ink = safe_ink(theme.pink_hi, bg_opaque, &theme.palette);
    draw_fitted_face(
        canvas,
        [word_x, rect[1] + 4.0, word_w, rect[3] - 8.0],
        14.0,
        Face::Bold,
        brand_ink,
        TextAlign::Left,
        "PULSE",
    );

    // 3-state Input Ownership Pill Track (`• STREAMING` | `• OSD CAPTURED` | `• GAMING LOCK`).
    let track_x = word_x + word_w + 8.0;
    let track_avail = (left_limit - track_x).max(0.0);
    if track_avail >= 160.0 {
        draw_ownership_track(
            canvas,
            state.snapshot.input_ownership,
            theme,
            bg_opaque,
            [
                track_x,
                rect[1] + (rect[3] - 26.0) * 0.5,
                track_avail.min(392.0),
                26.0,
            ],
        );
    }

    canvas.end_region();
}

/// Renders the compact portrait top bar with PULSE emblem, Display 1 badge, theme toggle, and
/// close button.
fn draw_portrait_top_bar(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Top Status Bar", rect);
    let bg_opaque = theme.panel_opaque();

    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let pad = 6.0;
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let close_w = if metrics.touch { 68.0 } else { 64.0 };
    let theme_w = if metrics.touch { 52.0 } else { 56.0 };

    let close_x = rect[0] + rect[2] - pad - close_w;
    let theme_x = close_x - GAP - theme_w;

    draw_pill_button(
        canvas,
        theme,
        bg_opaque,
        [theme_x, btn_y, theme_w, btn_h],
        "theme:toggle",
        if state.theme_dark { "Dark" } else { "Lite" },
        PillStyle {
            role: ElementRole::Button,
            focused: focused_id == Some("theme:toggle"),
            active: false,
            danger: false,
            emerald: false,
            icon: None,
            font_size: 10.5,
        },
    );

    draw_pill_button(
        canvas,
        theme,
        bg_opaque,
        [close_x, btn_y, close_w, btn_h],
        "close_dashboard",
        "Close",
        PillStyle {
            role: ElementRole::Button,
            focused: focused_id == Some("close_dashboard"),
            active: false,
            danger: false,
            emerald: false,
            icon: None,
            font_size: 10.5,
        },
    );

    // Brand emblem + PULSE + Display 1 badge on left.
    let emblem_sz = 26.0;
    let emblem_x = rect[0] + 8.0;
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    canvas.grad_h(
        [emblem_x, emblem_y, emblem_sz, emblem_sz],
        7.0,
        theme.magenta(),
        theme.violet,
    );
    canvas.icon(
        [emblem_x, emblem_y, emblem_sz, emblem_sz],
        15.0,
        icons::ui::ACTIVITY,
        Color::WHITE,
    );

    let word_x = emblem_x + emblem_sz + 7.0;
    let word_w = 58.0;
    let brand_ink = safe_ink(theme.pink_hi, bg_opaque, &theme.palette);
    draw_fitted_face(
        canvas,
        [word_x, rect[1] + 4.0, word_w, rect[3] - 8.0],
        14.0,
        Face::Bold,
        brand_ink,
        TextAlign::Left,
        "PULSE",
    );

    let disp_x = word_x + word_w + 4.0;
    let disp_w = (theme_x - disp_x - 8.0).min(78.0);
    if disp_w >= 54.0 {
        let disp_h = 24.0;
        let disp_y = rect[1] + (rect[3] - disp_h) * 0.5;
        canvas.grad_h(
            [disp_x, disp_y, disp_w, disp_h],
            7.0,
            theme.magenta(),
            theme.violet,
        );
        let disp_bg = theme.magenta().lerp(theme.violet, 0.5);
        let disp_ink = safe_ink(Color::WHITE, disp_bg, &theme.palette);
        draw_fitted_face(
            canvas,
            [disp_x + 4.0, disp_y + 2.0, disp_w - 8.0, disp_h - 4.0],
            10.0,
            Face::Bold,
            disp_ink,
            TextAlign::Center,
            "Display 1",
        );
    }

    canvas.end_region();
}

/// Renders the 3-state Input Ownership pill track (`STREAMING` | `OSD CAPTURED` | `GAMING LOCK`).
fn draw_ownership_track(
    canvas: &mut Canvas,
    ownership: InputOwnership,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let radius = rect[3] * 0.5;
    let track_bg = theme.recess_fill.blend_over(parent_bg);
    canvas.rounded_rect(rect, radius, theme.recess_fill);
    canvas.outline(rect, radius, 1.0, theme.card_border);

    let compact = rect[2] < 320.0;
    let steps = [
        (
            if compact { "STREAM" } else { "STREAMING" },
            ownership == InputOwnership::Streaming,
            theme.emerald(),
        ),
        (
            if compact { "OSD FOCUS" } else { "OSD CAPTURED" },
            ownership == InputOwnership::OsdCaptured || ownership == InputOwnership::Hub,
            theme.cyan(),
        ),
        (
            if compact { "LOCK" } else { "GAMING LOCK" },
            ownership == InputOwnership::GamingLock,
            theme.violet_hi,
        ),
    ];

    let inner_pad = 3.0;
    let seg_gap = 4.0;
    let total_w = (rect[2] - inner_pad * 2.0 - seg_gap * 2.0).max(0.0);
    let weights = [0.29_f32, 0.40_f32, 0.31_f32];
    let mut cx = rect[0] + inner_pad;
    let sy = rect[1] + inner_pad;
    let sh = (rect[3] - inner_pad * 2.0).max(12.0);
    let sr = sh * 0.5;

    for (idx, (label, active, col)) in steps.iter().enumerate() {
        let sw = if idx == 2 {
            (rect[0] + rect[2] - inner_pad - cx).max(20.0)
        } else {
            (total_w * weights[idx]).floor()
        };
        let srect = [cx, sy, sw, sh];
        let seg_bg = if *active {
            if canvas.is_gpu() {
                canvas.focus_glow(srect, sr, 6.0, col.with_alpha(92));
            }
            let tint = col.with_alpha(44);
            canvas.rounded_rect(srect, sr, tint);
            canvas.outline(srect, sr, 1.0, col.with_alpha(180));
            tint.blend_over(track_bg)
        } else {
            track_bg
        };

        let dot_r = 2.5;
        let dot_x = cx + 8.0;
        let dot_y = sy + sh * 0.5;
        let ink = if *active {
            safe_ink(*col, seg_bg, &theme.palette)
        } else {
            safe_ink(theme.palette.text_muted, seg_bg, &theme.palette)
        };
        canvas.circle([dot_x, dot_y], dot_r, ink);

        draw_fitted_face(
            canvas,
            [cx + 14.0, sy + 1.0, (sw - 18.0).max(0.0), sh - 2.0],
            9.5,
            Face::MonoBold,
            ink,
            TextAlign::Center,
            label,
        );
        cx += sw + seg_gap;
    }

    let active_label = match ownership {
        InputOwnership::Streaming => "STREAMING",
        InputOwnership::OsdCaptured => "OSD CAPTURED",
        InputOwnership::GamingLock => "GAMING LOCK",
        InputOwnership::Hub => "HUB",
    };
    canvas.tag_element(
        "pulse_ownership_banner",
        ElementRole::Label,
        active_label,
        rect,
        false,
        false,
        Some(safe_ink(theme.cyan(), track_bg, &theme.palette)),
        Some(track_bg),
    );
}

/// Renders the Left Quick Session Rail in Dual-Wing Desktop/Tablet mode (`safe_w >= 900`).
fn draw_left_quick_wing(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Quick Session Rail", rect);
    let panel_bg = theme.panel_opaque();

    if canvas.is_gpu() {
        canvas.radial_glow(
            [rect[0] + 64.0, rect[1] + 28.0],
            124.0,
            theme.magenta().with_alpha(36),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    // 2px magenta-to-pink top accent bar.
    canvas.grad_h(
        [
            rect[0] + 10.0,
            rect[1] + 1.0,
            (rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.magenta(),
        theme.pink_hi,
    );

    let pad = 10.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;

    // Wing header: `QUICK SESSION RAIL` + magenta-bordered `WEBRTC · 60 FPS` badge.
    let hdr_h = 32.0;
    let hdr_y = rect[1] + 4.0;
    let badge_txt = format!(
        "{} · {:.0} FPS",
        transport_label(state.snapshot.transport),
        live_fps(state)
    );
    let badge_w = (canvas.measure_text_face(Face::MonoBold, 11.0, &badge_txt).0 + 22.0)
        .clamp(108.0, w * 0.52);
    let badge_rect = [x + w - badge_w, hdr_y + 5.0, badge_w, 22.0];
    let badge_bg = theme.magenta().with_alpha(38).blend_over(panel_bg);
    ui_kit::badge_pill(
        canvas,
        badge_rect,
        &badge_txt,
        safe_ink(theme.pink_hi, badge_bg, &theme.palette),
        theme.magenta().with_alpha(38),
        theme.magenta().with_alpha(120),
    );
    draw_fitted_face(
        canvas,
        [x, hdr_y + 4.0, (w - badge_w - 8.0).max(0.0), 24.0],
        11.0,
        Face::MonoBold,
        safe_ink(theme.palette.text_secondary, panel_bg, &theme.palette),
        TextAlign::Left,
        "QUICK SESSION RAIL",
    );
    canvas.hairline_h(
        rect[0] + 1.0,
        hdr_y + hdr_h,
        rect[2] - 2.0,
        theme.card_border,
    );

    let mut y = hdr_y + hdr_h + 8.0;
    let card_gap = if metrics.touch { 6.0 } else { 8.0 };
    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 30.0 };
    let card_pad = 8.0;
    let kicker_h = 15.0;

    // Card 1: CORNER PERFORMANCE OSD (4-way segmented visual pill backed by `osd:cycle`).
    let osd_card_h = card_pad * 2.0 + kicker_h + 5.0 + btn_h;
    if y + osd_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, osd_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "CORNER PERFORMANCE OSD",
            Some((osd_level_desc(state.perf_osd), theme.palette.text_muted)),
            safe_ink(
                theme.palette.text_secondary,
                theme.card_opaque(),
                &theme.palette,
            ),
        );
        draw_osd_segmented_control(
            canvas,
            state.perf_osd,
            theme,
            [cx, y + card_pad + kicker_h + 5.0, cw, btn_h],
            focused_id == Some("osd:cycle"),
        );
        y += osd_card_h + card_gap;
    }

    // Card 2: CAPTURE & INPUT LOCK (`recording:toggle`, `mode:windowed`, `mode:fullscreen`,
    // capability-gated `mode:seamless`).
    let cap_card_h = card_pad * 2.0 + kicker_h + 5.0 + btn_h;
    if y + cap_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, cap_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        let cap_tag = if state.recording.active {
            "REC · Active"
        } else {
            "Idle · MP4"
        };
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "CAPTURE & INPUT LOCK",
            Some((cap_tag, theme.palette.text_muted)),
            safe_ink(
                theme.palette.text_secondary,
                theme.card_opaque(),
                &theme.palette,
            ),
        );
        let cap_items = build_capture_mode_items(state, metrics.touch);
        draw_quick_item_row(
            canvas,
            theme,
            theme.card_opaque(),
            [cx, y + card_pad + kicker_h + 5.0, cw, btn_h],
            &cap_items,
            focused_id,
            if cap_items.len() >= 4 { 9.5 } else { 10.5 },
        );
        y += cap_card_h + card_gap;
    }

    // Card 3: LIVE PIPELINES (5 square Phosphor icon+label tiles glowing emerald when active).
    let tile_h = if metrics.touch { 52.0 } else { 54.0 };
    let pipe_card_h = card_pad * 2.0 + kicker_h + 5.0 + tile_h;
    if y + pipe_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, pipe_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        let role_tag = match state.snapshot.role {
            SessionRole::Controller => "Primary Controller",
            SessionRole::Collaborator => "Collaborator",
            SessionRole::Viewer => "Viewer Only",
        };
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "LIVE PIPELINES",
            Some((role_tag, theme.palette.text_muted)),
            safe_ink(
                theme.palette.text_secondary,
                theme.card_opaque(),
                &theme.palette,
            ),
        );
        draw_pipeline_tiles(
            canvas,
            state,
            theme,
            theme.card_opaque(),
            [cx, y + card_pad + kicker_h + 5.0, cw, tile_h],
            focused_id,
        );
        y += pipe_card_h + card_gap;
    }

    // Reserve bottom slot for Card 5: QUICK TOOLS so it is always visible and reachable.
    let tools_card_h = card_pad * 2.0 + kicker_h + 5.0 + btn_h;
    let remaining_for_media = max_y - y - tools_card_h - card_gap;

    // Card 4: AUDIO & MPRIS DECK (volume slider_bar + NP track card + prev/play/next + progress).
    let desired_media_h = if remaining_for_media >= 124.0 {
        126.0
    } else if remaining_for_media >= 88.0 {
        90.0
    } else {
        0.0
    };
    if desired_media_h > 0.0 {
        draw_audio_mpris_card(
            canvas,
            theme,
            [x, y, w, desired_media_h],
            desired_media_h >= 116.0,
        );
        y += desired_media_h + card_gap;
    }

    // Card 5: QUICK TOOLS (`modal:pair`, `modal:files`, optional `hub:open`, `disconnect`).
    if y + tools_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, tools_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "QUICK TOOLS",
            Some(("Session", theme.palette.text_muted)),
            safe_ink(
                theme.palette.text_secondary,
                theme.card_opaque(),
                &theme.palette,
            ),
        );
        let tools_items = build_quick_tools_items(state, false);
        draw_quick_item_row(
            canvas,
            theme,
            theme.card_opaque(),
            [cx, y + card_pad + kicker_h + 5.0, cw, btn_h],
            &tools_items,
            focused_id,
            if tools_items.len() >= 4 { 9.5 } else { 10.5 },
        );
        y += tools_card_h + card_gap;
    }

    // Card 6: DISPLAY TOPOLOGY mini status card when extra vertical room remains.
    let rem_topo_h = max_y - y;
    if rem_topo_h >= 62.0 {
        let topo_h = rem_topo_h.min(72.0);
        draw_display_topology_card(canvas, state, theme, [x, y, w, topo_h]);
    }

    canvas.end_region();
}

/// Renders the compact Left Quick Session Wing for landscape phones (`680 <= safe_w < 900`).
fn draw_compact_left_wing(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Quick Session Rail", rect);
    let panel_bg = theme.panel_opaque();
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    canvas.grad_h(
        [rect[0] + 8.0, rect[1] + 1.0, (rect[2] - 16.0).max(0.0), 2.0],
        1.0,
        theme.magenta(),
        theme.pink_hi,
    );

    let pad = 6.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + 8.0;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;
    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };

    // Row 0: 5 Live Pipeline Tiles (`>= 48x48` on touch).
    if y + btn_h <= max_y + 0.5 {
        draw_pipeline_tiles(canvas, state, theme, panel_bg, [x, y, w, btn_h], focused_id);
        y += btn_h + GAP;
    }

    // Row 1: OSD + Capture + Modes.
    if y + btn_h <= max_y + 0.5 {
        let mut row1 = Vec::with_capacity(4);
        row1.push(QuickItem {
            id: "osd:cycle",
            label: format!("OSD:{}", osd_level_short(state.perf_osd)),
            role: ElementRole::Button,
            active: state.perf_osd != PerfOsdLevel::Off,
            danger: false,
            icon: None,
        });
        if state.snapshot.capabilities.supports_recording {
            row1.push(QuickItem {
                id: "recording:toggle",
                label: if state.recording.active {
                    "REC*".to_owned()
                } else {
                    "REC".to_owned()
                },
                role: ElementRole::Toggle,
                active: state.recording.active,
                danger: true,
                icon: None,
            });
        }
        row1.push(QuickItem {
            id: "mode:windowed",
            label: "WIN".to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Windowed,
            danger: false,
            icon: None,
        });
        row1.push(QuickItem {
            id: "mode:fullscreen",
            label: "FULL".to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            icon: None,
        });
        draw_quick_item_row(
            canvas,
            theme,
            panel_bg,
            [x, y, w, btn_h],
            &row1,
            focused_id,
            9.5,
        );
        y += btn_h + GAP;
    }

    // Row 2: Quick Tools (`modal:pair`, `modal:files`, optional `hub:open`, `disconnect`).
    if y + btn_h <= max_y + 0.5 {
        let row2 = build_quick_tools_items(state, true);
        draw_quick_item_row(
            canvas,
            theme,
            panel_bg,
            [x, y, w, btn_h],
            &row2,
            focused_id,
            9.5,
        );
        y += btn_h + GAP;
    }

    // Row 3: Seamless mode if supported, plus live volume/status indicator.
    if state.snapshot.capabilities.supports_seamless && y + btn_h <= max_y + 0.5 {
        draw_pill_button(
            canvas,
            theme,
            panel_bg,
            [x, y, w, btn_h],
            "mode:seamless",
            "Seamless Mode",
            PillStyle {
                role: ElementRole::Chip,
                focused: focused_id == Some("mode:seamless"),
                active: state.snapshot.display_mode == DisplayMode::Seamless,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::MONITOR),
                font_size: 10.5,
            },
        );
    } else if y + 26.0 <= max_y {
        ui_kit::slider_bar(
            canvas,
            [x + 2.0, y + 4.0, w - 4.0, 18.0],
            0.85,
            theme.magenta(),
            theme.pink_hi,
            theme.palette.surface_3,
            Color::WHITE,
            false,
        );
    }

    canvas.end_region();
}

/// Renders the stacked Quick Session Rail on narrow portrait screens (`safe_w < 680`).
fn draw_portrait_quick_rail(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Pulse Quick Session Rail", rect);
    let panel_bg = theme.panel_opaque();

    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    canvas.grad_h(
        [
            rect[0] + 10.0,
            rect[1] + 1.0,
            (rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.magenta(),
        theme.pink_hi,
    );

    let pad = 8.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;

    // Header row.
    let hdr_y = rect[1] + 5.0;
    let badge_txt = format!(
        "{} · {:.0} FPS",
        transport_label(state.snapshot.transport),
        live_fps(state)
    );
    let badge_w = (canvas.measure_text_face(Face::MonoBold, 10.5, &badge_txt).0 + 20.0)
        .clamp(104.0, w * 0.52);
    let badge_bg = theme.magenta().with_alpha(38).blend_over(panel_bg);
    ui_kit::badge_pill(
        canvas,
        [x + w - badge_w, hdr_y + 2.0, badge_w, 20.0],
        &badge_txt,
        safe_ink(theme.pink_hi, badge_bg, &theme.palette),
        theme.magenta().with_alpha(38),
        theme.magenta().with_alpha(120),
    );
    draw_fitted_face(
        canvas,
        [x, hdr_y + 2.0, (w - badge_w - 8.0).max(0.0), 20.0],
        10.5,
        Face::MonoBold,
        safe_ink(theme.palette.text_secondary, panel_bg, &theme.palette),
        TextAlign::Left,
        "QUICK SESSION RAIL",
    );
    canvas.hairline_h(
        rect[0] + 1.0,
        hdr_y + 24.0,
        rect[2] - 2.0,
        theme.card_border,
    );

    let mut y = hdr_y + 29.0;
    let row_gap = 5.0;

    // Row 1: 4-way segmented Corner Performance OSD (`osd:cycle`).
    if y + btn_h <= max_y + 0.5 {
        draw_osd_segmented_control(
            canvas,
            state.perf_osd,
            theme,
            [x, y, w, btn_h],
            focused_id == Some("osd:cycle"),
        );
        y += btn_h + row_gap;
    }

    // Row 2: Capture & Display Modes (`recording:toggle`, `mode:*`).
    if y + btn_h <= max_y + 0.5 {
        let cap_items = build_capture_mode_items(state, true);
        draw_quick_item_row(
            canvas,
            theme,
            panel_bg,
            [x, y, w, btn_h],
            &cap_items,
            focused_id,
            10.0,
        );
        y += btn_h + row_gap;
    }

    // Row 3: 5 Live Pipeline Tiles (`stream:*`).
    let tile_h = if metrics.touch { 48.0 } else { 42.0 };
    if y + tile_h <= max_y + 0.5 {
        draw_pipeline_tiles(
            canvas,
            state,
            theme,
            panel_bg,
            [x, y, w, tile_h],
            focused_id,
        );
        y += tile_h + row_gap;
    }

    // Row 4: Quick Tools (`modal:pair`, `modal:files`, optional `hub:open`, `translucency:cycle`, `disconnect`).
    if y + btn_h <= max_y + 0.5 {
        let mut tools = build_quick_tools_items(state, true);
        if tools.len() < 5 {
            tools.insert(
                tools.len().saturating_sub(1),
                QuickItem {
                    id: "translucency:cycle",
                    label: format!("{}%", state.translucency),
                    role: ElementRole::Button,
                    active: false,
                    danger: false,
                    icon: None,
                },
            );
        }
        draw_quick_item_row(
            canvas,
            theme,
            panel_bg,
            [x, y, w, btn_h],
            &tools,
            focused_id,
            9.5,
        );
    }

    canvas.end_region();
}

/// Renders the Right Configuration & Tools Blade with ultraviolet-to-cyan top accent bar,
/// `PromptFont` `LB`/`RB` bumper tab bar, 1-click activity profiles, policy-gated shell switcher,
/// and all five category tabs.
fn draw_right_config_wing(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
    focused_id: Option<&str>,
    compact: bool,
) {
    canvas.begin_region(RegionKind::Content, "Pulse Configuration Blade", rect);
    let panel_bg = theme.panel_opaque();

    if canvas.is_gpu() {
        canvas.radial_glow(
            [rect[0] + rect[2] - 72.0, rect[1] + 28.0],
            132.0,
            theme.violet.with_alpha(36),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    // 2px ultraviolet-to-cyan top accent bar.
    canvas.grad_h(
        [
            rect[0] + 10.0,
            rect[1] + 1.0,
            (rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.violet,
        theme.cyan(),
    );

    let pad = if compact { 8.0 } else { 10.0 };
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;

    // Wing header: `CONFIGURATION & TOOLS` + violet `DISPLAY 1` badge (omitted only on ultra-short
    // landscape phones so tabs and controls have maximum height).
    let show_header = rect[3] >= 290.0;
    let mut y = rect[1] + 6.0;
    if show_header {
        let hdr_h = if compact { 26.0 } else { 32.0 };
        let disp_w = 78.0;
        let disp_bg = theme.violet.with_alpha(44).blend_over(panel_bg);
        ui_kit::badge_pill(
            canvas,
            [x + w - disp_w, y + (hdr_h - 20.0) * 0.5, disp_w, 20.0],
            "DISPLAY 1",
            safe_ink(theme.violet_hi, disp_bg, &theme.palette),
            theme.violet.with_alpha(44),
            theme.violet.with_alpha(130),
        );
        draw_fitted_face(
            canvas,
            [x, y + 2.0, (w - disp_w - 8.0).max(0.0), hdr_h - 4.0],
            if compact { 10.5 } else { 11.0 },
            Face::MonoBold,
            safe_ink(theme.palette.text_secondary, panel_bg, &theme.palette),
            TextAlign::Left,
            "CONFIGURATION & TOOLS",
        );
        canvas.hairline_h(rect[0] + 1.0, y + hdr_h, rect[2] - 2.0, theme.card_border);
        y += hdr_h + 6.0;
    }

    let row_h = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };
    if y + row_h > max_y + 0.5 || w < 64.0 {
        canvas.end_region();
        return;
    }

    // Bumper Tab Bar flanked by real PromptFont `LB` and `RB` badges.
    let active_tab = state.active_tab % TAB_TITLES.len();
    draw_bumper_tab_bar(
        canvas,
        theme,
        panel_bg,
        [x, y, w, row_h],
        active_tab,
        focused_id,
        metrics.touch,
    );
    y += row_h + 6.0;
    canvas.hairline_h(rect[0] + 1.0, y - 2.0, rect[2] - 2.0, theme.card_border);
    y += 4.0;

    let translator = state.translator();
    let ctx = conditional_context(state);
    let font_size = if metrics.touch { 11.5 } else { 11.0 };

    match active_tab {
        0 => {
            draw_video_tab(
                canvas,
                state,
                metrics,
                theme,
                panel_bg,
                &translator,
                &ctx,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
                compact,
            );
        }
        1 => {
            let controls = filter_controls(
                Some(ControlCategory::Display),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            draw_category_card_controls(
                canvas,
                state,
                metrics,
                theme,
                panel_bg,
                &translator,
                &ctx,
                "DISPLAY & SCALING PIPELINE",
                Some(("Per-Display", theme.cyan())),
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        2 => {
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
            draw_category_card_controls(
                canvas,
                state,
                metrics,
                theme,
                panel_bg,
                &translator,
                &ctx,
                "AUDIO & MEDIA PIPELINE",
                Some(("Opus / MPRIS", theme.pink_hi)),
                &controls,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        3 => {
            draw_tools_tab(
                canvas,
                state,
                metrics,
                theme,
                panel_bg,
                &translator,
                &ctx,
                [x, y, w, (max_y - y).max(0.0)],
                row_h,
                focused_id,
                font_size,
            );
        }
        _ => {
            draw_telemetry_tab(
                canvas,
                state,
                theme,
                panel_bg,
                [x, y, w, (max_y - y).max(0.0)],
            );
        }
    }

    canvas.end_region();
}

/// Renders the Bumper Tab Bar with flanking `PromptFont` `LB` and `RB` keycaps and 5 tabs.
fn draw_bumper_tab_bar(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    active_tab: usize,
    focused_id: Option<&str>,
    touch: bool,
) {
    let show_bumpers = rect[2] >= 360.0 && (!touch || rect[2] >= 440.0);
    let bump_w = if show_bumpers { 28.0 } else { 0.0 };
    let bump_gap = if show_bumpers { 6.0 } else { 0.0 };

    if show_bumpers {
        let bump_h = rect[3].min(26.0);
        let bump_y = rect[1] + (rect[3] - bump_h) * 0.5;
        let lb_rect = [rect[0], bump_y, bump_w, bump_h];
        let rb_rect = [rect[0] + rect[2] - bump_w, bump_y, bump_w, bump_h];
        for (brect, glyph) in [(lb_rect, icons::prompt::LB), (rb_rect, icons::prompt::RB)] {
            let bbg = theme.cyan().with_alpha(26).blend_over(parent_bg);
            canvas.rounded_rect(brect, 6.0, theme.cyan().with_alpha(26));
            canvas.outline(brect, 6.0, 1.0, theme.cyan().with_alpha(110));
            canvas.prompt_glyph(
                brect,
                15.0,
                glyph,
                safe_ink(theme.cyan(), bbg, &theme.palette),
            );
        }
    }

    let tabs_x = rect[0] + bump_w + bump_gap;
    let tabs_w = (rect[2] - (bump_w + bump_gap) * 2.0).max(0.0);
    let labels = if tabs_w < 370.0 {
        TAB_SHORT
    } else {
        TAB_TITLES
    };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
    let tab_w = ((tabs_w - GAP * 4.0) / 5.0).floor();

    for idx in 0..5 {
        let tx = tabs_x + (idx as f32) * (tab_w + GAP);
        let tw = if idx == 4 {
            (tabs_x + tabs_w - tx).max(tab_w)
        } else {
            tab_w
        };
        let trect = [tx, rect[1], tw, rect[3]];
        let focused = focused_id == Some(tab_ids[idx]);
        let active = active_tab == idx;

        if canvas.is_gpu() {
            if focused {
                canvas.focus_glow(trect, 8.0, 8.0, theme.cyan().with_alpha(145));
            } else if active {
                canvas.focus_glow(trect, 8.0, 5.0, theme.magenta().with_alpha(86));
            }
        }

        let bg_opaque = if active {
            let l = theme.magenta().with_alpha(if theme.dark { 72 } else { 52 });
            let r = theme.violet.with_alpha(if theme.dark { 82 } else { 58 });
            canvas.grad_h(trect, 8.0, l, r);
            l.lerp(r, 0.5).blend_over(parent_bg)
        } else if focused {
            let f = theme.btn_fill;
            canvas.rounded_rect(trect, 8.0, f);
            f.blend_over(parent_bg)
        } else {
            let f = theme.palette.surface_2.with_alpha(120);
            canvas.rounded_rect(trect, 8.0, f);
            f.blend_over(parent_bg)
        };

        let border = if focused {
            theme.cyan()
        } else if active {
            theme.magenta()
        } else {
            Color::TRANSPARENT
        };
        if border.a > 0 {
            canvas.outline(trect, 8.0, if focused { 2.0 } else { 1.0 }, border);
        }

        let fg = if active || focused {
            safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette)
        } else {
            safe_ink(theme.palette.text_secondary, bg_opaque, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [tx + 4.0, rect[1] + 2.0, (tw - 8.0).max(0.0), rect[3] - 4.0],
            if touch { 11.5 } else { 11.0 },
            if active { Face::Bold } else { Face::Regular },
            fg,
            TextAlign::Center,
            labels[idx],
        );

        canvas.tag_element(
            tab_ids[idx],
            ElementRole::Tab,
            labels[idx],
            trect,
            focused,
            true,
            Some(fg),
            Some(bg_opaque),
        );
    }
}

/// Renders Tab 0 (`Video`): 1-Click Activity Profiles, policy-gated Shell Switcher, Transport &
/// Codec Pipeline card with glowing sliders, and Color/Turbo/Still Refinement card with real
/// `ui_kit::toggle_switch` controls.
#[expect(
    clippy::too_many_arguments,
    reason = "tab renderer consumes canvas, state, metrics, theme, translator, context, bounds, and focus"
)]
fn draw_video_tab(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    parent_bg: Color,
    translator: &Translator,
    ctx: &ConditionalContext,
    rect: [f32; 4],
    row_h: f32,
    focused_id: Option<&str>,
    font_size: f32,
    compact: bool,
) {
    let x = rect[0];
    let mut y = rect[1];
    let w = rect[2];
    let max_y = rect[1] + rect[3];

    // 1. 1-CLICK ACTIVITY PROFILES (`preset:*`).
    if !state.presets.presets.is_empty() {
        let show_card = !compact && rect[3] >= 360.0;
        let card_pad = if show_card { 8.0 } else { 0.0 };
        let kicker_h = if show_card { 14.0 } else { 0.0 };
        let block_h = if show_card {
            card_pad * 2.0 + kicker_h + 5.0 + row_h
        } else {
            row_h
        };
        if y + block_h <= max_y + 0.5 {
            let row_bg = if show_card {
                draw_section_card(canvas, theme, [x, y, w, block_h]);
                ui_kit::section_kicker(
                    canvas,
                    [x + card_pad, y + card_pad, w - card_pad * 2.0, kicker_h],
                    "1-CLICK ACTIVITY PROFILES",
                    Some(("Real Selkies Knobs", theme.palette.text_muted)),
                    safe_ink(
                        theme.palette.text_secondary,
                        theme.card_opaque(),
                        &theme.palette,
                    ),
                );
                theme.card_opaque()
            } else {
                parent_bg
            };
            let row_y = if show_card {
                y + card_pad + kicker_h + 5.0
            } else {
                y
            };
            draw_presets_row(
                canvas,
                state,
                theme,
                row_bg,
                [x + card_pad, row_y, w - card_pad * 2.0, row_h],
                focused_id,
                font_size,
            );
            y += block_h + GAP;
        }
    }

    // 2. Policy-gated Live Shell Switcher (`shell:*`, ONLY rendered when `can_switch()`).
    if state.shell_policy.can_switch() && y + row_h <= max_y + 0.5 {
        draw_shell_switcher_row(
            canvas,
            state,
            theme,
            parent_bg,
            [x, y, w, row_h],
            focused_id,
            font_size,
        );
        y += row_h + GAP;
    }

    let all_video = filter_controls(
        Some(ControlCategory::Video),
        &state.palette_query,
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    );

    // Partition into Pipeline (encoder/bitrate/framerate/rate_control/crf) and Refinement toggles.
    let mut pipeline_specs: Vec<&'static ControlSpec> = Vec::new();
    let mut refine_specs: Vec<&'static ControlSpec> = Vec::new();
    for &spec in &all_video {
        match spec.id {
            "video.encoder"
            | "video.bitrate"
            | "video.framerate"
            | "video.rate_control"
            | "video.crf"
            | "video.jpeg_quality"
            | "video.paintover_jpeg_quality" => pipeline_specs.push(spec),
            "video.stream_toggle" => {}
            _ => refine_specs.push(spec),
        }
    }

    // Prioritize signature color, turbo, and paint-over refinement toggles to match PULSE layout.
    let refine_priority = [
        "video.chroma_444",
        "video.ten_bit",
        "video.streaming_mode",
        "video.paint_over",
        "video.lossless_still",
    ];
    refine_specs.sort_by_key(|s| {
        refine_priority
            .iter()
            .position(|p| *p == s.id)
            .unwrap_or(refine_priority.len())
    });

    let rem_h = (max_y - y).max(0.0);
    if rem_h < row_h {
        return;
    }

    // Compact / tight height path: render unified list cleanly inside remaining space.
    if compact || rem_h < 280.0 {
        let mut combined = pipeline_specs;
        combined.extend(refine_specs);
        draw_control_list(
            canvas,
            state,
            metrics,
            theme,
            parent_bg,
            translator,
            ctx,
            &combined,
            [x, y, w, rem_h],
            row_h,
            focused_id,
            font_size,
        );
        return;
    }

    // Full PS5 Desktop layout: Card A (Transport & Codec Pipeline) + Card B (Color, Turbo & Still).
    let card_pad = 9.0;
    let header_h = 18.0;
    let transport_row_h = 26.0;
    let ctrl_row_h = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };
    let slider_row_h = if metrics.touch { TOUCH_MIN_PX } else { 42.0 };
    let inner_gap = 5.0;

    // Select top pipeline items (`video.encoder`, `video.bitrate`, `video.framerate`, plus
    // `video.rate_control` if extra height like 1080p is available).
    let pipe_order = if rem_h >= 470.0 {
        &[
            "video.encoder",
            "video.rate_control",
            "video.bitrate",
            "video.framerate",
        ][..]
    } else {
        &["video.encoder", "video.bitrate", "video.framerate"][..]
    };
    let shown_pipe: Vec<&'static ControlSpec> = pipe_order
        .iter()
        .filter_map(|id| pipeline_specs.iter().copied().find(|s| s.id == *id))
        .collect();

    let pipe_rows_h: f32 = shown_pipe
        .iter()
        .map(|s| match s.widget {
            ControlWidgetKind::Slider { .. } => slider_row_h,
            _ => ctrl_row_h,
        })
        .sum::<f32>()
        + inner_gap * (shown_pipe.len() as f32);

    let card_a_h =
        (card_pad * 2.0 + header_h + 6.0 + transport_row_h + inner_gap + pipe_rows_h).min(rem_h);

    draw_section_card(canvas, theme, [x, y, w, card_a_h]);
    let card_bg = theme.card_opaque();
    let cx = x + card_pad;
    let cw = (w - card_pad * 2.0).max(0.0);
    let mut cy = y + card_pad;

    // Header + cyan `DUAL-MODE READY` badge.
    let badge_w = 112.0_f32.min(cw * 0.42);
    let badge_bg = theme.cyan().with_alpha(30).blend_over(card_bg);
    ui_kit::badge_pill(
        canvas,
        [cx + cw - badge_w, cy, badge_w, header_h],
        "DUAL-MODE READY",
        safe_ink(theme.cyan(), badge_bg, &theme.palette),
        theme.cyan().with_alpha(30),
        theme.cyan().with_alpha(120),
    );
    draw_fitted_face(
        canvas,
        [cx, cy + 1.0, (cw - badge_w - 8.0).max(0.0), header_h - 2.0],
        10.0,
        Face::MonoBold,
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        TextAlign::Left,
        "TRANSPORT & CODEC PIPELINE",
    );
    cy += header_h + 6.0;

    // Visual Streaming Transport row (`WebRTC | WebSockets` segmented badge).
    if cy + transport_row_h <= y + card_a_h - card_pad + 0.5 {
        draw_transport_indicator_row(
            canvas,
            state.snapshot.transport,
            theme,
            card_bg,
            [cx, cy, cw, transport_row_h],
        );
        cy += transport_row_h + inner_gap;
    }

    // Pipeline interactive controls (`video.encoder`, `video.bitrate` slider, `video.framerate` slider).
    let card_a_limit = y + card_a_h - card_pad;
    for spec in &shown_pipe {
        let rh = match spec.widget {
            ControlWidgetKind::Slider { .. } => slider_row_h,
            _ => ctrl_row_h,
        };
        if cy + rh > card_a_limit + 0.5 {
            break;
        }
        draw_control_row(
            canvas,
            state,
            theme,
            card_bg,
            translator,
            ctx,
            spec,
            [cx, cy, cw, rh],
            focused_id,
            font_size,
        );
        cy += rh + inner_gap;
    }

    y += card_a_h + 8.0;

    // Card B: `COLOR, TURBO & STILL REFINEMENT` with real `ui_kit::toggle_switch`es.
    let card_b_h = (max_y - y).max(0.0);
    if card_b_h >= card_pad * 2.0 + header_h + ctrl_row_h {
        draw_section_card(canvas, theme, [x, y, w, card_b_h]);
        let mut by = y + card_pad;
        ui_kit::section_kicker(
            canvas,
            [cx, by, cw, 16.0],
            "COLOR, TURBO & STILL REFINEMENT",
            Some(("5-Level Precedence", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        by += 20.0;

        let card_b_limit = y + card_b_h - card_pad;
        for spec in &refine_specs {
            let rh = match spec.widget {
                ControlWidgetKind::Slider { .. } => slider_row_h,
                _ => ctrl_row_h,
            };
            if by + rh > card_b_limit + 0.5 {
                break;
            }
            draw_control_row(
                canvas,
                state,
                theme,
                card_bg,
                translator,
                ctx,
                spec,
                [cx, by, cw, rh],
                focused_id,
                font_size,
            );
            by += rh + inner_gap;
        }
    }
}

/// Renders a section card containing filtered controls for Display or Audio tabs.
#[expect(
    clippy::too_many_arguments,
    reason = "category card helper binds title, badge, controls, bounds, and focus"
)]
fn draw_category_card_controls(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    parent_bg: Color,
    translator: &Translator,
    ctx: &ConditionalContext,
    title: &str,
    right_tag: Option<(&str, Color)>,
    controls: &[&'static ControlSpec],
    rect: [f32; 4],
    row_h: f32,
    focused_id: Option<&str>,
    font_size: f32,
) {
    if rect[3] < row_h {
        return;
    }
    if rect[3] < 130.0 {
        draw_control_list(
            canvas, state, metrics, theme, parent_bg, translator, ctx, controls, rect, row_h,
            focused_id, font_size,
        );
        return;
    }

    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 9.0;
    let cx = rect[0] + pad;
    let cw = (rect[2] - pad * 2.0).max(0.0);
    ui_kit::section_kicker(
        canvas,
        [cx, rect[1] + pad, cw, 16.0],
        title,
        right_tag,
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    draw_control_list(
        canvas,
        state,
        metrics,
        theme,
        card_bg,
        translator,
        ctx,
        controls,
        [
            cx,
            rect[1] + pad + 22.0,
            cw,
            (rect[3] - pad * 2.0 - 22.0).max(0.0),
        ],
        row_h,
        focused_id,
        font_size,
    );
}

/// Renders Tab 3 (`Tools`): quick modal launchers, live 16-button `ui_kit::gamepad_visualizer`,
/// P1-P4 Viewer Grants slots, and remaining input/gamepad/workspace controls.
#[expect(
    clippy::too_many_arguments,
    reason = "tools tab renderer consumes canvas, state, metrics, theme, translator, context, bounds, and focus"
)]
fn draw_tools_tab(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    parent_bg: Color,
    translator: &Translator,
    ctx: &ConditionalContext,
    rect: [f32; 4],
    row_h: f32,
    focused_id: Option<&str>,
    font_size: f32,
) {
    let x = rect[0];
    let mut y = rect[1];
    let w = rect[2];
    let max_y = rect[1] + rect[3];

    // Row 0: Quick Modal Launchers (`modal:apps`, `modal:presets`, `modal:diagnostics`, `modal:pelorus`).
    if y + row_h <= max_y + 0.5 {
        let modals = [
            QuickItem {
                id: "modal:apps",
                label: "Apps".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                icon: if w >= 360.0 {
                    Some(icons::ui::GRID)
                } else {
                    None
                },
            },
            QuickItem {
                id: "modal:presets",
                label: "Presets".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                icon: if w >= 360.0 {
                    Some(icons::ui::SPARKLE)
                } else {
                    None
                },
            },
            QuickItem {
                id: "modal:diagnostics",
                label: "Diag".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                icon: if w >= 360.0 {
                    Some(icons::ui::TERMINAL)
                } else {
                    None
                },
            },
            QuickItem {
                id: "modal:pelorus",
                label: "Pelorus".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                icon: if w >= 360.0 {
                    Some(icons::ui::WRENCH)
                } else {
                    None
                },
            },
        ];
        draw_quick_item_row(
            canvas,
            theme,
            parent_bg,
            [x, y, w, row_h],
            &modals,
            focused_id,
            10.0,
        );
        y += row_h + GAP;
    }

    // Live 16-button `ui_kit::gamepad_visualizer` card when vertical height allows.
    let viz_card_h = if max_y - y >= 260.0 { 114.0 } else { 0.0 };
    if viz_card_h > 0.0 {
        let viz_card = [x, y, w, viz_card_h];
        draw_section_card(canvas, theme, viz_card);
        let card_bg = theme.card_opaque();
        ui_kit::section_kicker(
            canvas,
            [x + 8.0, y + 7.0, w - 16.0, 15.0],
            "LIVE 16-BUTTON GAMEPAD DIAGNOSTIC",
            Some(("XInput / SDL", theme.emerald())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        // Show active shoulder/face mask based on live gamepad stream status.
        let pad_active = stream_enabled(state, "gamepad_enabled", true, ctx);
        let active_mask = if pad_active { 0b0000_0001_0001_0001 } else { 0 };
        ui_kit::gamepad_visualizer(
            canvas,
            [x + 12.0, y + 24.0, w - 24.0, viz_card_h - 30.0],
            &theme.palette,
            active_mask,
        );
        canvas.tag_element(
            "pulse_gamepad_visualizer",
            ElementRole::Chart,
            "Live 16-Button Gamepad Visualizer",
            viz_card,
            false,
            false,
            Some(theme.palette.text_primary),
            Some(card_bg),
        );
        y += viz_card_h + GAP;
    }

    // P1-P4 Viewer Grants Slots (`grant_input:*`, `grant_pad:*`).
    if !state.viewer_grants.is_empty() {
        y = draw_viewer_grants_p1_p4(
            canvas,
            state,
            theme,
            parent_bg,
            [x, y, w, row_h],
            max_y,
            focused_id,
            font_size,
        );
    }

    // Remaining Gamepad / Input / Workspace controls.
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
    draw_control_list(
        canvas,
        state,
        metrics,
        theme,
        parent_bg,
        translator,
        ctx,
        &controls,
        [x, y, w, (max_y - y).max(0.0)],
        row_h,
        focused_id,
        font_size,
    );
}

/// Renders Tab 4 (`Telemetry`): `area_sparkline`, host resource bars, latency waterfall, and
/// dynamic 12 WebSockets / 16 WebRTC telemetry tiles.
fn draw_telemetry_tab(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
) {
    if rect[2] < 80.0 || rect[3] < 48.0 {
        return;
    }
    let card_bg = theme.card_opaque();
    let tile_bg = theme.btn_fill.blend_over(parent_bg);
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    let (gpu, cpu, mem) = live_resource_pcts(state);

    // Top chart row: FPS area_sparkline + host resource utilization bars.
    let top_h = if rect[3] >= 240.0 {
        96.0
    } else {
        (rect[3] * 0.44).clamp(52.0, 78.0)
    };
    if y + top_h <= max_y + 0.5 {
        if rect[2] >= 320.0 {
            let gap = 8.0;
            let spark_w = ((rect[2] - gap) * 0.58).floor();
            let res_w = (rect[2] - gap - spark_w).max(0.0);
            draw_spark_box(canvas, state, theme, card_bg, [rect[0], y, spark_w, top_h]);

            let res_rect = [rect[0] + spark_w + gap, y, res_w, top_h];
            draw_section_card(canvas, theme, res_rect);
            draw_resource_bars(
                canvas,
                theme,
                card_bg,
                [
                    res_rect[0] + 8.0,
                    res_rect[1] + 8.0,
                    res_rect[2] - 16.0,
                    res_rect[3] - 16.0,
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
                Some(theme.palette.text_primary),
                Some(card_bg),
            );
        } else {
            draw_spark_box(canvas, state, theme, card_bg, [rect[0], y, rect[2], top_h]);
        }
        y += top_h + 8.0;
    }

    // Pipeline latency waterfall strip when vertical room permits.
    let wf_h = 34.0;
    if y + wf_h + 80.0 <= max_y {
        let wf_card = [rect[0], y, rect[2], wf_h];
        draw_section_card(canvas, theme, wf_card);
        let stages = state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms).sum();
        let tag = format!("{total_ms:.1} ms total");
        ui_kit::section_kicker(
            canvas,
            [rect[0] + 8.0, y + 4.0, rect[2] - 16.0, 12.0],
            "PIPELINE WATERFALL",
            Some((&tag, theme.cyan())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        ui_kit::stacked_waterfall_bar(
            canvas,
            [rect[0] + 8.0, y + 19.0, rect[2] - 16.0, 9.0],
            &[
                (stages[0].duration_ms, theme.cyan()),
                (stages[1].duration_ms, theme.magenta()),
                (stages[2].duration_ms, theme.violet),
                (stages[3].duration_ms, theme.palette.warning),
                (stages[4].duration_ms, theme.emerald()),
            ],
            4.5,
        );
        y += wf_h + 8.0;
    }

    // Dynamic 12 WebSockets / 16 WebRTC telemetry tiles.
    let rem_h = (max_y - y).max(0.0);
    if rem_h < 32.0 {
        return;
    }
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if rect[2] >= 420.0 {
        4
    } else if rect[2] >= 250.0 {
        3
    } else {
        2
    };
    let tile_gap = 6.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    let tile_h = if rem_h >= 184.0 { 42.0 } else { 32.0 };

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = rect[0] + (col as f32) * (tile_w + tile_gap);
        let ty = y + (row as f32) * (tile_h + tile_gap);
        if ty + tile_h > max_y + 0.5 {
            break;
        }
        draw_telemetry_tile(canvas, theme, tile_bg, [tx, ty, tile_w, tile_h], tile);
    }
}

/// Renders the bottom adaptive `PromptFont` input legend bar with real console gamepad and
/// keyboard keycap glyphs and a right-aligned input mode pill.
fn draw_prompt_footer(
    canvas: &mut Canvas,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Osd, "Pulse Input Legend", rect);
    let bg_opaque = theme.panel_opaque();

    ui_kit::glass_panel(
        canvas,
        rect,
        10.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if canvas.is_gpu() {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let pad_x = 10.0;
    let mut right_limit = rect[0] + rect[2] - pad_x;

    // Right input mode pill on wider viewports.
    if rect[2] >= 620.0 && rect[3] >= 24.0 {
        let mode_lbl = if metrics.touch {
            "Touch"
        } else {
            "Gamepad / KB"
        };
        let pill_w =
            (canvas.measure_text_face(Face::MonoBold, 11.0, mode_lbl).0 + 22.0).clamp(76.0, 134.0);
        let pill_h = (rect[3] - 10.0).clamp(16.0, 22.0);
        let pill_x = right_limit - pill_w;
        let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
        let pill_bg = theme.cyan().with_alpha(32).blend_over(bg_opaque);
        ui_kit::badge_pill(
            canvas,
            [pill_x, pill_y, pill_w, pill_h],
            mode_lbl,
            safe_ink(theme.cyan(), pill_bg, &theme.palette),
            theme.cyan().with_alpha(32),
            theme.cyan().with_alpha(130),
        );
        let mode_tag_w = 72.0;
        draw_fitted_face(
            canvas,
            [
                pill_x - mode_tag_w - 6.0,
                rect[1] + 2.0,
                mode_tag_w,
                rect[3] - 4.0,
            ],
            10.0,
            Face::Regular,
            safe_ink(theme.palette.text_muted, bg_opaque, &theme.palette),
            TextAlign::Right,
            "Input Mode:",
        );
        right_limit = pill_x - mode_tag_w - 14.0;
    }

    // Left PromptFont keycap glyphs + concise action labels.
    let items: &[(&str, Color, &str)] = if rect[2] >= 740.0 {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Navigate"),
            (icons::prompt::A, theme.emerald(), "Activate"),
            (icons::prompt::LB, theme.cyan(), "Prev Tab"),
            (icons::prompt::RB, theme.cyan(), "Next Tab"),
            (icons::prompt::KEY_TAB, theme.violet_hi, "Wing"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    } else if rect[2] >= 460.0 {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Move"),
            (icons::prompt::A, theme.emerald(), "Select"),
            (icons::prompt::LB, theme.cyan(), "Tab"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    } else {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Move"),
            (icons::prompt::A, theme.emerald(), "OK"),
            (icons::prompt::B, theme.palette.danger, "Back"),
        ]
    };

    let mut cx = rect[0] + pad_x;
    let cap_h = (rect[3] - 8.0).clamp(16.0, 22.0);
    let cap_w = (cap_h + 4.0).clamp(20.0, 26.0);
    let cap_y = rect[1] + (rect[3] - cap_h) * 0.5;
    let label_sz = (rect[3] * 0.42).clamp(9.5, 11.0);
    let label_ink = safe_ink(theme.palette.text_secondary, bg_opaque, &theme.palette);

    for &(glyph, accent, text) in items {
        let text_w = canvas
            .measure_text_face(Face::Regular, label_sz, text)
            .0
            .ceil()
            + 4.0;
        let needed = cap_w + 5.0 + text_w + 10.0;
        if cx + needed > right_limit + 4.0 {
            break;
        }
        let cap_rect = [cx, cap_y, cap_w, cap_h];
        let cap_bg = accent.with_alpha(32).blend_over(bg_opaque);
        canvas.rounded_rect(cap_rect, 5.0, accent.with_alpha(32));
        canvas.outline(cap_rect, 5.0, 1.0, accent.with_alpha(130));
        canvas.prompt_glyph(
            cap_rect,
            (cap_h * 0.72).clamp(11.0, 15.0),
            glyph,
            safe_ink(accent, cap_bg, &theme.palette),
        );

        let lx = cx + cap_w + 5.0;
        let lw = (right_limit - lx).min(text_w).max(0.0);
        draw_fitted_face(
            canvas,
            [lx, rect[1] + 2.0, lw, rect[3] - 4.0],
            label_sz,
            Face::Regular,
            label_ink,
            TextAlign::Left,
            text,
        );
        cx += needed;
    }

    canvas.tag_element(
        "pulse_input_legend",
        ElementRole::Label,
        "D-Pad Navigate  A Activate  LB/RB Tab  B Close",
        rect,
        false,
        false,
        Some(label_ink),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Draws the compact Display Topology card at the bottom of the Left Quick Session Rail.
fn draw_display_topology_card(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    rect: [f32; 4],
) {
    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 8.0;
    let x = rect[0] + pad;
    let y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);

    ui_kit::section_kicker(
        canvas,
        [x, y, w, 14.0],
        "DISPLAY TOPOLOGY",
        Some(("1 Active", theme.palette.text_muted)),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );

    let stage_y = y + 18.0;
    let stage_h = (rect[1] + rect[3] - stage_y - pad).max(20.0);
    let stage_rect = [x, stage_y, w, stage_h];
    canvas.rounded_rect(stage_rect, 7.0, theme.recess_fill);
    canvas.outline(stage_rect, 7.0, 1.0, theme.card_border);

    let mon_w = (w * 0.56).clamp(112.0, 180.0);
    let mon_h = (stage_h - 8.0).max(16.0);
    let mon_x = stage_rect[0] + (stage_rect[2] - mon_w) * 0.5;
    let mon_y = stage_rect[1] + (stage_rect[3] - mon_h) * 0.5;
    let mon_rect = [mon_x, mon_y, mon_w, mon_h];
    let mon_tint = theme.cyan().with_alpha(28);
    let mon_bg = mon_tint.blend_over(theme.recess_fill.blend_over(card_bg));
    if canvas.is_gpu() {
        canvas.focus_glow(mon_rect, 6.0, 5.0, theme.cyan().with_alpha(80));
    }
    canvas.rounded_rect(mon_rect, 6.0, mon_tint);
    canvas.outline(mon_rect, 6.0, 1.0, theme.cyan());

    let res_lbl = format!(
        "D1 · {}x{} @ {:.0}Hz",
        state.snapshot.telemetry.width.max(1280),
        state.snapshot.telemetry.height.max(720),
        live_fps(state)
    );
    draw_fitted_face(
        canvas,
        [
            mon_x + 6.0,
            mon_y + 1.0,
            (mon_w - 12.0).max(0.0),
            mon_h - 2.0,
        ],
        9.5,
        Face::MonoBold,
        safe_ink(theme.cyan(), mon_bg, &theme.palette),
        TextAlign::Center,
        &res_lbl,
    );
}

/// Draws a recessed inner PULSE section card container.
fn draw_section_card(canvas: &mut Canvas, theme: &PulseTheme, rect: [f32; 4]) {
    canvas.rounded_rect(rect, 10.0, theme.card_fill);
    canvas.outline(rect, 10.0, 1.0, theme.card_border);
}

/// Renders the 4-way segmented Corner Performance OSD bar (`Off | Badge | Strip | Scope`) backed
/// by the `osd:cycle` action with glowing cyan focus halo.
fn draw_osd_segmented_control(
    canvas: &mut Canvas,
    active_level: PerfOsdLevel,
    theme: &PulseTheme,
    rect: [f32; 4],
    focused: bool,
) {
    let bg_opaque = theme.recess_fill.blend_over(theme.card_opaque());
    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 9.0, 9.0, theme.cyan().with_alpha(150));
    }
    canvas.rounded_rect(rect, 9.0, theme.recess_fill);
    canvas.outline(
        rect,
        9.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else {
            theme.card_border
        },
    );

    let pad = 3.0;
    let gap = 4.0;
    let seg_w = ((rect[2] - pad * 2.0 - gap * 3.0) / 4.0).floor();
    let seg_h = (rect[3] - pad * 2.0).max(16.0);
    let sy = rect[1] + pad;

    for (idx, (label, level)) in OSD_SEGMENTS.iter().enumerate() {
        let sx = rect[0] + pad + (idx as f32) * (seg_w + gap);
        let sw = if idx == 3 {
            (rect[0] + rect[2] - pad - sx).max(seg_w)
        } else {
            seg_w
        };
        let srect = [sx, sy, sw, seg_h];
        let is_active = active_level == *level;
        let seg_bg = if is_active {
            let l = theme.magenta().with_alpha(if theme.dark { 78 } else { 54 });
            let r = theme.violet.with_alpha(if theme.dark { 92 } else { 64 });
            if canvas.is_gpu() {
                canvas.focus_glow(srect, 7.0, 6.0, theme.cyan().with_alpha(115));
            }
            canvas.grad_h(srect, 7.0, l, r);
            canvas.outline(srect, 7.0, 1.5, theme.cyan());
            l.lerp(r, 0.5).blend_over(bg_opaque)
        } else {
            let f = theme.btn_fill.with_alpha(140);
            canvas.rounded_rect(srect, 7.0, f);
            canvas.outline(srect, 7.0, 1.0, theme.card_border);
            f.blend_over(bg_opaque)
        };
        let fg = if is_active {
            safe_ink(theme.palette.text_primary, seg_bg, &theme.palette)
        } else {
            safe_ink(theme.palette.text_secondary, seg_bg, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [sx + 3.0, sy + 2.0, (sw - 6.0).max(0.0), seg_h - 4.0],
            10.5,
            if is_active { Face::Bold } else { Face::Regular },
            fg,
            TextAlign::Center,
            label,
        );
    }

    let tag_lbl = format!("OSD: {}", osd_level_desc(active_level));
    canvas.tag_element(
        "osd:cycle",
        ElementRole::Button,
        &tag_lbl,
        rect,
        focused,
        true,
        Some(safe_ink(
            theme.palette.text_primary,
            bg_opaque,
            &theme.palette,
        )),
        Some(bg_opaque),
    );
}

/// Renders the 5 square Phosphor icon+label Live Pipeline tiles (`stream:video`, `stream:audio`,
/// `stream:microphone`, `stream:webcam`, `stream:gamepad`) glowing emerald when active.
fn draw_pipeline_tiles(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let ctx = conditional_context(state);
    let tiles = [
        (
            "stream:video",
            "Video",
            icons::ui::MONITOR,
            stream_enabled(state, "video_enabled", true, &ctx),
        ),
        (
            "stream:audio",
            "Audio",
            icons::ui::SPEAKER,
            stream_enabled(state, "audio_enabled", true, &ctx),
        ),
        (
            "stream:microphone",
            "Mic",
            icons::ui::MIC,
            stream_enabled(state, "microphone_enabled", false, &ctx),
        ),
        (
            "stream:webcam",
            "Cam",
            icons::ui::CAMERA,
            stream_enabled(state, "webcam_enabled", false, &ctx),
        ),
        (
            "stream:gamepad",
            "Pad",
            icons::ui::GAMEPAD,
            stream_enabled(state, "gamepad_enabled", true, &ctx),
        ),
    ];

    let gap = 5.0;
    let tile_w = ((rect[2] - gap * 4.0) / 5.0).floor();
    for (idx, (id, label, icon_glyph, active)) in tiles.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tile_w + gap);
        let tw = if idx == 4 {
            (rect[0] + rect[2] - tx).max(tile_w)
        } else {
            tile_w
        };
        let trect = [tx, rect[1], tw, rect[3]];
        let focused = focused_id == Some(*id);

        if canvas.is_gpu() {
            if focused {
                canvas.focus_glow(trect, 8.0, 8.0, theme.cyan().with_alpha(150));
            } else if *active {
                canvas.focus_glow(trect, 8.0, 5.0, theme.emerald().with_alpha(72));
            }
        }

        let fill_opaque = if *active {
            let top = theme.emerald().with_alpha(if theme.dark { 52 } else { 38 });
            let bot = theme.cyan().with_alpha(if theme.dark { 30 } else { 22 });
            canvas.grad_v(trect, 8.0, top, bot);
            top.lerp(bot, 0.5).blend_over(parent_bg)
        } else {
            canvas.rounded_rect(trect, 8.0, theme.btn_fill);
            theme.btn_fill.blend_over(parent_bg)
        };

        let border = if focused {
            theme.cyan()
        } else if *active {
            theme.emerald().with_alpha(160)
        } else {
            theme.card_border
        };
        canvas.outline(trect, 8.0, if focused { 2.0 } else { 1.0 }, border);

        let icon_h = (rect[3] * 0.48).clamp(16.0, 24.0);
        let icon_y = rect[1] + 5.0;
        let icon_col = if *active {
            safe_ink(theme.emerald(), fill_opaque, &theme.palette)
        } else {
            safe_ink(theme.palette.text_muted, fill_opaque, &theme.palette)
        };
        canvas.icon(
            [tx, icon_y, tw, icon_h],
            (icon_h * 0.78).clamp(13.0, 18.0),
            icon_glyph,
            icon_col,
        );

        let lbl_y = icon_y + icon_h + 1.0;
        let lbl_h = (rect[1] + rect[3] - lbl_y - 3.0).max(10.0);
        let lbl_col = if *active || focused {
            safe_ink(theme.palette.text_primary, fill_opaque, &theme.palette)
        } else {
            safe_ink(theme.palette.text_muted, fill_opaque, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [tx + 2.0, lbl_y, (tw - 4.0).max(0.0), lbl_h],
            10.0,
            if *active { Face::Bold } else { Face::Regular },
            lbl_col,
            TextAlign::Center,
            label,
        );

        canvas.tag_element(
            id,
            ElementRole::Toggle,
            label,
            trect,
            focused,
            true,
            Some(lbl_col),
            Some(fill_opaque),
        );
    }
}

/// Renders the sleek Audio & MPRIS Deck card inside the Left Quick Session Rail (volume slider
/// with glowing pink thumb, gradient `NP` badge, track info, Phosphor transport icons, and
/// progress bar).
fn draw_audio_mpris_card(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    rect: [f32; 4],
    show_progress: bool,
) {
    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 8.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);

    ui_kit::section_kicker(
        canvas,
        [x, y, w, 14.0],
        "AUDIO & MPRIS DECK",
        Some(("85%", theme.palette.text_muted)),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    y += 18.0;

    // Volume row: speaker icon + glowing pink-thumb `ui_kit::slider_bar`.
    let vol_h = 20.0;
    canvas.rounded_rect([x, y, 22.0, vol_h], 6.0, theme.btn_fill);
    canvas.icon(
        [x, y, 22.0, vol_h],
        13.0,
        icons::ui::SPEAKER,
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    ui_kit::slider_bar(
        canvas,
        [x + 28.0, y + 1.0, (w - 30.0).max(20.0), vol_h - 2.0],
        0.85,
        theme.magenta(),
        theme.pink_hi,
        theme.palette.surface_3,
        Color::WHITE,
        false,
    );
    y += vol_h + 7.0;

    // MPRIS track card: gradient `NP` album art + track metadata + prev/pause/next icon buttons.
    let np_sz = 36.0;
    let np_rect = [x, y, np_sz, np_sz];
    canvas.grad_h(np_rect, 8.0, theme.magenta(), theme.violet);
    let np_bg = theme.magenta().lerp(theme.violet, 0.5);
    draw_fitted_face(
        canvas,
        np_rect,
        12.0,
        Face::Bold,
        safe_ink(Color::WHITE, np_bg, &theme.palette),
        TextAlign::Center,
        "NP",
    );

    let ctrl_sz = 24.0;
    let ctrl_gap = 4.0;
    let ctrls_w = ctrl_sz * 3.0 + ctrl_gap * 2.0;
    let ctrls_x = x + w - ctrls_w;
    let ctrls_y = y + (np_sz - ctrl_sz) * 0.5;
    for (idx, (glyph, active)) in [
        (icons::ui::SKIP_BACK, false),
        (icons::ui::PAUSE, true),
        (icons::ui::SKIP_FWD, false),
    ]
    .iter()
    .enumerate()
    {
        let bx = ctrls_x + (idx as f32) * (ctrl_sz + ctrl_gap);
        let brect = [bx, ctrls_y, ctrl_sz, ctrl_sz];
        let bfill = if *active {
            theme.magenta().with_alpha(48)
        } else {
            theme.btn_fill
        };
        let bbg = bfill.blend_over(card_bg);
        canvas.rounded_rect(brect, 6.0, bfill);
        canvas.outline(
            brect,
            6.0,
            1.0,
            if *active {
                theme.magenta()
            } else {
                theme.card_border
            },
        );
        canvas.icon(
            brect,
            12.0,
            glyph,
            if *active {
                safe_ink(theme.pink_hi, bbg, &theme.palette)
            } else {
                safe_ink(theme.palette.text_primary, bbg, &theme.palette)
            },
        );
    }

    let meta_x = x + np_sz + 8.0;
    let meta_w = (ctrls_x - meta_x - 6.0).max(0.0);
    draw_fitted_face(
        canvas,
        [meta_x, y + 2.0, meta_w, 16.0],
        11.0,
        Face::Bold,
        safe_ink(theme.palette.text_primary, card_bg, &theme.palette),
        TextAlign::Left,
        "Neon Velocity (OST)",
    );
    draw_fitted_face(
        canvas,
        [meta_x, y + 19.0, meta_w, 14.0],
        9.5,
        Face::Mono,
        safe_ink(theme.palette.text_muted, card_bg, &theme.palette),
        TextAlign::Left,
        "MPRIS · 01:42 / 03:28",
    );
    y += np_sz + 6.0;

    // Optional progress bar with glowing pink thumb.
    if show_progress && y + 14.0 <= rect[1] + rect[3] - 4.0 {
        ui_kit::slider_bar(
            canvas,
            [x, y, w, 14.0],
            0.49,
            theme.magenta(),
            theme.violet,
            theme.palette.surface_3,
            Color::WHITE,
            false,
        );
    }
}

/// Renders the visual Streaming Transport indicator row (`WebRTC | WebSockets` pill) inside the
/// Video tab's `TRANSPORT & CODEC PIPELINE` card.
fn draw_transport_indicator_row(
    canvas: &mut Canvas,
    transport: TransportKind,
    theme: &PulseTheme,
    card_bg: Color,
    rect: [f32; 4],
) {
    let seg_w = 152.0_f32.min(rect[2] * 0.48);
    let label_w = (rect[2] - seg_w - 8.0).max(0.0);
    draw_fitted_face(
        canvas,
        [rect[0] + 2.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
        11.0,
        Face::Bold,
        safe_ink(theme.palette.text_primary, card_bg, &theme.palette),
        TextAlign::Left,
        "Streaming Transport",
    );

    let pill_rect = [rect[0] + rect[2] - seg_w, rect[1], seg_w, rect[3]];
    let pill_bg = theme.recess_fill.blend_over(card_bg);
    canvas.rounded_rect(pill_rect, 7.0, theme.recess_fill);
    canvas.outline(pill_rect, 7.0, 1.0, theme.card_border);

    let half_w = ((seg_w - 6.0) * 0.5).floor();
    let is_rtc = transport == TransportKind::WebRtc;
    for (idx, (lbl, active)) in [("WebRTC", is_rtc), ("WebSockets", !is_rtc)]
        .iter()
        .enumerate()
    {
        let sx = pill_rect[0] + 2.0 + (idx as f32) * (half_w + 2.0);
        let sw = if idx == 1 {
            (pill_rect[0] + pill_rect[2] - 2.0 - sx).max(half_w)
        } else {
            half_w
        };
        let srect = [sx, pill_rect[1] + 2.0, sw, (pill_rect[3] - 4.0).max(12.0)];
        let sbg = if *active {
            canvas.grad_h(srect, 5.0, theme.magenta(), theme.violet);
            theme.magenta().lerp(theme.violet, 0.5)
        } else {
            pill_bg
        };
        let fg = if *active {
            safe_ink(Color::WHITE, sbg, &theme.palette)
        } else {
            safe_ink(theme.palette.text_secondary, sbg, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [
                sx + 2.0,
                srect[1] + 1.0,
                (sw - 4.0).max(0.0),
                srect[3] - 2.0,
            ],
            9.5,
            if *active { Face::Bold } else { Face::Regular },
            fg,
            TextAlign::Center,
            lbl,
        );
    }
}

/// Renders the file-driven 1-Click Activity Profiles pill row (`preset:*`).
fn draw_presets_row(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
    font_size: f32,
) {
    let max_fit = (((rect[2] + GAP) / (TOUCH_MIN_PX + GAP)).floor() as usize).clamp(1, 4);
    let count = state.presets.presets.len().min(max_fit);
    if count == 0 {
        return;
    }
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, preset) in state.presets.presets.iter().take(count).enumerate() {
        let id = format!("preset:{}", preset.id);
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        let pw = if idx + 1 == count {
            (rect[0] + rect[2] - px).max(item_w)
        } else {
            item_w
        };
        let chip_font = if pw < 92.0 { 9.5 } else { font_size.min(10.5) };
        draw_pill_button(
            canvas,
            theme,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            &preset.label,
            PillStyle {
                role: ElementRole::Chip,
                focused: focused_id == Some(id.as_str()),
                active: state.active_preset_id.as_deref() == Some(preset.id.as_str()),
                danger: false,
                emerald: false,
                icon: None,
                font_size: chip_font,
            },
        );
    }
}

/// Renders the policy-gated Live Shell Switcher strip (`shell:*`) ONLY when `can_switch()`.
fn draw_shell_switcher_row(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
    font_size: f32,
) {
    if !state.shell_policy.can_switch() {
        return;
    }
    let policy = state.shell_policy.normalized();
    let count = policy.allowed.len();
    if count == 0 {
        return;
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
        draw_pill_button(
            canvas,
            theme,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            shell_display_name(shell),
            PillStyle {
                role: ElementRole::Chip,
                focused: focused_id == Some(id.as_str()),
                active: state.active_shell == shell,
                danger: false,
                emerald: false,
                icon: None,
                font_size: font_size.min(10.5),
            },
        );
    }
}

/// Renders up to 4 Viewer Grants P1-P4 rows with glowing emerald `grant_input:*` and
/// `grant_pad:*` toggles.
#[expect(
    clippy::too_many_arguments,
    reason = "grants list renderer binds canvas, state, theme, backing bg, rect, vertical bound, focus, and font size"
)]
fn draw_viewer_grants_p1_p4(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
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
        let row_slot = (idx as u8) + 1;
        let in_id = format!("grant_input:{}", entry.client_id);
        let pad_id = format!("grant_pad:{}", entry.client_id);
        let in_lbl = format!(
            "P{row_slot} {} IN:{}",
            entry.label,
            if entry.has_input { "ON" } else { "OFF" }
        );
        let pad_lbl = match (entry.has_pad, entry.pad_slot) {
            (true, Some(slot)) => format!("P{row_slot} PAD:P{slot}"),
            (true, None) => format!("P{row_slot} PAD:ON"),
            (false, _) => format!("P{row_slot} PAD:OFF"),
        };

        draw_pill_button(
            canvas,
            theme,
            parent_bg,
            [rect[0], y, col_w, rect[3]],
            &in_id,
            &in_lbl,
            PillStyle {
                role: ElementRole::Toggle,
                focused: focused_id == Some(in_id.as_str()),
                active: entry.has_input,
                danger: false,
                emerald: true,
                icon: None,
                font_size: font_size.min(10.5),
            },
        );
        draw_pill_button(
            canvas,
            theme,
            parent_bg,
            [rect[0] + col_w + GAP, y, rect[2] - col_w - GAP, rect[3]],
            &pad_id,
            &pad_lbl,
            PillStyle {
                role: ElementRole::Toggle,
                focused: focused_id == Some(pad_id.as_str()),
                active: entry.has_pad,
                danger: false,
                emerald: true,
                icon: None,
                font_size: font_size.min(10.5),
            },
        );
        y += rect[3] + GAP;
    }
    y
}

/// Renders a vertical stack of filtered `CONTROL_CATALOG` rows inside `rect`.
#[expect(
    clippy::too_many_arguments,
    reason = "control list helper binds canvas, state, metrics, theme, translator, context, controls, bounds, and focus"
)]
fn draw_control_list(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &PulseTheme,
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
    let slider_h = if metrics.touch {
        row_h
    } else {
        (row_h + 10.0).min(44.0)
    };
    let gap = 5.0;

    for spec in controls {
        let rh = match spec.widget {
            ControlWidgetKind::Slider { .. } => slider_h,
            _ => row_h,
        };
        if y + rh > max_y + 0.5 {
            break;
        }
        draw_control_row(
            canvas,
            state,
            theme,
            parent_bg,
            translator,
            ctx,
            spec,
            [rect[0], y, rect[2], rh],
            focused_id,
            font_size,
        );
        y += rh + gap;
    }
}

/// Renders one rich PS5-styled `CONTROL_CATALOG` row using real `ui_kit::toggle_switch` for
/// booleans, glowing `ui_kit::slider_bar` with cyan `Face::MonoBold` readout for sliders, and
/// sleek dark pill dropdowns/readouts for selects and actions.
#[expect(
    clippy::too_many_arguments,
    reason = "control row renderer binds canvas, state, theme, translator, context, spec, rect, and focus"
)]
fn draw_control_row(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    parent_bg: Color,
    translator: &Translator,
    ctx: &ConditionalContext,
    spec: &ControlSpec,
    rect: [f32; 4],
    focused_id: Option<&str>,
    font_size: f32,
) {
    let id = format!("control:{}", spec.id);
    let focused = focused_id == Some(id.as_str());
    let base_bg = theme.btn_fill.blend_over(parent_bg);
    let fill = if focused {
        theme.palette.accent_soft.blend_over(base_bg)
    } else {
        base_bg
    };

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 8.0, 8.0, theme.cyan().with_alpha(145));
    }
    canvas.rounded_rect(rect, 8.0, fill);
    canvas.outline(
        rect,
        8.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else {
            theme.card_border
        },
    );

    let label = strip_template_suffix(translator.tl(spec.label_key));
    let fg = safe_ink(theme.palette.text_primary, fill, &theme.palette);
    let val_ink = safe_ink(theme.cyan(), fill, &theme.palette);

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let is_on = resolve_control_bool(state, spec, ctx);
            let sw_w = 40.0;
            let sw_h = 22.0_f32.min(rect[3] - 8.0).max(16.0);
            let sw_x = rect[0] + rect[2] - sw_w - 10.0;
            let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;
            let label_w = (sw_x - rect[0] - 18.0).max(32.0);
            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
                font_size,
                Face::Regular,
                fg,
                TextAlign::Left,
                &label,
            );
            ui_kit::toggle_switch(
                canvas,
                [sw_x, sw_y, sw_w, sw_h],
                is_on,
                theme.magenta(),
                theme.violet,
                theme.recess_fill,
                focused,
            );
        }
        ControlWidgetKind::Slider { .. } => {
            let val_str = resolve_control_value(state, spec, ctx);
            let frac = resolve_control_fraction(state, spec, ctx).unwrap_or(0.5);
            let top_h = (rect[3] * 0.46).clamp(14.0, 20.0);
            let val_w = if rect[2] >= 320.0 { 94.0 } else { 68.0 };
            let label_w = (rect[2] - val_w - 22.0).max(32.0);

            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 3.0, label_w, top_h],
                font_size.min(10.5),
                Face::Regular,
                fg,
                TextAlign::Left,
                &label,
            );
            draw_fitted_face(
                canvas,
                [
                    rect[0] + rect[2] - val_w - 10.0,
                    rect[1] + 3.0,
                    val_w,
                    top_h,
                ],
                font_size.min(10.5),
                Face::MonoBold,
                val_ink,
                TextAlign::Right,
                &val_str,
            );

            let bar_y = rect[1] + top_h + 3.0;
            let bar_h = (rect[1] + rect[3] - bar_y - 3.0).clamp(12.0, 18.0);
            ui_kit::slider_bar(
                canvas,
                [rect[0] + 10.0, bar_y, (rect[2] - 20.0).max(24.0), bar_h],
                frac,
                theme.magenta(),
                theme.pink_hi,
                theme.palette.surface_3,
                Color::WHITE,
                focused,
            );
        }
        ControlWidgetKind::Select { .. } => {
            let val_str = resolve_control_value(state, spec, ctx);
            let pill_w = if rect[2] >= 360.0 { 132.0 } else { 88.0 };
            let pill_h = (rect[3] - 8.0).clamp(20.0, 28.0);
            let pill_x = rect[0] + rect[2] - pill_w - 8.0;
            let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
            let label_w = (pill_x - rect[0] - 16.0).max(32.0);

            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
                font_size,
                Face::Regular,
                fg,
                TextAlign::Left,
                &label,
            );
            let pill_bg = theme.recess_fill.blend_over(fill);
            canvas.rounded_rect([pill_x, pill_y, pill_w, pill_h], 6.0, theme.recess_fill);
            canvas.outline(
                [pill_x, pill_y, pill_w, pill_h],
                6.0,
                1.0,
                theme.card_border,
            );
            draw_fitted_face(
                canvas,
                [
                    pill_x + 8.0,
                    pill_y + 2.0,
                    (pill_w - 26.0).max(0.0),
                    pill_h - 4.0,
                ],
                10.0,
                Face::MonoBold,
                safe_ink(theme.palette.text_primary, pill_bg, &theme.palette),
                TextAlign::Left,
                &val_str,
            );
            canvas.icon(
                [pill_x + pill_w - 18.0, pill_y, 14.0, pill_h],
                11.0,
                icons::ui::CHEVRON_DOWN,
                safe_ink(theme.palette.text_secondary, pill_bg, &theme.palette),
            );
        }
        ControlWidgetKind::Action | ControlWidgetKind::Readout | ControlWidgetKind::TextInput => {
            let val_str = resolve_control_value(state, spec, ctx);
            let val_w = if rect[2] >= 340.0 { 88.0 } else { 62.0 };
            let label_w = (rect[2] - val_w - 22.0).max(32.0);
            draw_fitted_face(
                canvas,
                [rect[0] + 10.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
                font_size,
                Face::Regular,
                fg,
                TextAlign::Left,
                &label,
            );
            draw_fitted_face(
                canvas,
                [
                    rect[0] + rect[2] - val_w - 10.0,
                    rect[1] + 2.0,
                    val_w,
                    rect[3] - 4.0,
                ],
                font_size.min(10.5),
                Face::MonoBold,
                val_ink,
                TextAlign::Right,
                &val_str,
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
        Some(fg),
        Some(fill),
    );
}

/// Draws the framed FPS `area_sparkline` card inside the Telemetry tab.
fn draw_spark_box(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    card_bg: Color,
    rect: [f32; 4],
) {
    draw_section_card(canvas, theme, rect);

    let title = format!(
        "FPS {:.0}  ·  RTT {:.1} ms",
        live_fps(state),
        live_rtt(state)
    );
    draw_fitted_face(
        canvas,
        [rect[0] + 8.0, rect[1] + 5.0, rect[2] - 16.0, 14.0],
        10.0,
        Face::MonoBold,
        safe_ink(theme.cyan(), card_bg, &theme.palette),
        TextAlign::Left,
        &title,
    );
    let chart_rect = [
        rect[0] + 8.0,
        rect[1] + 22.0,
        (rect[2] - 16.0).max(0.0),
        (rect[3] - 28.0).max(0.0),
    ];
    if chart_rect[2] > 8.0 && chart_rect[3] > 6.0 {
        canvas.rounded_rect(chart_rect, 5.0, theme.recess_fill);
        let inner = [
            chart_rect[0] + 3.0,
            chart_rect[1] + 3.0,
            (chart_rect[2] - 6.0).max(2.0),
            (chart_rect[3] - 6.0).max(2.0),
        ];
        let series = state.telemetry.fps_series();
        let max_val = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
        if series.is_empty() {
            canvas.area_sparkline(
                inner,
                &[live_fps(state).max(1.0)],
                max_val,
                theme.cyan(),
                theme.cyan().with_alpha(96),
            );
        } else {
            let start = series.len().saturating_sub(60);
            canvas.area_sparkline(
                inner,
                &series[start..],
                max_val,
                theme.cyan(),
                theme.cyan().with_alpha(96),
            );
        }
    }

    canvas.tag_element(
        "pulse_fps_sparkline",
        ElementRole::Chart,
        "Pulse FPS Sparkline",
        rect,
        false,
        false,
        Some(safe_ink(theme.cyan(), card_bg, &theme.palette)),
        Some(card_bg),
    );
}

/// Draws emerald/cyan/violet horizontal GPU, CPU, and MEM utilization bars inside `rect`.
fn draw_resource_bars(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    backing_bg: Color,
    rect: [f32; 4],
    gpu: f32,
    cpu: f32,
    mem: f32,
) {
    if rect[2] < 48.0 || rect[3] < 24.0 {
        return;
    }
    let rows = [
        ("GPU", gpu, theme.emerald(), theme.cyan()),
        ("CPU", cpu, theme.cyan(), theme.violet),
        ("MEM", mem, theme.violet, theme.magenta()),
    ];
    let row_gap = 4.0;
    let row_h = ((rect[3] - row_gap * 2.0) / 3.0).floor().max(8.0);
    let lbl_w = 28.0_f32.min(rect[2] * 0.25);
    let pct_w = 34.0_f32.min(rect[2] * 0.28);
    let bar_w = (rect[2] - lbl_w - pct_w - 8.0).max(12.0);
    let font_sz = (row_h - 1.0).clamp(8.5, 10.0);

    for (idx, (name, pct, col_l, col_r)) in rows.iter().enumerate() {
        let ry = rect[1] + (idx as f32) * (row_h + row_gap);
        if ry + row_h > rect[1] + rect[3] + 0.5 {
            break;
        }
        draw_fitted_face(
            canvas,
            [rect[0], ry, lbl_w, row_h],
            font_sz,
            Face::MonoBold,
            safe_ink(theme.palette.text_secondary, backing_bg, &theme.palette),
            TextAlign::Left,
            name,
        );
        let bx = rect[0] + lbl_w + 4.0;
        let bh = (row_h - 4.0).clamp(5.0, 8.0);
        let by = ry + (row_h - bh) * 0.5;
        canvas.rounded_rect([bx, by, bar_w, bh], bh * 0.5, theme.palette.surface_3);
        let frac = pct.clamp(0.0, 100.0) / 100.0;
        canvas.grad_h(
            [bx, by, (bar_w * frac).max(4.0), bh],
            bh * 0.5,
            *col_l,
            *col_r,
        );

        let pct_str = format!("{pct:.0}%");
        draw_fitted_face(
            canvas,
            [bx + bar_w + 4.0, ry, pct_w, row_h],
            font_sz,
            Face::MonoBold,
            safe_ink(theme.palette.text_primary, backing_bg, &theme.palette),
            TextAlign::Right,
            &pct_str,
        );
    }
}

/// Draws a single compact telemetry metric tile inside the Telemetry tab.
fn draw_telemetry_tile(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    bg_opaque: Color,
    rect: [f32; 4],
    tile: &TelemetryTile,
) {
    canvas.rounded_rect(rect, 7.0, theme.btn_fill);
    let border = if tile.warn {
        theme.palette.warning
    } else {
        theme.card_border
    };
    canvas.outline(rect, 7.0, 1.0, border);

    let key_label = short_tile_label(tile.key);
    let val_label = if tile.unit.is_empty() {
        tile.value.clone()
    } else {
        format!("{} {}", tile.value, tile.unit)
    };
    let val_color = if tile.warn {
        safe_ink(theme.palette.warning, bg_opaque, &theme.palette)
    } else {
        safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette)
    };

    let pad = 5.0;
    let half_h = ((rect[3] - pad * 2.0) * 0.5).floor().max(8.0);
    draw_fitted_face(
        canvas,
        [rect[0] + pad, rect[1] + pad, rect[2] - pad * 2.0, half_h],
        8.5,
        Face::MonoBold,
        safe_ink(theme.palette.text_muted, bg_opaque, &theme.palette),
        TextAlign::Left,
        key_label,
    );
    draw_fitted_face(
        canvas,
        [
            rect[0] + pad,
            rect[1] + pad + half_h,
            rect[2] - pad * 2.0,
            half_h,
        ],
        10.5,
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

/// Renders one horizontal row of [`QuickItem`] buttons evenly distributed across `rect`.
fn draw_quick_item_row(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[QuickItem],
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
        draw_pill_button(
            canvas,
            theme,
            parent_bg,
            [bx, rect[1], bw, rect[3]],
            item.id,
            &item.label,
            PillStyle {
                role: item.role,
                focused: focused_id == Some(item.id),
                active: item.active,
                danger: item.danger,
                emerald: false,
                icon: item.icon,
                font_size,
            },
        );
    }
}

/// Draws a kinetic PULSE rounded pill button with optional Phosphor icon, active magenta-violet
/// or emerald gradient tint, GPU cyan focus halo, and guaranteed WCAG-safe ink.
fn draw_pill_button(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    style: PillStyle,
) {
    let radius = 8.0;
    let base = theme.btn_fill.blend_over(parent_bg);

    if canvas.is_gpu() {
        if style.focused {
            canvas.focus_glow(rect, radius, 8.0, theme.cyan().with_alpha(150));
        } else if style.active && style.danger {
            canvas.focus_glow(rect, radius, 6.0, theme.palette.danger.with_alpha(105));
        } else if style.active {
            let glow_col = if style.emerald {
                theme.emerald()
            } else {
                theme.magenta()
            };
            canvas.focus_glow(rect, radius, 5.0, glow_col.with_alpha(84));
        }
    }

    let fill_opaque = if style.danger && style.active {
        let f = theme.palette.danger.with_alpha(68);
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(base)
    } else if style.active && style.emerald {
        let f = theme.emerald().with_alpha(if theme.dark { 58 } else { 42 });
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(base)
    } else if style.active {
        let l = theme.magenta().with_alpha(if theme.dark { 70 } else { 48 });
        let r = theme.violet.with_alpha(if theme.dark { 80 } else { 54 });
        canvas.grad_h(rect, radius, l, r);
        l.lerp(r, 0.5).blend_over(base)
    } else if style.focused {
        let f = theme.palette.surface_3;
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(parent_bg)
    } else {
        canvas.rounded_rect(rect, radius, theme.btn_fill);
        base
    };

    let border = if style.focused {
        theme.cyan()
    } else if style.danger && style.active {
        theme.palette.danger
    } else if style.danger {
        theme.palette.danger.with_alpha(120)
    } else if style.active && style.emerald {
        theme.emerald().with_alpha(170)
    } else if style.active {
        theme.magenta()
    } else {
        theme.card_border
    };
    canvas.outline(
        rect,
        radius,
        if style.focused || style.active {
            1.5
        } else {
            1.0
        },
        border,
    );

    let preferred_fg = if style.danger && !style.active {
        theme.palette.danger
    } else if style.active && style.emerald {
        theme.emerald()
    } else {
        theme.palette.text_primary
    };
    let fg = safe_ink(preferred_fg, fill_opaque, &theme.palette);

    let show_icon = style.icon.filter(|_| rect[2] >= 62.0);
    let text_rect = if let Some(glyph) = show_icon {
        let icon_sz = (rect[3] * 0.42).clamp(11.0, 15.0);
        let ix = rect[0] + 7.0;
        let iw = icon_sz + 2.0;
        canvas.icon([ix, rect[1], iw, rect[3]], icon_sz, glyph, fg);
        [
            ix + iw + 3.0,
            rect[1] + 2.0,
            (rect[2] - (iw + 16.0)).max(0.0),
            (rect[3] - 4.0).max(0.0),
        ]
    } else {
        [
            rect[0] + 5.0,
            rect[1] + 2.0,
            (rect[2] - 10.0).max(0.0),
            (rect[3] - 4.0).max(0.0),
        ]
    };

    draw_fitted_face(
        canvas,
        text_rect,
        style.font_size,
        if style.active {
            Face::Bold
        } else {
            Face::Regular
        },
        fg,
        if show_icon.is_some() {
            TextAlign::Left
        } else {
            TextAlign::Center
        },
        label,
    );

    canvas.tag_element(
        id,
        style.role,
        label,
        rect,
        style.focused,
        true,
        Some(fg),
        Some(fill_opaque),
    );
}

/// Builds the Capture & Display Mode buttons (`recording:toggle`, `mode:windowed`,
/// `mode:fullscreen`, and capability-gated `mode:seamless`).
fn build_capture_mode_items(state: &UiState, terse: bool) -> Vec<QuickItem> {
    let mut items = Vec::with_capacity(4);
    if state.snapshot.capabilities.supports_recording {
        items.push(QuickItem {
            id: "recording:toggle",
            label: if state.recording.active {
                "REC*".to_owned()
            } else if terse {
                "REC".to_owned()
            } else {
                "REC Clip".to_owned()
            },
            role: ElementRole::Toggle,
            active: state.recording.active,
            danger: true,
            icon: if terse { None } else { Some(icons::ui::RECORD) },
        });
    }
    items.push(QuickItem {
        id: "mode:windowed",
        label: if terse { "Win" } else { "Windowed" }.to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        icon: None,
    });
    items.push(QuickItem {
        id: "mode:fullscreen",
        label: if terse { "Full" } else { "Fullscr" }.to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Fullscreen,
        danger: false,
        icon: None,
    });
    if state.snapshot.capabilities.supports_seamless {
        items.push(QuickItem {
            id: "mode:seamless",
            label: if terse { "Seam" } else { "Seamless" }.to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
            icon: None,
        });
    }
    items
}

/// Builds the Quick Tools buttons (`modal:pair`, `modal:files`, capability-gated `hub:open`, and
/// `disconnect`).
fn build_quick_tools_items(state: &UiState, terse: bool) -> Vec<QuickItem> {
    let mut items = Vec::with_capacity(4);
    items.push(QuickItem {
        id: "modal:pair",
        label: if terse { "Pair" } else { "QR Pair" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
        icon: if terse { None } else { Some(icons::ui::QR) },
    });
    items.push(QuickItem {
        id: "modal:files",
        label: "Files".to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: false,
        icon: if terse { None } else { Some(icons::ui::FOLDER) },
    });
    if state.snapshot.capabilities.supports_sealskin_hub {
        items.push(QuickItem {
            id: "hub:open",
            label: "Hub".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            icon: if terse { None } else { Some(icons::ui::GRID) },
        });
    }
    items.push(QuickItem {
        id: "disconnect",
        label: if terse { "Disc" } else { "Disconn" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: true,
        icon: if terse { None } else { Some(icons::ui::POWER) },
    });
    items
}

/// Fits and draws antialiased TrueType text in `face` strictly inside `rect` so `TextClipped`
/// lints stay at zero across every viewport.
fn draw_fitted_face(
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
    let max_w = (rect[2] - 0.5).max(0.0);
    let fitted = canvas.fit_text_face(face, font_size, line, max_w);
    if !fitted.is_empty() {
        let _ = canvas.text_clipped_face(rect, font_size, face, color, align, &fitted);
    }
}

/// Returns `preferred` when it clears WCAG UI contrast (`>= 3.5`) over `bg`, otherwise falls back
/// to the highest-contrast text ink.
fn safe_ink(preferred: Color, bg: Color, palette: &ShellPalette) -> Color {
    if preferred.contrast_ratio(bg) >= 3.5 {
        preferred
    } else if palette.text_primary.contrast_ratio(bg) >= 4.5 {
        palette.text_primary
    } else if Color::WHITE.contrast_ratio(bg) >= Color::BLACK.contrast_ratio(bg) {
        Color::WHITE
    } else {
        Color::BLACK
    }
}

/// Reads whether a named media stream toggle is enabled in `state.settings`.
fn stream_enabled(state: &UiState, key: &str, default_on: bool, ctx: &ConditionalContext) -> bool {
    state
        .settings
        .resolve(key, ctx)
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

/// Resolves the boolean state of a toggle [`ControlSpec`].
fn resolve_control_bool(state: &UiState, spec: &ControlSpec, ctx: &ConditionalContext) -> bool {
    if let Some(key) = spec.setting_key {
        return state
            .settings
            .resolve(key, ctx)
            .value
            .as_bool()
            .unwrap_or(false);
    }
    match spec.id {
        "video.stream_toggle" => stream_enabled(state, "video_enabled", true, ctx),
        "audio.stream_toggle" => stream_enabled(state, "audio_enabled", true, ctx),
        "display.seamless_mode" => state.snapshot.display_mode == DisplayMode::Seamless,
        "input.gaming_mode" => state.snapshot.input_ownership == InputOwnership::GamingLock,
        _ => false,
    }
}

/// Resolves the normalized `[0.0, 1.0]` slider fraction for a slider [`ControlSpec`].
fn resolve_control_fraction(
    state: &UiState,
    spec: &ControlSpec,
    ctx: &ConditionalContext,
) -> Option<f32> {
    let ControlWidgetKind::Slider { min, max, .. } = spec.widget else {
        return None;
    };
    let span = max - min;
    if span <= f64::EPSILON {
        return Some(0.5);
    }
    let mut val = if let Some(key) = spec.setting_key {
        state
            .settings
            .resolve(key, ctx)
            .value
            .as_f64()
            .unwrap_or(min + span * 0.45)
    } else if spec.id == "audio.volume" {
        85.0
    } else {
        min + span * 0.45
    };
    if spec.id == "audio.bitrate" && val > 1024.0 {
        val /= 1000.0;
    }
    Some(((val - min) / span).clamp(0.0, 1.0) as f32)
}

/// Formats the active value readout for a control row inside PULSE.
fn resolve_control_value(state: &UiState, spec: &ControlSpec, ctx: &ConditionalContext) -> String {
    if let Some(key) = spec.setting_key {
        let resolved = state.settings.resolve(key, ctx);
        return match &resolved.value {
            Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
            Value::Number(num) => {
                let raw = num.as_f64().unwrap_or(0.0);
                if spec.id == "video.bitrate" && raw >= 1000.0 {
                    return format!("{:.1} Mbps", raw / 1000.0);
                }
                if spec.id == "audio.bitrate" && raw > 1024.0 {
                    return format!("{} kbps", (raw / 1000.0).round() as u32);
                }
                let unit = match spec.widget {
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
        "audio.volume" => "85%".to_owned(),
        "telemetry.theme" => if state.theme_dark { "Dark" } else { "Light" }.to_owned(),
        "telemetry.translucency" => format!("{}%", state.translucency),
        "telemetry.perf_osd" => osd_level_short(state.perf_osd).to_owned(),
        "telemetry.shell_switch" => shell_display_name(state.active_shell).to_owned(),
        "telemetry.fps" => format!("{:.0}", live_fps(state)),
        "telemetry.latency" => format!("{:.1} ms", live_rtt(state)),
        "telemetry.bandwidth" => format!("{:.1} Mbps", live_mbps(state)),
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

/// Returns the display badge label for the active streaming transport.
const fn transport_label(transport: TransportKind) -> &'static str {
    match transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WEBRTC",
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

/// Returns a descriptive status tag for a [`PerfOsdLevel`].
const fn osd_level_desc(level: PerfOsdLevel) -> &'static str {
    match level {
        PerfOsdLevel::Off => "Off (Zero)",
        PerfOsdLevel::CompactFps => "Badge",
        PerfOsdLevel::TelemetryBar => "Strip",
        PerfOsdLevel::FullGraph => "Scope",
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

    #[test]
    fn dual_wing_desktop_leaves_clear_center_aperture() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 0;
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, Some("osd:cycle"));
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        // Center point (640, 360) must be completely unobstructed between the two floating wings.
        assert!(
            tree.hit_test_any(640.0, 360.0).is_none(),
            "center aperture should remain clear"
        );
    }
}
