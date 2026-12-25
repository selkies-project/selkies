/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VECTOR-01 shell (Proposal 03): Broadcast Telemetry & Power Debugger.
//!
//! Renders an anodized-carbon technical instrument HUD using 45-degree chamfered surfaces and
//! phosphor telemetry accents:
//! - **Idle (`!state.dashboard_open`)**: a single compact micro-telemetry ticker (`micro_ticker`)
//!   inside the top safe area displaying transport, FPS, RTT, bitrate, and recording tally.
//! - **Open (`state.dashboard_open`)**: a responsive perimeter instrument deck that pairs a
//!   5-tab filterable Knob Matrix (`Video`, `Display`, `Audio`, `Tools`, `Stats`) with live
//!   precedence badges (`LOCK`, `EXPL`, `COND`, `SRVR`) alongside a 5-stage pipeline latency
//!   waterfall, FPS sparkline, and dynamic 12-tile WebSockets or 16-tile WebRTC telemetry grid.
//!   Narrow viewports (`safe_w < 820`) collapse into a single-column tabbed instrument deck
//!   while keeping every interactive target inside the safe area and at least 48x48 px on touch.

use serde_json::Value;

use crate::contract::{DisplayMode, InputOwnership, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{
    ControlCategory, ControlSpec, ControlWidgetKind, TransportSupport, filter_controls,
};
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

/// Width breakpoint separating the dual-pane instrument HUD from the single-column mobile deck.
const WIDE_BREAKPOINT: f32 = 820.0;

/// Five primary tab titles in canonical index order (`0..5`).
const TAB_TITLES: [&str; 5] = ["Video", "Display", "Audio", "Tools", "Stats"];

/// Abbreviated tab titles used on compact portrait widths.
const TAB_SHORT: [&str; 5] = ["Vid", "Dsp", "Aud", "Tls", "Sts"];

/// Renders one complete VECTOR-01 frame onto `canvas` for `state`, `metrics`, and `focused_id`.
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
        UiShellId::Vector01,
        mode,
        translucency_tier(state.translucency),
    );
    let safe = metrics.safe_rect();
    if safe[2] < 48.0 || safe[3] < 48.0 {
        return;
    }

    if !state.dashboard_open {
        draw_idle_ticker(canvas, state, metrics, &palette, safe, focused_id);
        return;
    }

    if safe[2] >= WIDE_BREAKPOINT {
        draw_wide_hud(canvas, state, metrics, &palette, safe, focused_id);
    } else {
        draw_narrow_deck(canvas, state, metrics, &palette, safe, focused_id);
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

/// Renders the minimized top-center micro-telemetry ticker when the dashboard is closed.
fn draw_idle_ticker(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let h = if metrics.touch { TOUCH_MIN_PX } else { 28.0 };
    let max_w = (safe[2] - 12.0).max(TOUCH_MIN_PX);
    let w = max_w.min(if metrics.touch { 360.0 } else { 420.0 });
    let x = safe[0] + (safe[2] - w) * 0.5;
    let y = safe[1] + 6.0;
    let rect = [x, y, w, h.min((safe[3] - 12.0).max(0.0))];
    if rect[3] < 20.0 {
        return;
    }

    canvas.begin_region(RegionKind::IdleIndicator, "Vector-01 Micro Ticker", rect);

    let bg_opaque = palette.surface_1.blend_over(palette.bg_canvas);
    let focused = focused_id == Some("micro_ticker");
    if focused {
        canvas.glow_rect(rect, 4.0, palette.focus_halo);
    }
    canvas.chamfer_rect(rect, 6.0, palette.surface_1);
    let border_col = if focused {
        palette.focus_halo
    } else {
        palette.border_strong
    };
    canvas.outline(rect, 3.0, if focused { 2.0 } else { 1.0 }, border_col);

    // Left phosphor telemetry accent strip.
    let strip_col = if state.recording.active {
        palette.danger
    } else {
        palette.accent
    };
    canvas.fill_rect(
        [rect[0] + 4.0, rect[1] + 5.0, 3.0, rect[3] - 10.0],
        strip_col,
    );

    let summary = format_ticker_summary(state);
    let text_rect = [rect[0] + 12.0, rect[1] + 2.0, rect[2] - 20.0, rect[3] - 4.0];
    let font_size = if metrics.touch { 13.0 } else { 11.0 };
    draw_fitted_text(
        canvas,
        text_rect,
        font_size,
        palette.text_primary,
        TextAlign::Center,
        &summary,
    );

    canvas.tag_element(
        "micro_ticker",
        ElementRole::Beacon,
        &summary,
        rect,
        focused,
        true,
        Some(palette.text_primary),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the wide dual-pane perimeter instrument HUD (`safe_w >= 820`).
fn draw_wide_hud(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pad = 10.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);
    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };
    let row_h = if metrics.touch { TOUCH_MIN_PX } else { 34.0 };

    let top_h = btn_h + 12.0;
    let dock_h = btn_h + 12.0;
    let body_y = inner_y + top_h + GAP;
    let body_h = (inner_h - top_h - dock_h - GAP * 2.0).max(0.0);
    let dock_y = body_y + body_h + GAP;

    // 1. Top Command Ribbon (Chrome).
    let top_rect = [inner_x, inner_y, inner_w, top_h];
    draw_wide_top_ribbon(canvas, state, metrics, palette, top_rect, btn_h, focused_id);

    // 2. Dual Body Panes (Left Knob Matrix + Right Telemetry Panel).
    if body_h >= row_h * 2.0 + GAP * 2.0 {
        let pane_gap = 10.0;
        let left_w = ((inner_w - pane_gap) * 0.58).floor();
        let right_w = (inner_w - pane_gap - left_w).max(0.0);
        let left_rect = [inner_x, body_y, left_w, body_h];
        let right_rect = [inner_x + left_w + pane_gap, body_y, right_w, body_h];

        draw_knob_matrix_pane(
            canvas, state, metrics, palette, left_rect, btn_h, row_h, true, focused_id,
        );
        draw_telemetry_pane(canvas, state, palette, right_rect);
    }

    // 3. Bottom Utility Dock (Chrome).
    let dock_rect = [inner_x, dock_y, inner_w, dock_h];
    draw_wide_bottom_dock(
        canvas, state, metrics, palette, dock_rect, btn_h, focused_id,
    );
}

/// Renders the wide top bar with live pipeline status and action buttons.
fn draw_wide_top_ribbon(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Top Ribbon", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.chamfer_rect(rect, 7.0, palette.surface_1);
    canvas.outline(rect, 3.0, 1.0, palette.border_strong);

    let inner_x = rect[0] + 8.0;
    let inner_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let inner_w = (rect[2] - 16.0).max(0.0);

    // Build action list for the top ribbon.
    let mut actions: Vec<(&str, String, bool, bool)> = Vec::with_capacity(6);
    actions.push(("modal:palette", "CMD ^P".to_owned(), false, false));
    actions.push(("modal:diagnostics", "DIAG".to_owned(), false, false));
    if state.snapshot.capabilities.supports_recording {
        let rec_lbl = if state.recording.active {
            format!("REC {}s", state.recording.elapsed_secs)
        } else {
            "REC".to_owned()
        };
        actions.push(("recording:toggle", rec_lbl, state.recording.active, true));
    }
    actions.push((
        "theme:toggle",
        if state.theme_dark {
            "DARK".to_owned()
        } else {
            "LITE".to_owned()
        },
        false,
        false,
    ));
    actions.push((
        "translucency:cycle",
        format!("GLS {}%", state.translucency),
        false,
        false,
    ));
    actions.push(("close_dashboard", "CLOSE".to_owned(), false, false));

    let btn_count = actions.len();
    let total_gap = GAP * (btn_count.saturating_sub(1) as f32);
    let status_reserve = if inner_w >= 960.0 { 300.0 } else { 220.0 };
    let btns_w =
        (inner_w - status_reserve - 10.0).max((btn_count as f32) * TOUCH_MIN_PX + total_gap);
    let btns_w = btns_w.min(inner_w);
    let actual_status_w = (inner_w - btns_w - 10.0).max(0.0);

    // Left pipeline status readout (non-interactive).
    if actual_status_w >= 80.0 {
        let status_rect = [inner_x, inner_y, actual_status_w, btn_h];
        canvas.fill_rect(
            [status_rect[0], status_rect[1] + 4.0, 3.0, btn_h - 8.0],
            palette.accent,
        );
        let status_text = format_pipeline_header(state);
        draw_fitted_text(
            canvas,
            [
                status_rect[0] + 8.0,
                status_rect[1] + 2.0,
                status_rect[2] - 10.0,
                status_rect[3] - 4.0,
            ],
            if metrics.touch { 12.0 } else { 11.0 },
            palette.text_primary,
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
            Some(palette.text_primary),
            Some(s1),
        );
    }

    // Right aligned uniform action buttons.
    let btn_start_x = inner_x + inner_w - btns_w;
    let btn_w = ((btns_w - total_gap) / (btn_count as f32)).floor();
    for (idx, (id, label, active, danger)) in actions.iter().enumerate() {
        let bx = btn_start_x + (idx as f32) * (btn_w + GAP);
        let b_rect = [bx, inner_y, btn_w, btn_h];
        let role = if *id == "recording:toggle" {
            ElementRole::Toggle
        } else {
            ElementRole::Button
        };
        draw_action_button(
            canvas,
            palette,
            s1,
            b_rect,
            id,
            label,
            role,
            focused_id == Some(*id),
            *active,
            *danger,
            if metrics.touch { 12.0 } else { 11.0 },
        );
    }

    canvas.end_region();
}

/// Renders the bottom utility dock on wide viewports (display modes, shell switcher, hub, disconnect).
fn draw_wide_bottom_dock(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Utility Dock", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.chamfer_rect(rect, 7.0, palette.surface_1);
    canvas.outline(rect, 3.0, 1.0, palette.border_subtle);

    let inner_x = rect[0] + 8.0;
    let inner_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let inner_w = (rect[2] - 16.0).max(0.0);

    let mut items: Vec<(String, String, ElementRole, bool, bool)> = Vec::new();
    items.push((
        "mode:windowed".to_owned(),
        "WIN".to_owned(),
        ElementRole::Chip,
        state.snapshot.display_mode == DisplayMode::Windowed,
        false,
    ));
    items.push((
        "mode:fullscreen".to_owned(),
        "FULL".to_owned(),
        ElementRole::Chip,
        state.snapshot.display_mode == DisplayMode::Fullscreen,
        false,
    ));
    if state.snapshot.capabilities.supports_seamless {
        items.push((
            "mode:seamless".to_owned(),
            "SEAM".to_owned(),
            ElementRole::Chip,
            state.snapshot.display_mode == DisplayMode::Seamless,
            false,
        ));
    }

    if state.shell_policy.can_switch() {
        let policy = state.shell_policy.normalized();
        for shell in policy.allowed {
            items.push((
                format!("shell:{}", shell.as_str()),
                shell_short_label(shell).to_owned(),
                ElementRole::Chip,
                state.active_shell == shell,
                false,
            ));
        }
    }

    if state.snapshot.capabilities.supports_sealskin_hub {
        items.push((
            "hub:open".to_owned(),
            "HUB".to_owned(),
            ElementRole::Button,
            false,
            false,
        ));
    }
    items.push((
        "disconnect".to_owned(),
        "DISC".to_owned(),
        ElementRole::Button,
        false,
        true,
    ));

    let count = items.len();
    if count > 0 {
        let total_gap = GAP * (count.saturating_sub(1) as f32);
        let item_w = ((inner_w - total_gap) / (count as f32)).floor();
        let font_size = if metrics.touch { 12.0 } else { 11.0 };
        for (idx, (id, label, role, active, danger)) in items.iter().enumerate() {
            let x = inner_x + (idx as f32) * (item_w + GAP);
            let b_rect = [x, inner_y, item_w, btn_h];
            draw_action_button(
                canvas,
                palette,
                s1,
                b_rect,
                id,
                label,
                *role,
                focused_id == Some(id.as_str()),
                *active,
                *danger,
                font_size,
            );
        }
    }

    canvas.end_region();
}

/// Renders the single-column tabbed instrument deck on narrow/mobile viewports (`safe_w < 820`).
fn draw_narrow_deck(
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
    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };
    let row_h = if metrics.touch { TOUCH_MIN_PX } else { 34.0 };
    let font_size = if metrics.touch { 11.0 } else { 10.0 };

    let s1 = palette.surface_1.blend_over(palette.bg_canvas);

    // 1. Top Command Bar (Chrome).
    let top_rect = [inner_x, inner_y, inner_w, btn_h];
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Compact Bar", top_rect);
    let mut top_actions: Vec<(&str, String, ElementRole, bool, bool)> = Vec::new();
    top_actions.push((
        "modal:palette",
        "CMD".to_owned(),
        ElementRole::Button,
        false,
        false,
    ));
    top_actions.push((
        "modal:diagnostics",
        "DIAG".to_owned(),
        ElementRole::Button,
        false,
        false,
    ));
    if state.snapshot.capabilities.supports_recording {
        top_actions.push((
            "recording:toggle",
            if state.recording.active {
                "REC*".to_owned()
            } else {
                "REC".to_owned()
            },
            ElementRole::Toggle,
            state.recording.active,
            true,
        ));
    }
    top_actions.push((
        "theme:toggle",
        if state.theme_dark {
            "DARK".to_owned()
        } else {
            "LITE".to_owned()
        },
        ElementRole::Button,
        false,
        false,
    ));
    if inner_w >= 540.0 {
        top_actions.push((
            "translucency:cycle",
            format!("GLS {}%", state.translucency),
            ElementRole::Button,
            false,
            false,
        ));
    }
    top_actions.push((
        "close_dashboard",
        "CLOSE".to_owned(),
        ElementRole::Button,
        false,
        false,
    ));

    draw_uniform_button_row(
        canvas,
        palette,
        s1,
        top_rect,
        &top_actions,
        focused_id,
        font_size,
    );
    canvas.end_region();

    // 2. Bottom Utility Bar (Chrome) anchored at bottom of safe area.
    let bottom_y = inner_y + inner_h - btn_h;
    let body_y = inner_y + btn_h + GAP;
    let body_h = (bottom_y - body_y - GAP).max(0.0);

    // 3. Center Tabbed Body (Content).
    if body_h >= btn_h + 12.0 {
        let body_rect = [inner_x, body_y, inner_w, body_h];
        draw_knob_matrix_pane(
            canvas, state, metrics, palette, body_rect, btn_h, row_h, false, focused_id,
        );
    }

    // 4. Render Bottom Utility Bar.
    let bottom_rect = [inner_x, bottom_y, inner_w, btn_h];
    canvas.begin_region(RegionKind::Chrome, "Vector-01 Compact Dock", bottom_rect);
    let mut dock_actions: Vec<(&str, String, ElementRole, bool, bool)> = Vec::new();
    dock_actions.push((
        "mode:windowed",
        "WIN".to_owned(),
        ElementRole::Chip,
        state.snapshot.display_mode == DisplayMode::Windowed,
        false,
    ));
    dock_actions.push((
        "mode:fullscreen",
        "FULL".to_owned(),
        ElementRole::Chip,
        state.snapshot.display_mode == DisplayMode::Fullscreen,
        false,
    ));
    if state.snapshot.capabilities.supports_seamless {
        dock_actions.push((
            "mode:seamless",
            "SEAM".to_owned(),
            ElementRole::Chip,
            state.snapshot.display_mode == DisplayMode::Seamless,
            false,
        ));
    }
    if state.snapshot.capabilities.supports_sealskin_hub {
        dock_actions.push((
            "hub:open",
            "HUB".to_owned(),
            ElementRole::Button,
            false,
            false,
        ));
    }
    dock_actions.push((
        "disconnect",
        "DISC".to_owned(),
        ElementRole::Button,
        false,
        true,
    ));
    draw_uniform_button_row(
        canvas,
        palette,
        s1,
        bottom_rect,
        &dock_actions,
        focused_id,
        font_size,
    );
    canvas.end_region();
}

/// Renders the primary 5-tab Knob Matrix pane (shared between wide left pane and narrow body).
#[expect(
    clippy::too_many_arguments,
    reason = "pane renderer takes canvas, state, metrics, palette, geometry, and focus context"
)]
fn draw_knob_matrix_pane(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    rect: [f32; 4],
    btn_h: f32,
    row_h: f32,
    is_wide: bool,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Content, "Vector-01 Knob Matrix", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.chamfer_rect(rect, 8.0, palette.surface_1);
    canvas.outline(rect, 4.0, 1.0, palette.border_subtle);

    let pad = 8.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;
    let font_size = if metrics.touch { 11.5 } else { 11.0 };

    if y + btn_h > max_y || w < 48.0 {
        canvas.end_region();
        return;
    }

    // Tab strip (`tab:0`..`tab:4`).
    let active_tab = state.active_tab % TAB_TITLES.len();
    let labels = if w < 420.0 { TAB_SHORT } else { TAB_TITLES };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
    let tab_w = ((w - GAP * 4.0) / 5.0).floor();
    for idx in 0..5 {
        let tx = x + (idx as f32) * (tab_w + GAP);
        let t_rect = [tx, y, tab_w, btn_h];
        draw_action_button(
            canvas,
            palette,
            s1,
            t_rect,
            tab_ids[idx],
            labels[idx],
            ElementRole::Tab,
            focused_id == Some(tab_ids[idx]),
            active_tab == idx,
            false,
            font_size,
        );
    }
    y += btn_h + GAP;

    let translator = state.translator();
    let ctx = conditional_context(state);

    match active_tab {
        0 => {
            // Video tab: Presets selector + (on narrow) Shell Switcher + Video Knob Matrix.
            y = draw_presets_row(
                canvas,
                state,
                palette,
                s1,
                [x, y, w, btn_h],
                max_y,
                focused_id,
                font_size,
            );
            if !is_wide && state.shell_policy.can_switch() {
                y = draw_shell_switcher_row(
                    canvas,
                    state,
                    palette,
                    s1,
                    [x, y, w, btn_h],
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
            // Display tab: Display Knob Matrix controls.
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
            // Audio tab: 5 Stream Toggles + Audio/Media Knob Matrix controls.
            if y + btn_h <= max_y {
                let streams = [
                    (
                        "stream:video",
                        "VID".to_owned(),
                        ElementRole::Toggle,
                        true,
                        false,
                    ),
                    (
                        "stream:audio",
                        "AUD".to_owned(),
                        ElementRole::Toggle,
                        true,
                        false,
                    ),
                    (
                        "stream:microphone",
                        "MIC".to_owned(),
                        ElementRole::Toggle,
                        false,
                        false,
                    ),
                    (
                        "stream:webcam",
                        "CAM".to_owned(),
                        ElementRole::Toggle,
                        false,
                        false,
                    ),
                    (
                        "stream:gamepad",
                        "PAD".to_owned(),
                        ElementRole::Toggle,
                        false,
                        false,
                    ),
                ];
                draw_uniform_button_row(
                    canvas,
                    palette,
                    s1,
                    [x, y, w, btn_h],
                    &streams,
                    focused_id,
                    font_size,
                );
                y += btn_h + GAP;
            }
            let mut controls = filter_controls(
                Some(ControlCategory::Audio),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            let media = filter_controls(
                Some(ControlCategory::Media),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            controls.extend(media);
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
            // Tools tab: Quick modals + (on narrow) Shell Switcher + Viewer Grants + Input/Workspace controls.
            if y + btn_h <= max_y {
                let modals = [
                    (
                        "modal:files",
                        "FILES".to_owned(),
                        ElementRole::Button,
                        false,
                        false,
                    ),
                    (
                        "modal:apps",
                        "APPS".to_owned(),
                        ElementRole::Button,
                        false,
                        false,
                    ),
                    (
                        "modal:pair",
                        "PAIR".to_owned(),
                        ElementRole::Button,
                        false,
                        false,
                    ),
                    (
                        "modal:presets",
                        "PRSTS".to_owned(),
                        ElementRole::Button,
                        false,
                        false,
                    ),
                ];
                draw_uniform_button_row(
                    canvas,
                    palette,
                    s1,
                    [x, y, w, btn_h],
                    &modals,
                    focused_id,
                    font_size,
                );
                y += btn_h + GAP;
            }
            if !is_wide && state.shell_policy.can_switch() {
                y = draw_shell_switcher_row(
                    canvas,
                    state,
                    palette,
                    s1,
                    [x, y, w, btn_h],
                    max_y,
                    focused_id,
                    font_size,
                );
            }
            y = draw_viewer_grant_rows(
                canvas,
                state,
                palette,
                s1,
                [x, y, w, btn_h],
                max_y,
                focused_id,
                font_size,
            );
            let mut controls = filter_controls(
                Some(ControlCategory::Input),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            );
            controls.extend(filter_controls(
                Some(ControlCategory::Workspace),
                &state.palette_query,
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            ));
            controls.extend(filter_controls(
                Some(ControlCategory::Files),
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
            // Stats tab: on narrow viewports render full waterfall + sparkline + tiles here;
            // on wide viewports render Telemetry controls alongside the dedicated Right Telemetry pane.
            if !is_wide {
                draw_embedded_telemetry(
                    canvas,
                    state,
                    palette,
                    s1,
                    [x, y, w, (max_y - y).max(0.0)],
                );
            } else {
                let controls = filter_controls(
                    Some(ControlCategory::Telemetry),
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
        }
    }

    canvas.end_region();
}

/// Renders the dedicated right-hand Telemetry Pane on wide viewports.
fn draw_telemetry_pane(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Content, "Vector-01 Telemetry", rect);
    let s1 = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.chamfer_rect(rect, 8.0, palette.surface_1);
    canvas.outline(rect, 4.0, 1.0, palette.border_subtle);

    let pad = 10.0;
    let inner = [
        rect[0] + pad,
        rect[1] + pad,
        (rect[2] - pad * 2.0).max(0.0),
        (rect[3] - pad * 2.0).max(0.0),
    ];
    draw_embedded_telemetry(canvas, state, palette, s1, inner);
    canvas.end_region();
}

/// Renders the 5-stage pipeline latency waterfall, FPS sparkline, and dynamic transport tiles.
fn draw_embedded_telemetry(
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
    let max_y = rect[1] + rect[3];

    // Compact horizontal split for very short landscape heights (e.g. MobileLandscape 390px).
    if rect[3] < 210.0 && rect[2] >= 360.0 {
        let half_gap = 8.0;
        let left_w = ((rect[2] - half_gap) * 0.48).floor();
        let right_w = (rect[2] - half_gap - left_w).max(0.0);
        draw_pipeline_waterfall(
            canvas,
            state,
            palette,
            s2,
            [rect[0], rect[1], left_w, rect[3]],
        );
        draw_sparkline_and_tiles(
            canvas,
            state,
            palette,
            parent_bg,
            s2,
            [rect[0] + left_w + half_gap, rect[1], right_w, rect[3]],
        );
        return;
    }

    let mut y = rect[1];
    let header_h = 18.0;
    if y + header_h <= max_y {
        let header = format!(
            "TELEMETRY // {}  {:.0} FPS  {:.1} ms",
            transport_tag(state.snapshot.transport),
            live_fps(state),
            live_rtt(state),
        );
        draw_fitted_text(
            canvas,
            [rect[0], y, rect[2], header_h],
            11.0,
            palette.accent,
            TextAlign::Left,
            &header,
        );
        y += header_h + 6.0;
    }

    // 1. 5-Stage Pipeline Latency Waterfall.
    let wf_h = (max_y - y).min(118.0);
    if wf_h >= 70.0 {
        draw_pipeline_waterfall(canvas, state, palette, s2, [rect[0], y, rect[2], wf_h]);
        y += wf_h + 8.0;
    }

    // 2. FPS Sparkline + Dynamic Transport Tile Grid.
    let rem_h = (max_y - y).max(0.0);
    if rem_h >= 44.0 {
        draw_sparkline_and_tiles(
            canvas,
            state,
            palette,
            parent_bg,
            s2,
            [rect[0], y, rect[2], rem_h],
        );
    }
}

/// Draws the 5-stage pipeline latency waterfall (`Cap`, `Enc`, `Wire`, `Dec`, `Pres`).
fn draw_pipeline_waterfall(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    s2_opaque: Color,
    rect: [f32; 4],
) {
    canvas.chamfer_rect(rect, 5.0, palette.surface_2);
    canvas.outline(rect, 3.0, 1.0, palette.border_subtle);

    let pad = 6.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let inner_h = (rect[3] - pad * 2.0).max(0.0);
    if w < 60.0 || inner_h < 30.0 {
        return;
    }

    let stages = state.telemetry.pipeline_waterfall();
    let total_ms: f32 = stages.iter().map(|s| s.duration_ms.max(0.0)).sum();
    let max_stage = stages
        .iter()
        .map(|s| s.duration_ms.max(0.0))
        .fold(1.0_f32, f32::max);
    let bar_colors = [
        palette.accent,
        palette.success,
        palette.warning,
        palette.focus_halo,
        palette.danger,
    ];

    let row_gap = 3.0;
    let title_h = if inner_h >= 96.0 { 14.0 } else { 0.0 };
    if title_h > 0.0 {
        let title = format!("PIPELINE WATERFALL ({total_ms:.1} ms)");
        draw_fitted_text(
            canvas,
            [x, y, w, title_h],
            10.0,
            palette.text_secondary,
            TextAlign::Left,
            &title,
        );
        y += title_h + 4.0;
    }

    let avail_h = (rect[1] + rect[3] - pad - y).max(0.0);
    let row_h = ((avail_h - row_gap * 4.0) / 5.0).floor().max(10.0);
    let label_w = 42.0_f32.min(w * 0.25);
    let val_w = 48.0_f32.min(w * 0.25);
    let bar_w = (w - label_w - val_w - 8.0).max(16.0);
    let short_names = ["Cap", "Enc", "Wire", "Dec", "Pres"];

    for (idx, stage) in stages.iter().enumerate() {
        let ry = y + (idx as f32) * (row_h + row_gap);
        if ry + row_h > rect[1] + rect[3] - pad + 0.5 {
            break;
        }
        let font_sz = (row_h - 2.0).clamp(8.0, 10.0);
        draw_fitted_text(
            canvas,
            [x, ry, label_w, row_h],
            font_sz,
            palette.text_secondary,
            TextAlign::Left,
            short_names[idx],
        );

        let track_x = x + label_w + 4.0;
        let track_h = (row_h - 4.0).clamp(4.0, 10.0);
        let track_y = ry + (row_h - track_h) * 0.5;
        canvas.fill_rect([track_x, track_y, bar_w, track_h], palette.surface_3);
        let frac = (stage.duration_ms.max(0.0) / max_stage).clamp(0.04, 1.0);
        canvas.fill_rect(
            [track_x, track_y, (bar_w * frac).max(3.0), track_h],
            bar_colors[idx],
        );

        let val_str = format!("{:.1}ms", stage.duration_ms);
        draw_fitted_text(
            canvas,
            [track_x + bar_w + 4.0, ry, val_w, row_h],
            font_sz,
            palette.text_primary,
            TextAlign::Right,
            &val_str,
        );
    }

    canvas.tag_element(
        "v01_pipeline_waterfall",
        ElementRole::Chart,
        "Pipeline Latency Waterfall",
        rect,
        false,
        false,
        Some(palette.text_primary),
        Some(s2_opaque),
    );
}

/// Draws the FPS sparkline and transport-specific 12 WS / 16 WebRTC telemetry tile grid.
fn draw_sparkline_and_tiles(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    s2_opaque: Color,
    rect: [f32; 4],
) {
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];

    // FPS Sparkline box.
    let spark_box_h = if rect[3] >= 220.0 {
        72.0
    } else if rect[3] >= 120.0 {
        50.0
    } else {
        rect[3].min(48.0)
    };
    if y + spark_box_h <= max_y {
        let spark_box = [rect[0], y, rect[2], spark_box_h];
        canvas.chamfer_rect(spark_box, 5.0, palette.surface_2);
        canvas.outline(spark_box, 3.0, 1.0, palette.border_subtle);

        let fps_label = format!("FPS HISTORY ({:.0} fps)", live_fps(state));
        draw_fitted_text(
            canvas,
            [
                spark_box[0] + 6.0,
                spark_box[1] + 4.0,
                spark_box[2] - 12.0,
                13.0,
            ],
            10.0,
            palette.text_secondary,
            TextAlign::Left,
            &fps_label,
        );

        let series = state.telemetry.fps_series();
        let chart_rect = [
            spark_box[0] + 6.0,
            spark_box[1] + 19.0,
            (spark_box[2] - 12.0).max(0.0),
            (spark_box[3] - 25.0).max(0.0),
        ];
        if chart_rect[2] > 8.0 && chart_rect[3] > 8.0 {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
            if series.is_empty() {
                let fallback = [live_fps(state).max(1.0)];
                canvas.sparkline(chart_rect, &fallback, max_fps, palette.accent);
            } else {
                let tail_start = series.len().saturating_sub(60);
                canvas.sparkline(chart_rect, &series[tail_start..], max_fps, palette.accent);
            }
        }
        canvas.tag_element(
            "v01_fps_sparkline",
            ElementRole::Chart,
            "FPS Sparkline",
            spark_box,
            false,
            false,
            Some(palette.accent),
            Some(s2_opaque),
        );
        y += spark_box_h + 6.0;
    }

    // Dynamic 12 WS / 16 WebRTC telemetry tiles.
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let rem_h = (max_y - y).max(0.0);
    if rem_h < 34.0 {
        return;
    }
    let cols: usize = if rect[2] >= 440.0 {
        4
    } else if rect[2] >= 260.0 {
        3
    } else {
        2
    };
    let tile_gap = 5.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    let tile_h = if rem_h >= 190.0 { 40.0 } else { 32.0 };
    let s3_opaque = palette.surface_3.blend_over(parent_bg);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = rect[0] + (col as f32) * (tile_w + tile_gap);
        let ty = y + (row as f32) * (tile_h + tile_gap);
        if ty + tile_h > max_y + 0.5 {
            break;
        }
        draw_telemetry_tile(canvas, palette, s3_opaque, [tx, ty, tile_w, tile_h], tile);
    }
}

/// Draws a single compact telemetry metric tile.
fn draw_telemetry_tile(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    bg_opaque: Color,
    rect: [f32; 4],
    tile: &TelemetryTile,
) {
    canvas.chamfer_rect(rect, 4.0, palette.surface_3);
    let border = if tile.warn {
        palette.warning
    } else {
        palette.border_subtle
    };
    canvas.outline(rect, 2.0, 1.0, border);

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
        9.0,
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

/// Renders the file-driven quality presets selector row when vertical space allows.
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
    if state.presets.presets.is_empty() || rect[1] + rect[3] > max_y {
        return rect[1];
    }
    let max_fit = (((rect[2] + GAP) / (TOUCH_MIN_PX + GAP)).floor() as usize).clamp(1, 4);
    let count = state.presets.presets.len().min(max_fit);
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32)).floor();
    for (idx, preset) in state.presets.presets.iter().take(count).enumerate() {
        let id = format!("preset:{}", preset.id);
        let active = state.active_preset_id.as_deref() == Some(preset.id.as_str());
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        draw_action_button(
            canvas,
            palette,
            parent_bg,
            [px, rect[1], item_w, rect[3]],
            &id,
            &preset.label,
            ElementRole::Chip,
            focused_id == Some(id.as_str()),
            active,
            false,
            font_size,
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders the live Rust shell switcher row (called only when `state.shell_policy.can_switch()`).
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
    if !state.shell_policy.can_switch() || rect[1] + rect[3] > max_y {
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
        draw_action_button(
            canvas,
            palette,
            parent_bg,
            [px, rect[1], item_w, rect[3]],
            &id,
            shell_short_label(shell),
            ElementRole::Chip,
            focused_id == Some(id.as_str()),
            state.active_shell == shell,
            false,
            font_size,
        );
    }
    rect[1] + rect[3] + GAP
}

/// Renders viewer input/gamepad grant toggle rows when viewers are present.
#[expect(
    clippy::too_many_arguments,
    reason = "row helper takes canvas, state, palette, backing bg, rect, vertical bound, focus, and font size"
)]
fn draw_viewer_grant_rows(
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
    for entry in state.viewer_grants.iter().take(4) {
        if y + rect[3] > max_y {
            break;
        }
        let in_id = format!("grant_input:{}", entry.client_id);
        let pad_id = format!("grant_pad:{}", entry.client_id);
        let in_lbl = format!(
            "{} IN:{}",
            entry.label,
            if entry.has_input { "ON" } else { "OFF" }
        );
        let pad_lbl = match entry.pad_slot {
            Some(slot) if entry.has_pad => format!("{} P{slot}", entry.label),
            _ => format!(
                "{} PAD:{}",
                entry.label,
                if entry.has_pad { "ON" } else { "OFF" }
            ),
        };
        draw_action_button(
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
        draw_action_button(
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

/// Renders filtered `CONTROL_CATALOG` rows with precedence badges and transport parity tags.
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

        let (badge, badge_color, val_str) = resolve_control_display(state, spec, ctx);
        let locked = badge == "LOCK";
        let bg_fill = if focused {
            palette.accent_soft.blend_over(palette.surface_2)
        } else {
            palette.surface_2
        };
        let bg_opaque = bg_fill.blend_over(s2);

        if focused {
            canvas.glow_rect(row_rect, 4.0, palette.focus_halo);
        }
        canvas.chamfer_rect(row_rect, 5.0, bg_fill);
        let border = if focused {
            palette.focus_halo
        } else if locked {
            palette.warning
        } else {
            palette.border_subtle
        };
        canvas.outline(row_rect, 3.0, if focused { 2.0 } else { 1.0 }, border);

        // Left precedence accent bar.
        canvas.fill_rect(
            [row_rect[0] + 3.0, row_rect[1] + 5.0, 3.0, row_h - 10.0],
            badge_color,
        );

        let label = strip_template_suffix(translator.tl(spec.label_key));
        let parity = match spec.transport {
            TransportSupport::WebSocketsOnly => "WS",
            TransportSupport::WebRtcOnly => "WR",
            TransportSupport::Both => transport_tag(state.snapshot.transport),
        };

        // Reserve right side for [value] [parity] [badge].
        let badge_w = 38.0;
        let parity_w = 24.0;
        let val_w = if row_rect[2] >= 360.0 { 72.0 } else { 52.0 };
        let right_total = badge_w + parity_w + val_w + 16.0;
        let label_w = (row_rect[2] - right_total - 14.0).max(40.0);

        draw_fitted_text(
            canvas,
            [row_rect[0] + 10.0, row_rect[1] + 2.0, label_w, row_h - 4.0],
            font_size,
            palette.text_primary,
            TextAlign::Left,
            &label,
        );

        let val_x = row_rect[0] + row_rect[2] - right_total;
        draw_fitted_text(
            canvas,
            [val_x, row_rect[1] + 2.0, val_w, row_h - 4.0],
            font_size,
            palette.accent,
            TextAlign::Right,
            &val_str,
        );

        let parity_x = val_x + val_w + 4.0;
        draw_fitted_text(
            canvas,
            [parity_x, row_rect[1] + 2.0, parity_w, row_h - 4.0],
            9.5,
            palette.text_muted,
            TextAlign::Center,
            parity,
        );

        let badge_x = parity_x + parity_w + 4.0;
        let badge_rect = [badge_x, row_rect[1] + (row_h - 18.0) * 0.5, badge_w, 18.0];
        canvas.fill_rect(badge_rect, palette.surface_3);
        draw_fitted_text(
            canvas,
            [
                badge_rect[0] + 2.0,
                badge_rect[1] + 1.0,
                badge_rect[2] - 4.0,
                badge_rect[3] - 2.0,
            ],
            9.0,
            badge_color,
            TextAlign::Center,
            badge,
        );

        canvas.tag_element(
            &id,
            widget_role(spec.widget),
            &label,
            row_rect,
            focused,
            true,
            Some(palette.text_primary),
            Some(bg_opaque),
        );
        y += row_h + GAP;
    }
}

/// Draws a uniform single-row group of chamfered buttons inside `rect`.
fn draw_uniform_button_row(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[(&str, String, ElementRole, bool, bool)],
    focused_id: Option<&str>,
    font_size: f32,
) {
    let count = items.len();
    if count == 0 || rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let total_gap = GAP * (count.saturating_sub(1) as f32);
    let item_w = ((rect[2] - total_gap) / (count as f32)).floor();
    for (idx, (id, label, role, active, danger)) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + GAP);
        draw_action_button(
            canvas,
            palette,
            parent_bg,
            [x, rect[1], item_w, rect[3]],
            id,
            label,
            *role,
            focused_id == Some(*id),
            *active,
            *danger,
            font_size,
        );
    }
}

/// Draws one chamfered VECTOR-01 interactive button/chip/tab with WCAG-safe composited colors.
#[expect(
    clippy::too_many_arguments,
    reason = "button helper encapsulates style, role, focus, active, and danger state in one call"
)]
fn draw_action_button(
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
        canvas.glow_rect(rect, 4.0, palette.focus_halo);
    }
    canvas.chamfer_rect(rect, 5.0, fill);
    let border = if focused {
        palette.focus_halo
    } else if danger && active {
        palette.danger
    } else if active {
        palette.accent
    } else {
        palette.border_subtle
    };
    canvas.outline(rect, 3.0, if focused || active { 2.0 } else { 1.0 }, border);

    if active {
        let bar_col = if danger {
            palette.danger
        } else {
            palette.accent
        };
        canvas.fill_rect([rect[0] + 3.0, rect[1] + 5.0, 2.5, rect[3] - 10.0], bar_col);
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

/// Truncates `text` to guarantee zero horizontal or vertical clipping before calling
/// [`Canvas::text_clipped`].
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

/// Resolves a control's precedence badge (`LOCK`/`EXPL`/`COND`/`SRVR`), color, and formatted value.
fn resolve_control_display(
    state: &UiState,
    spec: &ControlSpec,
    ctx: &ConditionalContext,
) -> (&'static str, Color, String) {
    let mode = if state.theme_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    let palette = ShellPalette::for_shell(
        UiShellId::Vector01,
        mode,
        translucency_tier(state.translucency),
    );
    if let Some(key) = spec.setting_key {
        let resolved = state.settings.resolve(key, ctx);
        let (badge, color) = match resolved.precedence {
            SettingPrecedence::Locked => ("LOCK", palette.warning),
            SettingPrecedence::ExplicitClient => ("EXPL", palette.accent),
            SettingPrecedence::Conditional => ("COND", palette.success),
            SettingPrecedence::ServerOverride | SettingPrecedence::ServerDefault => {
                ("SRVR", palette.text_secondary)
            }
        };
        let val = format_setting_value(&resolved.value, spec.widget);
        return (badge, color, val);
    }

    let val = match spec.id {
        "telemetry.theme" => {
            if state.theme_dark {
                "DARK".to_owned()
            } else {
                "LITE".to_owned()
            }
        }
        "telemetry.translucency" => format!("{}%", state.translucency),
        "telemetry.perf_osd" => osd_level_short(state.perf_osd).to_owned(),
        "telemetry.shell_switch" => shell_short_label(state.active_shell).to_owned(),
        "telemetry.presets" => state
            .active_preset_id
            .as_deref()
            .unwrap_or("NONE")
            .to_owned(),
        "telemetry.fps" => format!("{:.0}", live_fps(state)),
        "telemetry.latency" => format!("{:.1}ms", live_rtt(state)),
        "telemetry.bandwidth" => format!("{:.1}M", live_mbps(state)),
        _ => match spec.widget {
            ControlWidgetKind::Toggle => "ON".to_owned(),
            ControlWidgetKind::Action => "RUN".to_owned(),
            _ => "--".to_owned(),
        },
    };
    ("SRVR", palette.text_secondary, val)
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
                format!("{num}{unit}")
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

/// Returns the compact input ownership badge string.
const fn ownership_tag(owner: InputOwnership) -> &'static str {
    match owner {
        InputOwnership::Hub => "HUB",
        InputOwnership::Streaming => "STRM",
        InputOwnership::GamingLock => "LOCK",
        InputOwnership::OsdCaptured => "OSD",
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

/// Formats the single-line idle micro-telemetry ticker string.
fn format_ticker_summary(state: &UiState) -> String {
    let rec = if state.recording.active { " | REC" } else { "" };
    format!(
        "V01 | {} | {:.0} FPS | {:.0}ms | {:.1}M{rec}",
        transport_tag(state.snapshot.transport),
        live_fps(state),
        live_rtt(state),
        live_mbps(state),
    )
}

/// Formats the wide top ribbon pipeline header readout.
fn format_pipeline_header(state: &UiState) -> String {
    let w = state.snapshot.telemetry.width;
    let h = state.snapshot.telemetry.height;
    let res = if w > 0 && h > 0 {
        format!("{w}x{h}")
    } else {
        "AUTO".to_owned()
    };
    format!(
        "V01 {} {res} [{}]",
        transport_tag(state.snapshot.transport),
        ownership_tag(state.snapshot.input_ownership),
    )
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
                value: serde_json::json!("x264enc"),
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
                fps: 58.0 + ((i % 4) as f32),
                rtt_ms: 11.0 + ((i % 3) as f32),
                video_bitrate_kbps: 8000,
                audio_bitrate_kbps: 128,
                capture_ms: 1.4,
                encode_ms: 3.1,
                wire_ms: 5.5,
                decode_ms: 2.0,
                present_ms: 1.2,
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
