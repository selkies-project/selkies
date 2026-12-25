/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 01 (`TACTILE`): touch-, tablet-, and handheld-first Selkies UI shell.
//!
//! TACTILE renders a warm obsidian / smoked-ceramic (dark) or porcelain (light) control surface
//! built around generous `>= 48x48` logical-pixel hit targets, safe-area inset compliance, and
//! clean 2D grid rows for 4-way gamepad navigation. When closed (`!state.dashboard_open`), TACTILE
//! shows a bottom-center safe-area Gesture Pill (`gesture_pill`) and an optional Touch Gamepad
//! overlay strip. When open, it adapts between a Bottom Thumb-Arc Sheet on narrow viewports
//! (`width < 760`) and a Floating Docked Command Sheet on wide viewports across five tabs
//! (`Stream`, `Display`, `Audio`, `Tools`, and `Stats`).

use serde_json::Value;

use crate::contract::{ConnectionStatus, DisplayMode, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::i18n::{Locale, Translator};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{TouchGamepadProfile, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};

/// Shared per-frame drawing context passed across TACTILE panel helpers.
struct DrawCtx<'a> {
    state: &'a UiState,
    palette: &'a ShellPalette,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
}
/// Minimum width and height in logical pixels for interactive controls in TACTILE.
const MIN_HIT_PX: f32 = 48.0;
/// Standard horizontal gutter between interactive siblings on the same row.
const GAP: f32 = 6.0;
/// Vertical row gutter sized so horizontal 4-way navigation stays locked to the current row.
const ROW_GAP: f32 = 10.0;
/// Inner padding between a sheet border and its content grid.
const SHEET_PAD: f32 = 10.0;

/// Draws one complete TACTILE shell frame onto `canvas`.
///
/// Renders either the minimized idle surface (bottom-center Gesture Pill and optional Touch
/// Gamepad overlay) or the open 5-tab command sheet strictly inside `metrics.safe_rect()`.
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
    let tier = translucency_tier(state.translucency);
    let palette = ShellPalette::for_shell(UiShellId::Tactile, mode, tier);
    let translator = state.translator();
    let safe = metrics.safe_rect();
    if safe[2] <= 0.0 || safe[3] <= 0.0 {
        return;
    }

    if !state.dashboard_open {
        draw_idle(canvas, state, metrics, &palette, safe, focused_id);
        return;
    }

    draw_dashboard(
        canvas,
        state,
        metrics,
        &palette,
        &translator,
        safe,
        focused_id,
    );
}

/// Draws the minimized idle overlay: bottom-center Gesture Pill and optional Touch Gamepad strip.
fn draw_idle(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let pill_h = if metrics.touch { MIN_HIT_PX } else { 36.0 };
    let pill_w =
        (if metrics.touch { 188.0_f32 } else { 176.0_f32 }).min((safe[2] - 16.0).max(MIN_HIT_PX));
    let pill_x = safe[0] + (safe[2] - pill_w) * 0.5;
    let pill_y = safe[1] + safe[3] - pill_h - 8.0;
    let pill_rect = [pill_x, pill_y, pill_w, pill_h];

    if state.touch_gamepad != TouchGamepadProfile::Off {
        draw_touch_gamepad_strip(canvas, state, metrics, palette, safe, pill_y, focused_id);
    }

    canvas.begin_region(RegionKind::IdleIndicator, "Gesture Pill", pill_rect);
    let focused = focused_id == Some("gesture_pill");
    let bg_solid = palette.surface_1.blend_over(palette.bg_canvas);
    let fg = best_ink(bg_solid, palette);

    if focused {
        canvas.glow_rect(pill_rect, pill_h * 0.5, palette.focus_halo);
    }
    canvas.rounded_rect(pill_rect, pill_h * 0.5, palette.surface_1);
    let border = if focused {
        palette.focus_halo
    } else {
        palette.border_strong
    };
    canvas.outline(
        pill_rect,
        pill_h * 0.5,
        if focused { 2.0 } else { 1.0 },
        border,
    );

    // Subtle tactile thumb-drag grip bar along top center of the pill.
    let grip_w = 28.0_f32.min(pill_w * 0.25);
    canvas.rounded_rect(
        [pill_x + (pill_w - grip_w) * 0.5, pill_y + 4.0, grip_w, 3.0],
        1.5,
        palette.border_strong,
    );

    // Connection status indicator dot.
    let dot_col = status_color(state.snapshot.status, palette);
    let dot_sz = 8.0;
    let dot_x = pill_x + 14.0;
    let dot_y = pill_y + (pill_h - dot_sz) * 0.5;
    canvas.rounded_rect([dot_x, dot_y, dot_sz, dot_sz], dot_sz * 0.5, dot_col);

    let label = idle_pill_label(state);
    let text_rect = [
        dot_x + dot_sz + 8.0,
        pill_y + 8.0,
        (pill_w - 40.0).max(16.0),
        (pill_h - 14.0).max(12.0),
    ];
    let fitted = fit_text(&label, text_rect[2], 12.0);
    canvas.text_clipped(text_rect, 12.0, fg, TextAlign::Left, &fitted);
    canvas.tag_element(
        "gesture_pill",
        ElementRole::Beacon,
        &label,
        pill_rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
    canvas.end_region();
}

/// Draws a compact translucent Touch Gamepad profile strip above the idle gesture pill.
fn draw_touch_gamepad_strip(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    pill_top: f32,
    focused_id: Option<&str>,
) {
    let strip_h = 56.0;
    if pill_top - safe[1] < strip_h + 16.0 {
        return;
    }
    let strip_w = (safe[2] - 16.0).min(420.0);
    let strip_x = safe[0] + (safe[2] - strip_w) * 0.5;
    let strip_y = pill_top - strip_h - 8.0;
    let strip_rect = [strip_x, strip_y, strip_w, strip_h];

    canvas.begin_region(RegionKind::Osd, "Touch Gamepad Overlay", strip_rect);
    let bg_solid = palette.surface_1.blend_over(palette.bg_canvas);
    canvas.rounded_rect(strip_rect, 14.0, palette.surface_1);
    canvas.outline(strip_rect, 14.0, 1.0, palette.border_subtle);

    // Decorative left D-pad glyph cluster.
    let pad_y = strip_y + (strip_h - 24.0) * 0.5;
    canvas.rounded_rect(
        [strip_x + 14.0, pad_y + 8.0, 24.0, 8.0],
        3.0,
        palette.surface_3,
    );
    canvas.rounded_rect([strip_x + 22.0, pad_y, 8.0, 24.0], 3.0, palette.surface_3);

    // Center interactive profile cycler button.
    let btn_h = if metrics.touch { MIN_HIT_PX } else { 40.0 };
    let btn_w = (strip_w - 112.0).max(MIN_HIT_PX);
    let btn_x = strip_x + (strip_w - btn_w) * 0.5;
    let btn_y = strip_y + (strip_h - btn_h) * 0.5;
    let label = format!("Pad: {}", touch_gamepad_short(state.touch_gamepad));
    draw_button(
        canvas,
        palette,
        bg_solid,
        ButtonParams {
            id: "pad_overlay:cycle",
            role: ElementRole::Button,
            label: &label,
            rect: [btn_x, btn_y, btn_w, btn_h],
            active: true,
            danger: false,
            focused: focused_id == Some("pad_overlay:cycle"),
        },
    );

    // Decorative right face-button dots.
    let dots_x = strip_x + strip_w - 40.0;
    let dot_c = palette.accent;
    canvas.rounded_rect([dots_x + 8.0, pad_y, 8.0, 8.0], 4.0, dot_c);
    canvas.rounded_rect([dots_x + 8.0, pad_y + 16.0, 8.0, 8.0], 4.0, dot_c);
    canvas.rounded_rect([dots_x, pad_y + 8.0, 8.0, 8.0], 4.0, palette.surface_3);
    canvas.rounded_rect(
        [dots_x + 16.0, pad_y + 8.0, 8.0, 8.0],
        4.0,
        palette.surface_3,
    );

    canvas.end_region();
}

/// Draws the open TACTILE 5-tab command sheet adapting between bottom thumb-arc and docked modes.
fn draw_dashboard(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    translator: &Translator,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let narrow = metrics.width < 760;
    let sheet_rect = if narrow {
        let w = (safe[2] - 12.0).max(200.0);
        let h = (safe[3] - 12.0).min(680.0);
        let x = safe[0] + (safe[2] - w) * 0.5;
        let y = safe[1] + safe[3] - h - 6.0;
        [x, y, w, h]
    } else {
        let w = (safe[2] - 24.0).min(760.0);
        let h = (safe[3] - 16.0).min(620.0);
        let x = safe[0] + (safe[2] - w) * 0.5;
        let y = safe[1] + (safe[3] - h) * 0.5;
        [x, y, w, h]
    };

    let pad = if safe[3] < 460.0 { 8.0 } else { SHEET_PAD };
    let sheet_bg = palette.surface_1.blend_over(palette.bg_canvas);
    let inner_x = sheet_rect[0] + pad;
    let inner_w = (sheet_rect[2] - pad * 2.0).max(MIN_HIT_PX);
    let sheet_bottom = sheet_rect[1] + sheet_rect[3] - pad;

    // Chrome region: header bar + 5-tab navigation bar.
    let header_h = MIN_HIT_PX;
    let tab_h = MIN_HIT_PX;
    let chrome_h = pad + header_h + ROW_GAP + tab_h + ROW_GAP;
    let chrome_rect = [
        sheet_rect[0],
        sheet_rect[1],
        sheet_rect[2],
        chrome_h.min(sheet_rect[3]),
    ];

    canvas.rounded_rect(sheet_rect, 18.0, palette.surface_1);
    canvas.outline(sheet_rect, 18.0, 1.0, palette.border_strong);

    canvas.begin_region(RegionKind::Chrome, "Tactile Header and Tabs", chrome_rect);

    if narrow {
        let handle_w = 40.0_f32.min(inner_w * 0.25);
        canvas.rounded_rect(
            [
                sheet_rect[0] + (sheet_rect[2] - handle_w) * 0.5,
                sheet_rect[1] + 4.0,
                handle_w,
                3.0,
            ],
            1.5,
            palette.border_strong,
        );
    }

    let mut y = sheet_rect[1] + pad;
    draw_header(
        canvas,
        state,
        palette,
        sheet_bg,
        [inner_x, y, inner_w, header_h],
        focused_id,
    );
    y += header_h + ROW_GAP;

    draw_tab_bar(
        canvas,
        state,
        palette,
        translator,
        sheet_bg,
        [inner_x, y, inner_w, tab_h],
        focused_id,
    );
    y += tab_h + ROW_GAP;

    canvas.end_region();

    // Content region: active tab panel strictly clamped to remaining sheet height.
    let content_h = (sheet_bottom - y).max(0.0);
    if content_h < MIN_HIT_PX {
        return;
    }
    let content_rect = [inner_x, y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "Tactile Tab Content", content_rect);

    match state.active_tab % 5 {
        0 => draw_tab_stream(
            canvas,
            state,
            palette,
            translator,
            sheet_bg,
            content_rect,
            focused_id,
        ),
        1 => draw_tab_display(
            canvas,
            state,
            palette,
            translator,
            sheet_bg,
            content_rect,
            focused_id,
        ),
        2 => draw_tab_audio(
            canvas,
            state,
            palette,
            translator,
            sheet_bg,
            content_rect,
            focused_id,
        ),
        3 => draw_tab_tools(
            canvas,
            state,
            palette,
            translator,
            sheet_bg,
            content_rect,
            focused_id,
        ),
        _ => draw_tab_stats(canvas, state, palette, translator, sheet_bg, content_rect),
    }

    canvas.end_region();
}

/// Draws the TACTILE sheet header bar with title, Theme toggle, Recording pill, and Close button.
fn draw_header(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let show_rec = state.snapshot.capabilities.supports_recording;
    let btn_w = if rect[2] < 420.0 { 54.0 } else { 68.0 };
    let right_count: usize = if show_rec { 3 } else { 2 };
    let right_w = (right_count as f32) * btn_w + ((right_count - 1) as f32) * GAP;
    let title_w = (rect[2] - right_w - GAP).max(40.0);

    // Title + status readout.
    let title_rect = [rect[0], rect[1], title_w, rect[3]];
    let status_col = status_color(state.snapshot.status, palette);
    canvas.rounded_rect([rect[0] + 2.0, rect[1] + 19.0, 10.0, 10.0], 5.0, status_col);

    let title_text = if rect[2] >= 480.0 {
        format!("TACTILE | {}", header_status_text(state))
    } else {
        "TACTILE".to_owned()
    };
    let text_box = [
        rect[0] + 18.0,
        rect[1] + 6.0,
        (title_w - 20.0).max(12.0),
        rect[3] - 12.0,
    ];
    let fitted = fit_text(&title_text, text_box[2], 14.0);
    let fg = best_ink(parent_bg, palette);
    canvas.text_clipped(text_box, 14.0, fg, TextAlign::Left, &fitted);
    canvas.tag_element(
        "tactile_title",
        ElementRole::Label,
        &title_text,
        title_rect,
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );

    let mut bx = rect[0] + rect[2] - right_w;
    let theme_lbl = if state.theme_dark { "Dark" } else { "Light" };
    draw_button(
        canvas,
        palette,
        parent_bg,
        ButtonParams {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: theme_lbl,
            rect: [bx, rect[1], btn_w, rect[3]],
            active: false,
            danger: false,
            focused: focused_id == Some("theme:toggle"),
        },
    );
    bx += btn_w + GAP;

    if show_rec {
        let rec_lbl = if state.recording.active { "REC" } else { "Rec" };
        draw_button(
            canvas,
            palette,
            parent_bg,
            ButtonParams {
                id: "recording:toggle",
                role: ElementRole::Toggle,
                label: rec_lbl,
                rect: [bx, rect[1], btn_w, rect[3]],
                active: state.recording.active,
                danger: state.recording.active,
                focused: focused_id == Some("recording:toggle"),
            },
        );
        bx += btn_w + GAP;
    }

    draw_button(
        canvas,
        palette,
        parent_bg,
        ButtonParams {
            id: "close_dashboard",
            role: ElementRole::Button,
            label: if btn_w >= 64.0 { "Close" } else { "X" },
            rect: [bx, rect[1], btn_w, rect[3]],
            active: false,
            danger: false,
            focused: focused_id == Some("close_dashboard"),
        },
    );
}

/// Draws the 5-tab TACTILE navigation bar (`tab:0` through `tab:4`).
fn draw_tab_bar(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let tab_specs: [(&str, &str, &str); 5] = [
        ("tab:0", "Stream", "sections.video.title"),
        ("tab:1", "Display", "sections.screen.title"),
        ("tab:2", "Audio", "sections.audio.title"),
        ("tab:3", "Tools", "category.workspace"),
        ("tab:4", "Stats", "sections.stats.title"),
    ];
    let active = state.active_tab % 5;
    let count = tab_specs.len();
    let col_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_HIT_PX);

    for (idx, (id, en_short, i18n_key)) in tab_specs.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (col_w + GAP);
        if x + col_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        let label = terse_tab_label(translator, en_short, i18n_key);
        draw_button(
            canvas,
            palette,
            parent_bg,
            ButtonParams {
                id,
                role: ElementRole::Tab,
                label: &label,
                rect: [x, rect[1], col_w, rect[3]],
                active: idx == active,
                danger: false,
                focused: focused_id == Some(*id),
            },
        );
    }
}

/// Draws Tab 0 (`Stream`): 5 stream toggles, placeholder presets row, and key video controls.
fn draw_tab_stream(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let ctx = conditional_ctx(state);

    // 1. Five stream toggles row.
    if y + MIN_HIT_PX <= bottom {
        let streams: [(&str, &str, bool); 5] = [
            (
                "stream:video",
                "Video",
                setting_bool(state, &ctx, "video_enabled", true),
            ),
            (
                "stream:audio",
                "Audio",
                setting_bool(state, &ctx, "audio_enabled", true),
            ),
            (
                "stream:microphone",
                "Mic",
                setting_bool(state, &ctx, "microphone_enabled", false),
            ),
            (
                "stream:webcam",
                "Cam",
                setting_bool(state, &ctx, "webcam_enabled", false),
            ),
            (
                "stream:gamepad",
                "Pad",
                setting_bool(state, &ctx, "gamepad_enabled", true),
            ),
        ];
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &streams
                .iter()
                .map(|(id, lbl, active)| RowBtn {
                    id,
                    role: ElementRole::Toggle,
                    label: (*lbl).to_owned(),
                    active: *active,
                    danger: false,
                })
                .collect::<Vec<_>>(),
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 2. File-driven placeholder presets grid (up to 4 cards).
    if !state.presets.presets.is_empty() {
        let presets: Vec<_> = state.presets.presets.iter().take(4).collect();
        let cols = if rect[2] >= 460.0 {
            presets.len().max(1)
        } else {
            2
        };
        let rows = presets.len().div_ceil(cols);
        for row_idx in 0..rows {
            if y + MIN_HIT_PX > bottom {
                break;
            }
            let start = row_idx * cols;
            let end = (start + cols).min(presets.len());
            let slice = &presets[start..end];
            let count = slice.len();
            let item_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_HIT_PX);
            for (c_idx, preset) in slice.iter().enumerate() {
                let x = rect[0] + (c_idx as f32) * (item_w + GAP);
                let id = format!("preset:{}", preset.id);
                let active = state.active_preset_id.as_deref() == Some(preset.id.as_str());
                draw_button(
                    canvas,
                    palette,
                    parent_bg,
                    ButtonParams {
                        id: &id,
                        role: ElementRole::Card,
                        label: &preset.label,
                        rect: [x, y, item_w, MIN_HIT_PX],
                        active,
                        danger: false,
                        focused: focused_id == Some(id.as_str()),
                    },
                );
            }
            y += MIN_HIT_PX + ROW_GAP;
        }
    }

    // 3. Key Video controls from CONTROL_CATALOG.
    let controls: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Video),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| spec.id != "video.stream_toggle")
    .collect();

    let ctx = DrawCtx {
        state,
        palette,
        translator,
        focused_id,
    };
    draw_control_grid(
        canvas,
        &ctx,
        parent_bg,
        [rect[0], y, rect[2], (bottom - y).max(0.0)],
        &controls,
    );
}

/// Draws Tab 1 (`Display`): display mode row, touch-gamepad / glass cyclers, and display/input controls.
fn draw_tab_display(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    // 1. Display mode buttons (Windowed, Fullscreen, optional Seamless).
    if y + MIN_HIT_PX <= bottom {
        let mut modes = vec![
            RowBtn {
                id: "mode:windowed",
                role: ElementRole::Chip,
                label: translator.tl("display.windowed"),
                active: state.snapshot.display_mode == DisplayMode::Windowed,
                danger: false,
            },
            RowBtn {
                id: "mode:fullscreen",
                role: ElementRole::Chip,
                label: translator.tl("display.fullscreen"),
                active: state.snapshot.display_mode == DisplayMode::Fullscreen,
                danger: false,
            },
        ];
        if state.snapshot.capabilities.supports_seamless {
            modes.push(RowBtn {
                id: "mode:seamless",
                role: ElementRole::Chip,
                label: "Seamless".to_owned(),
                active: state.snapshot.display_mode == DisplayMode::Seamless,
                danger: false,
            });
        }
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &modes,
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 2. Touch Gamepad cycler + Translucency cycler row.
    if y + MIN_HIT_PX <= bottom {
        let pad_label = format!("Touch Pad: {}", touch_gamepad_short(state.touch_gamepad));
        let glass_label = format!("Glass: {}", translucency_short(state.translucency));
        let row = [
            RowBtn {
                id: "pad_overlay:cycle",
                role: ElementRole::Button,
                label: pad_label,
                active: state.touch_gamepad != TouchGamepadProfile::Off,
                danger: false,
            },
            RowBtn {
                id: "translucency:cycle",
                role: ElementRole::Button,
                label: glass_label,
                active: false,
                danger: false,
            },
        ];
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &row,
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 3. Key Display and Input controls from CONTROL_CATALOG.
    let mut controls: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Display),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| !matches!(spec.id, "display.fullscreen" | "display.seamless_mode"))
    .collect();
    controls.extend(filter_controls(
        Some(ControlCategory::Input),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    ));

    let ctx = DrawCtx {
        state,
        palette,
        translator,
        focused_id,
    };
    draw_control_grid(
        canvas,
        &ctx,
        parent_bg,
        [rect[0], y, rect[2], (bottom - y).max(0.0)],
        &controls,
    );
}

/// Draws Tab 2 (`Audio`): audio, microphone, and webcam controls from `CONTROL_CATALOG`.
fn draw_tab_audio(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let mut controls = filter_controls(
        Some(ControlCategory::Audio),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    );
    controls.extend(filter_controls(
        Some(ControlCategory::Media),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    ));

    let ctx = DrawCtx {
        state,
        palette,
        translator,
        focused_id,
    };
    draw_control_grid(canvas, &ctx, parent_bg, rect, &controls);
}

/// Draws Tab 3 (`Tools`): Workspace modals, Session Hub / Disconnect, Shell Switcher, and Viewer Grants.
fn draw_tab_tools(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    // 1. Workspace Modals Row (Files, Apps, Pair, Presets).
    if y + MIN_HIT_PX <= bottom {
        let modals = [
            RowBtn {
                id: "modal:files",
                role: ElementRole::Button,
                label: translator.tl("sections.files.title"),
                active: false,
                danger: false,
            },
            RowBtn {
                id: "modal:apps",
                role: ElementRole::Button,
                label: translator.tl("sections.apps.title"),
                active: false,
                danger: false,
            },
            RowBtn {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair".to_owned(),
                active: false,
                danger: false,
            },
            RowBtn {
                id: "modal:presets",
                role: ElementRole::Button,
                label: translator.tl("presets.title"),
                active: false,
                danger: false,
            },
        ];
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &modals,
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 2. Session Actions Row: Pelorus, optional Hub, Disconnect.
    if y + MIN_HIT_PX <= bottom {
        let mut actions = vec![RowBtn {
            id: "modal:pelorus",
            role: ElementRole::Button,
            label: translator.tl("pelorus.title"),
            active: false,
            danger: false,
        }];
        if state.snapshot.capabilities.supports_sealskin_hub {
            actions.push(RowBtn {
                id: "hub:open",
                role: ElementRole::Button,
                label: "Hub".to_owned(),
                active: false,
                danger: false,
            });
        }
        actions.push(RowBtn {
            id: "disconnect",
            role: ElementRole::Button,
            label: translator.tl("hub.disconnect"),
            active: false,
            danger: true,
        });
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &actions,
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 3. Live Shell Switcher Row (ONLY when shell_policy.can_switch()).
    if state.shell_policy.can_switch() && y + MIN_HIT_PX <= bottom {
        let policy = state.shell_policy.normalized();
        let shells: Vec<RowBtn> = policy
            .allowed
            .iter()
            .map(|&shell| RowBtn {
                id: shell_button_id(shell),
                role: ElementRole::Chip,
                label: shell_display_name(shell, translator),
                active: state.active_shell == shell,
                danger: false,
            })
            .collect();
        draw_row_buttons(
            canvas,
            palette,
            parent_bg,
            [rect[0], y, rect[2], MIN_HIT_PX],
            &shells,
            focused_id,
        );
        y += MIN_HIT_PX + ROW_GAP;
    }

    // 4. Recording Studio status banner (non-interactive; toggle lives in header to keep IDs unique).
    let rec_card_h = 36.0;
    if state.snapshot.capabilities.supports_recording && y + rec_card_h <= bottom {
        let rec_rect = [rect[0], y, rect[2], rec_card_h];
        let card_bg = palette.surface_2.blend_over(parent_bg);
        let fg = best_ink(card_bg, palette);
        canvas.rounded_rect(rec_rect, 10.0, palette.surface_2);
        canvas.outline(
            rec_rect,
            10.0,
            1.0,
            if state.recording.active {
                palette.danger
            } else {
                palette.border_subtle
            },
        );
        let rec_text = if state.recording.active {
            let mins = state.recording.elapsed_secs / 60;
            let secs = state.recording.elapsed_secs % 60;
            format!("Recording Studio: LIVE {mins:02}:{secs:02}")
        } else {
            "Recording Studio: Ready".to_owned()
        };
        let tbox = [
            rec_rect[0] + 10.0,
            rec_rect[1] + 6.0,
            rec_rect[2] - 20.0,
            rec_rect[3] - 12.0,
        ];
        let fitted = fit_text(&rec_text, tbox[2], 12.0);
        canvas.text_clipped(tbox, 12.0, fg, TextAlign::Left, &fitted);
        canvas.tag_element(
            "recording_status_card",
            ElementRole::Card,
            &rec_text,
            rec_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += rec_card_h + GAP;
    }

    // 5. Viewer Grants Roster (grant_input:<client_id>, grant_pad:<client_id>).
    for entry in &state.viewer_grants {
        if y + MIN_HIT_PX > bottom {
            break;
        }
        let btn_w = if rect[2] < 400.0 { 64.0 } else { 88.0 };
        let label_w = (rect[2] - btn_w * 2.0 - GAP * 2.0).max(48.0);
        let row_rect = [rect[0], y, label_w, MIN_HIT_PX];
        let row_bg = palette.surface_2.blend_over(parent_bg);
        let fg = best_ink(row_bg, palette);
        canvas.rounded_rect(row_rect, 10.0, palette.surface_2);
        let tbox = [
            row_rect[0] + 10.0,
            row_rect[1] + 8.0,
            (row_rect[2] - 20.0).max(12.0),
            row_rect[3] - 16.0,
        ];
        let fitted = fit_text(&entry.label, tbox[2], 12.0);
        canvas.text_clipped(tbox, 12.0, fg, TextAlign::Left, &fitted);
        canvas.tag_element(
            &format!("viewer:{}", entry.client_id),
            ElementRole::ListItem,
            &entry.label,
            row_rect,
            false,
            false,
            Some(fg),
            Some(row_bg),
        );

        let input_id = format!("grant_input:{}", entry.client_id);
        let input_x = rect[0] + label_w + GAP;
        draw_button(
            canvas,
            palette,
            parent_bg,
            ButtonParams {
                id: &input_id,
                role: ElementRole::Toggle,
                label: if entry.has_input { "In:ON" } else { "In:OFF" },
                rect: [input_x, y, btn_w, MIN_HIT_PX],
                active: entry.has_input,
                danger: false,
                focused: focused_id == Some(input_id.as_str()),
            },
        );

        let pad_id = format!("grant_pad:{}", entry.client_id);
        let pad_x = input_x + btn_w + GAP;
        draw_button(
            canvas,
            palette,
            parent_bg,
            ButtonParams {
                id: &pad_id,
                role: ElementRole::Toggle,
                label: if entry.has_pad { "Pad:ON" } else { "Pad:OFF" },
                rect: [pad_x, y, btn_w, MIN_HIT_PX],
                active: entry.has_pad,
                danger: false,
                focused: focused_id == Some(pad_id.as_str()),
            },
        );

        y += MIN_HIT_PX + ROW_GAP;
    }
}

/// Draws Tab 4 (`Stats`): live FPS sparkline and dynamic WebSockets (12) / WebRTC (16) tiles.
fn draw_tab_stats(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    // 1. Live FPS sparkline card.
    let chart_h = if rect[3] < 240.0 { 58.0 } else { 84.0 };
    if y + chart_h <= bottom {
        let chart_rect = [rect[0], y, rect[2], chart_h];
        let card_bg = palette.surface_2.blend_over(parent_bg);
        let fg = best_ink(card_bg, palette);
        canvas.rounded_rect(chart_rect, 12.0, palette.surface_2);
        canvas.outline(chart_rect, 12.0, 1.0, palette.border_subtle);

        let fps = state
            .telemetry
            .latest()
            .map_or(state.snapshot.telemetry.fps, |s| s.fps);
        let rtt = state
            .telemetry
            .latest()
            .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
        let proto = match state.snapshot.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "WebRTC",
        };
        let header_str = format!("{fps:.0} FPS | {rtt:.1} ms | {proto}");
        let hbox = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 6.0,
            chart_rect[2] - 20.0,
            16.0,
        ];
        let fitted = fit_text(&header_str, hbox[2], 12.0);
        canvas.text_clipped(hbox, 12.0, fg, TextAlign::Left, &fitted);

        let series = state.telemetry.fps_series();
        let spark_rect = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 24.0,
            (chart_rect[2] - 20.0).max(10.0),
            (chart_h - 32.0).max(12.0),
        ];
        if !series.is_empty() {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(30.0);
            canvas.sparkline(spark_rect, &series, max_fps, palette.accent);
        } else {
            let fallback = [state.snapshot.telemetry.fps.max(1.0)];
            canvas.sparkline(spark_rect, &fallback, 60.0, palette.accent);
        }

        canvas.tag_element(
            "stats_sparkline",
            ElementRole::Chart,
            &header_str,
            chart_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += chart_h + GAP;
    }

    // 2. Dynamic transport telemetry tiles (12 WS / 16 WebRTC).
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if rect[2] >= 560.0 {
        4
    } else if rect[2] >= 360.0 {
        3
    } else {
        2
    };
    let tile_h = if rect[3] < 240.0 { 38.0 } else { 46.0 };
    let tile_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ty = y + (row as f32) * (tile_h + GAP);
        if ty + tile_h > bottom {
            break;
        }
        let tx = rect[0] + (col as f32) * (tile_w + GAP);
        let tile_rect = [tx, ty, tile_w, tile_h];
        let tile_bg = palette.surface_2.blend_over(parent_bg);
        let fg = best_ink(tile_bg, palette);
        canvas.rounded_rect(tile_rect, 10.0, palette.surface_2);
        canvas.outline(
            tile_rect,
            10.0,
            1.0,
            if tile.warn {
                palette.warning
            } else {
                palette.border_subtle
            },
        );

        let lbl = translator.tl(tile.label_key);
        let val = if tile.unit.is_empty() {
            tile.value.clone()
        } else {
            format!("{} {}", tile.value, tile.unit)
        };
        let top_box = [tx + 8.0, ty + 4.0, (tile_w - 16.0).max(12.0), 14.0];
        let bot_box = [
            tx + 8.0,
            ty + tile_h - 18.0,
            (tile_w - 16.0).max(12.0),
            14.0,
        ];
        let fit_lbl = fit_text(&lbl, top_box[2], 10.0);
        let fit_val = fit_text(&val, bot_box[2], 12.0);
        canvas.text_clipped(top_box, 10.0, palette.text_muted, TextAlign::Left, &fit_lbl);
        canvas.text_clipped(bot_box, 12.0, fg, TextAlign::Left, &fit_val);
        canvas.tag_element(
            &format!("stat:{}", tile.key),
            ElementRole::Label,
            &format!("{lbl}: {val}"),
            tile_rect,
            false,
            false,
            Some(fg),
            Some(tile_bg),
        );
    }
}

/// Renders a clean 1- or 2-column grid of `CONTROL_CATALOG` rows strictly bounded to `rect`.
fn draw_control_grid(
    canvas: &mut Canvas,
    draw_ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    specs: &[&'static ControlSpec],
) {
    let state = draw_ctx.state;
    let palette = draw_ctx.palette;
    let translator = draw_ctx.translator;
    let focused_id = draw_ctx.focused_id;
    if rect[3] < MIN_HIT_PX || specs.is_empty() {
        return;
    }
    let cols: usize = if rect[2] >= 520.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);
    let bottom = rect[1] + rect[3];
    let ctx = conditional_ctx(state);

    for (idx, spec) in specs.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let y = rect[1] + (row as f32) * (MIN_HIT_PX + ROW_GAP);
        if y + MIN_HIT_PX > bottom {
            break;
        }
        let x = rect[0] + (col as f32) * (col_w + GAP);
        let item_rect = [x, y, col_w, MIN_HIT_PX];
        let id = format!("control:{}", spec.id);
        let focused = focused_id == Some(id.as_str());

        let (val_text, active, locked) = control_value_summary(state, &ctx, spec);
        let role = control_role(spec.widget);
        let interactive = !locked && !matches!(spec.widget, ControlWidgetKind::Readout);
        let base_fill = if active {
            palette.accent_soft.blend_over(palette.surface_2)
        } else {
            palette.surface_2
        };
        let bg_solid = base_fill.blend_over(parent_bg);
        let fg = best_ink(bg_solid, palette);

        if focused {
            canvas.glow_rect(item_rect, 12.0, palette.focus_halo);
        }
        canvas.rounded_rect(item_rect, 12.0, base_fill);
        let border = if focused {
            palette.focus_halo
        } else if active {
            palette.accent
        } else {
            palette.border_subtle
        };
        canvas.outline(item_rect, 12.0, if focused { 2.0 } else { 1.0 }, border);

        let raw_lbl = clean_control_label(translator.tl(spec.label_key));
        let val_w = 78.0_f32.min(col_w * 0.36);
        let lbl_box = [
            x + 10.0,
            y + 8.0,
            (col_w - val_w - 22.0).max(20.0),
            MIN_HIT_PX - 16.0,
        ];
        let val_box = [x + col_w - val_w - 10.0, y + 8.0, val_w, MIN_HIT_PX - 16.0];
        let fit_lbl = fit_text(&raw_lbl, lbl_box[2], 12.0);
        let fit_val = fit_text(&val_text, val_box[2], 11.0);
        canvas.text_clipped(lbl_box, 12.0, fg, TextAlign::Left, &fit_lbl);
        canvas.text_clipped(val_box, 11.0, fg, TextAlign::Right, &fit_val);

        canvas.tag_element(
            &id,
            role,
            &raw_lbl,
            item_rect,
            focused,
            interactive,
            Some(fg),
            Some(bg_solid),
        );
    }
}

/// Parameters describing one interactive TACTILE ceramic button or chip.
struct ButtonParams<'a> {
    id: &'a str,
    role: ElementRole,
    label: &'a str,
    rect: [f32; 4],
    active: bool,
    danger: bool,
    focused: bool,
}

/// Draws a single TACTILE ceramic pill/card button with WCAG-checked contrast and focus halo.
fn draw_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    params: ButtonParams<'_>,
) {
    let fill = if params.danger {
        palette.danger.with_alpha(58).blend_over(palette.surface_2)
    } else if params.active {
        palette.accent_soft.blend_over(palette.surface_2)
    } else {
        palette.surface_2
    };
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, palette);

    if params.focused {
        canvas.glow_rect(params.rect, 12.0, palette.focus_halo);
    }
    canvas.rounded_rect(params.rect, 12.0, fill);
    let border = if params.focused {
        palette.focus_halo
    } else if params.danger {
        palette.danger
    } else if params.active {
        palette.accent
    } else {
        palette.border_subtle
    };
    canvas.outline(
        params.rect,
        12.0,
        if params.focused { 2.0 } else { 1.0 },
        border,
    );

    let pad_x = 6.0;
    let text_rect = [
        params.rect[0] + pad_x,
        params.rect[1] + 6.0,
        (params.rect[2] - pad_x * 2.0).max(8.0),
        (params.rect[3] - 12.0).max(10.0),
    ];
    let font_sz = 12.0_f32.min(text_rect[3]);
    let fitted = fit_text(params.label, text_rect[2], font_sz);
    canvas.text_clipped(text_rect, font_sz, fg, TextAlign::Center, &fitted);
    canvas.tag_element(
        params.id,
        params.role,
        params.label,
        params.rect,
        params.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Entry for a uniform single-row button strip.
struct RowBtn<'a> {
    id: &'a str,
    role: ElementRole,
    label: String,
    active: bool,
    danger: bool,
}

/// Lays out `items` evenly across `rect` with explicit [`GAP`] spacing and zero overlap.
fn draw_row_buttons(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[RowBtn<'_>],
    focused_id: Option<&str>,
) {
    if items.is_empty() {
        return;
    }
    let count = items.len();
    let item_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_HIT_PX);
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + GAP);
        if x + item_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        draw_button(
            canvas,
            palette,
            parent_bg,
            ButtonParams {
                id: item.id,
                role: item.role,
                label: &item.label,
                rect: [x, rect[1], item_w, rect[3]],
                active: item.active,
                danger: item.danger,
                focused: focused_id == Some(item.id),
            },
        );
    }
}

/// Maps a `0..=100` translucency percentage to one of the four [`Translucency`] tiers.
fn translucency_tier(pct: u8) -> Translucency {
    match pct {
        98..=u8::MAX => Translucency::Opaque,
        90..=97 => Translucency::Subtle,
        80..=89 => Translucency::Balanced,
        _ => Translucency::Airy,
    }
}

/// Returns a short display name for `pct` translucency.
fn translucency_short(pct: u8) -> &'static str {
    match translucency_tier(pct) {
        Translucency::Opaque => "Solid",
        Translucency::Subtle => "Subtle",
        Translucency::Balanced => "Glass",
        Translucency::Airy => "Airy",
    }
}

/// Returns a short display label for a [`TouchGamepadProfile`].
fn touch_gamepad_short(profile: TouchGamepadProfile) -> &'static str {
    match profile {
        TouchGamepadProfile::Off => "Off",
        TouchGamepadProfile::EightBit => "8-Bit",
        TouchGamepadProfile::SixteenBit => "16-Bit",
        TouchGamepadProfile::Modern => "Modern",
    }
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

/// Returns the localized short name of `shell`.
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

/// Builds a terse status string for the idle Gesture Pill.
fn idle_pill_label(state: &UiState) -> String {
    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps);
    match state.snapshot.status {
        ConnectionStatus::Connected if fps > 0.5 => format!("{fps:.0}fps Menu"),
        ConnectionStatus::Connected => "Live Menu".to_owned(),
        ConnectionStatus::Connecting => "Sync Menu".to_owned(),
        ConnectionStatus::Reconnecting => "Retry Menu".to_owned(),
        ConnectionStatus::Failed => "Err Menu".to_owned(),
        ConnectionStatus::Disconnected => "Menu".to_owned(),
    }
}

/// Builds a concise connection status string for the open sheet header.
fn header_status_text(state: &UiState) -> String {
    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps);
    let rtt = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
    match state.snapshot.status {
        ConnectionStatus::Connected => format!("{fps:.0}fps {rtt:.0}ms"),
        ConnectionStatus::Connecting => "Connecting".to_owned(),
        ConnectionStatus::Reconnecting => "Reconnecting".to_owned(),
        ConnectionStatus::Failed => "Failed".to_owned(),
        ConnectionStatus::Disconnected => "Ready".to_owned(),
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

/// Maps a [`ControlWidgetKind`] to its semantic [`ElementRole`].
fn control_role(kind: ControlWidgetKind) -> ElementRole {
    match kind {
        ControlWidgetKind::Toggle => ElementRole::Toggle,
        ControlWidgetKind::Slider { .. } => ElementRole::Slider,
        ControlWidgetKind::Select { .. } => ElementRole::Chip,
        ControlWidgetKind::Action => ElementRole::Button,
        ControlWidgetKind::TextInput => ElementRole::Input,
        ControlWidgetKind::Readout => ElementRole::Label,
    }
}

/// Summarizes a control's effective value, active toggle state, and lock status.
fn control_value_summary(
    state: &UiState,
    ctx: &ConditionalContext,
    spec: &ControlSpec,
) -> (String, bool, bool) {
    let resolved = spec.setting_key.map(|key| state.settings.resolve(key, ctx));
    let locked = resolved
        .as_ref()
        .is_some_and(|r| r.precedence == SettingPrecedence::Locked);
    let val = resolved.map(|r| r.value).unwrap_or(Value::Null);

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let on = val.as_bool().unwrap_or(false);
            let txt = if locked {
                "LOCK"
            } else if on {
                "ON"
            } else {
                "OFF"
            };
            (txt.to_owned(), on, locked)
        }
        ControlWidgetKind::Slider { min, unit, .. } => {
            let num = val.as_f64().unwrap_or(min);
            let txt = if locked {
                "LOCK".to_owned()
            } else if unit.is_empty() {
                format!("{num:.0}")
            } else {
                format!("{num:.0}{unit}")
            };
            (txt, false, locked)
        }
        ControlWidgetKind::Select { options } => {
            let txt = if locked {
                "LOCK".to_owned()
            } else {
                val.as_str()
                    .or_else(|| options.first().copied())
                    .unwrap_or("auto")
                    .to_owned()
            };
            (txt, false, locked)
        }
        ControlWidgetKind::Action => ("Run".to_owned(), false, locked),
        ControlWidgetKind::TextInput => {
            let txt = val
                .as_str()
                .map(str::to_owned)
                .or_else(|| val.as_i64().map(|n| n.to_string()))
                .unwrap_or_else(|| "auto".to_owned());
            (txt, false, locked)
        }
        ControlWidgetKind::Readout => ("-".to_owned(), false, false),
    }
}

/// Strips `{placeholder}` template segments from i18n slider labels for crisp compact rows.
fn clean_control_label(raw: String) -> String {
    let Some(idx) = raw.find('(') else {
        return raw;
    };
    if raw[idx..].contains('{') {
        raw[..idx].trim_end().to_owned()
    } else {
        raw
    }
}

/// Truncates `text` so its deterministic bitmap width fits strictly within `max_width`.
fn fit_text(text: &str, max_width: f32, font_size: f32) -> String {
    if text.is_empty() || font_size <= 0.0 || max_width <= 0.0 {
        return String::new();
    }
    let advance = font_size * 0.6;
    let max_chars = ((max_width - 1.0).max(0.0) / advance).floor() as usize;
    if max_chars == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 2).collect();
    out.push_str("..");
    out
}

/// Selects WCAG AA (`>= 4.5`) foreground ink against opaque `bg`.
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
