/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 02 (`AURA`): calm, consumer-oriented spatial glass Selkies UI shell.
//!
//! AURA pairs Scandinavian Midnight Glass (dark) or Daylight Frost (light) translucent surfaces
//! with a progressive two-tier layout:
//! - **Idle (`!state.dashboard_open`)**: a top-center Edge Beacon (`idle_beacon`) strictly below
//!   the top safe-area inset showing a subtle breathing accent bar and terse stream health.
//! - **Tier-1 Spatial Bento Capsule (`state.dashboard_open`)**: a centered glass capsule with a
//!   circular Connection Health Ring (`progress_ring`), 1-click file-driven Placeholder Presets,
//!   stream toggles, Theme and Translucency controls, optional Shell Switcher, and Workspace Dock.
//! - **Tier-2 Slide-Over Drawer (`state.drawer_open`)**: a right-side glass drawer on desktop and
//!   tablet viewports (or a full safe-area replacement sheet on narrow or short phones so zero
//!   overlap occurs) with four tabs (`Video`, `Display`, `Input`, and `Stats`), precedence chips,
//!   recording toggle, viewer grants, and live telemetry sparkline and transport tiles.

use serde_json::Value;

use crate::contract::{ConnectionStatus, DisplayMode, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::i18n::{Locale, Translator};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::UiState;
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};

/// Shared per-frame drawing context passed across AURA layout helpers.
struct AuraCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
}

/// Minimum touch target dimension in logical pixels when `metrics.touch` is `true`.
const TOUCH_HIT_PX: f32 = 48.0;
/// Standard horizontal gutter between interactive cards and buttons on the same row.
const GAP: f32 = 6.0;
/// Vertical row gutter sized so horizontal 4-way navigation stays locked to the current row.
const ROW_GAP: f32 = 10.0;
/// Inner padding inside glass panels.
const PANEL_PAD: f32 = 10.0;

/// Draws one complete AURA shell frame onto `canvas`.
///
/// Renders either the top-center translucent Edge Beacon when idle or the progressive Tier-1
/// Spatial Bento Capsule and optional Tier-2 Slide-Over Drawer strictly inside `metrics.safe_rect()`.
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
    let palette = ShellPalette::for_shell(UiShellId::Aura, mode, tier);
    let translator = state.translator();
    let safe = metrics.safe_rect();
    if safe[2] <= 0.0 || safe[3] <= 0.0 {
        return;
    }

    if !state.dashboard_open {
        draw_idle_beacon(canvas, state, metrics, &palette, safe, focused_id);
        return;
    }

    let ctx = AuraCtx {
        state,
        metrics,
        palette: &palette,
        translator: &translator,
        focused_id,
    };

    let compact = metrics.width < 760 || safe[3] < 460.0;
    if compact {
        let sheet_rect = [
            safe[0] + 6.0,
            safe[1] + 6.0,
            (safe[2] - 12.0).max(200.0),
            (safe[3] - 12.0).max(160.0),
        ];
        if state.drawer_open {
            draw_tier2_drawer(canvas, &ctx, sheet_rect, true);
        } else {
            draw_tier1_capsule(canvas, &ctx, sheet_rect);
        }
        return;
    }

    if state.drawer_open {
        let drawer_w = (safe[2] * 0.37).clamp(340.0, 420.0);
        let drawer_h = (safe[3] - 32.0).min(640.0);
        let drawer_x = safe[0] + safe[2] - drawer_w - 16.0;
        let drawer_y = safe[1] + (safe[3] - drawer_h) * 0.5;
        let drawer_rect = [drawer_x, drawer_y, drawer_w, drawer_h];

        let avail_left_w = drawer_x - (safe[0] + 16.0) - 12.0;
        let cap_w = avail_left_w.min(680.0);
        let cap_h = (safe[3] - 32.0).min(600.0);
        let cap_x = safe[0] + 16.0 + (avail_left_w - cap_w) * 0.5;
        let cap_y = safe[1] + (safe[3] - cap_h) * 0.5;
        let cap_rect = [cap_x, cap_y, cap_w, cap_h];

        draw_tier1_capsule(canvas, &ctx, cap_rect);
        draw_tier2_drawer(canvas, &ctx, drawer_rect, false);
    } else {
        let cap_w = (safe[2] - 48.0).min(700.0);
        let cap_h = (safe[3] - 48.0).min(580.0);
        let cap_x = safe[0] + (safe[2] - cap_w) * 0.5;
        let cap_y = safe[1] + (safe[3] - cap_h) * 0.5;
        draw_tier1_capsule(canvas, &ctx, [cap_x, cap_y, cap_w, cap_h]);
    }
}

/// Draws the top-center translucent Edge Beacon strictly below `insets[0]`.
fn draw_idle_beacon(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    safe: [f32; 4],
    focused_id: Option<&str>,
) {
    let beacon_h = if metrics.touch { TOUCH_HIT_PX } else { 30.0 };
    let beacon_w =
        (if metrics.touch { 176.0_f32 } else { 156.0_f32 }).min((safe[2] - 16.0).max(TOUCH_HIT_PX));
    let beacon_x = safe[0] + (safe[2] - beacon_w) * 0.5;
    let beacon_y = safe[1] + 8.0;
    let beacon_rect = [beacon_x, beacon_y, beacon_w, beacon_h];

    canvas.begin_region(RegionKind::IdleIndicator, "Aura Edge Beacon", beacon_rect);
    let focused = focused_id == Some("idle_beacon");
    let bg_solid = palette
        .surface_1
        .lerp(palette.surface_2, 0.5)
        .blend_over(palette.bg_canvas);
    let fg = best_ink(bg_solid, palette);

    if focused {
        canvas.glow_rect(beacon_rect, beacon_h * 0.5, palette.focus_halo);
    }
    canvas.grad_v(
        beacon_rect,
        beacon_h * 0.5,
        palette.surface_1,
        palette.surface_2,
    );
    canvas.outline(
        beacon_rect,
        beacon_h * 0.5,
        if focused { 2.0 } else { 1.0 },
        if focused {
            palette.focus_halo
        } else {
            palette.border_strong
        },
    );

    // Subtle breathing accent bar along the upper rim of the beacon.
    let bar_w = 42.0_f32.min(beacon_w * 0.35);
    let accent_col = status_color(state.snapshot.status, palette);
    canvas.rounded_rect(
        [
            beacon_x + (beacon_w - bar_w) * 0.5,
            beacon_y + 3.0,
            bar_w,
            3.0,
        ],
        1.5,
        accent_col,
    );

    let label = idle_beacon_label(state);
    let text_rect = [
        beacon_x + 12.0,
        beacon_y + 7.0,
        (beacon_w - 24.0).max(12.0),
        (beacon_h - 12.0).max(10.0),
    ];
    let font_sz = 12.0_f32.min(text_rect[3]);
    let fitted = fit_text(&label, text_rect[2], font_sz);
    canvas.text_clipped(text_rect, font_sz, fg, TextAlign::Center, &fitted);
    canvas.tag_element(
        "idle_beacon",
        ElementRole::Beacon,
        &label,
        beacon_rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
    canvas.end_region();
}

/// Draws the Tier-1 Spatial Bento Capsule with health ring, presets, streams, and Workspace Dock.
fn draw_tier1_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let state = aura.state;
    let metrics = aura.metrics;
    let palette = aura.palette;
    let translator = aura.translator;
    let focused_id = aura.focused_id;
    let row_h = if metrics.touch { TOUCH_HIT_PX } else { 38.0 };
    let min_w = if metrics.touch { TOUCH_HIT_PX } else { 52.0 };
    let glass_bg = palette
        .surface_1
        .lerp(palette.surface_2, 0.4)
        .blend_over(palette.bg_canvas);

    canvas.grad_v(rect, 20.0, palette.surface_1, palette.surface_2);
    canvas.outline(rect, 20.0, 1.0, palette.border_strong);

    let pad = if rect[3] < 400.0 { 8.0 } else { PANEL_PAD };
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(min_w);
    let bottom = rect[1] + rect[3] - pad;

    // Header chrome: Brand + Theme + Translucency + More/Less Drawer + Close.
    let chrome_rect = [
        rect[0],
        rect[1],
        rect[2],
        (pad + row_h + ROW_GAP).min(rect[3]),
    ];
    canvas.begin_region(RegionKind::Chrome, "Aura Capsule Header", chrome_rect);

    let mut y = rect[1] + pad;
    draw_capsule_header(
        canvas,
        state,
        metrics,
        palette,
        glass_bg,
        [inner_x, y, inner_w, row_h],
        focused_id,
    );
    y += row_h + ROW_GAP;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < row_h {
        return;
    }
    let content_rect = [inner_x, y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "Aura Spatial Bento", content_rect);

    let ctx = conditional_ctx(state);

    // 1. Connection Health Ring + Quick Stream Toggles.
    let wide_bento = inner_w >= 500.0;
    let short_view = content_h < 290.0;
    if wide_bento {
        let hero_h = if short_view { row_h } else { 78.0 };
        if y + hero_h <= bottom {
            let ring_card_w = 176.0_f32.min(inner_w * 0.34);
            let ring_rect = [inner_x, y, ring_card_w, hero_h];
            draw_health_ring_card(canvas, state, palette, glass_bg, ring_rect);

            let stream_x = inner_x + ring_card_w + GAP;
            let stream_w = (inner_w - ring_card_w - GAP).max(min_w);
            let stream_y = y + (hero_h - row_h) * 0.5;
            draw_stream_toggles_row(
                canvas,
                aura,
                &ctx,
                glass_bg,
                [stream_x, stream_y, stream_w, row_h],
                min_w,
            );
            y += hero_h + ROW_GAP;
        }
    } else {
        // Portrait phone: compact health ring banner stacked above 5 stream toggles.
        let ring_h = 62.0;
        if y + ring_h <= bottom {
            draw_health_ring_card(
                canvas,
                state,
                palette,
                glass_bg,
                [inner_x, y, inner_w, ring_h],
            );
            y += ring_h + ROW_GAP;
        }
        if y + row_h <= bottom {
            draw_stream_toggles_row(
                canvas,
                aura,
                &ctx,
                glass_bg,
                [inner_x, y, inner_w, row_h],
                min_w,
            );
            y += row_h + ROW_GAP;
        }
    }

    // 2. 1-Click File-Driven Placeholder Preset Cards.
    if !state.presets.presets.is_empty() {
        let presets: Vec<_> = state.presets.presets.iter().take(4).collect();
        let cols = if inner_w >= 460.0 {
            presets.len().max(1)
        } else {
            2
        };
        let rows = presets.len().div_ceil(cols);
        let card_h = if short_view || metrics.touch {
            row_h
        } else {
            52.0
        };
        for row_idx in 0..rows {
            if y + card_h > bottom {
                break;
            }
            let start = row_idx * cols;
            let end = (start + cols).min(presets.len());
            let slice = &presets[start..end];
            let count = slice.len();
            let card_w = ((inner_w - GAP * ((count - 1) as f32)) / (count as f32)).max(min_w);
            for (c_idx, preset) in slice.iter().enumerate() {
                let cx = inner_x + (c_idx as f32) * (card_w + GAP);
                let id = format!("preset:{}", preset.id);
                let active = state.active_preset_id.as_deref() == Some(preset.id.as_str());
                let subtitle = if card_h >= 50.0 {
                    preset_subtitle(preset.video_bitrate_kbps, preset.framerate)
                } else {
                    None
                };
                draw_preset_card(
                    canvas,
                    palette,
                    glass_bg,
                    PresetCardParams {
                        id: &id,
                        label: &preset.label,
                        subtitle: subtitle.as_deref(),
                        rect: [cx, y, card_w, card_h],
                        active,
                        focused: focused_id == Some(id.as_str()),
                    },
                );
            }
            y += card_h + ROW_GAP;
        }
    }

    // 3. Display Modes Row (+ inline Shell Switcher when space is tight on landscape phones).
    if y + row_h <= bottom {
        let mut modes = vec![
            AuraBtn {
                id: "mode:windowed",
                role: ElementRole::Chip,
                label: translator.tl("display.windowed"),
                active: state.snapshot.display_mode == DisplayMode::Windowed,
                danger: false,
            },
            AuraBtn {
                id: "mode:fullscreen",
                role: ElementRole::Chip,
                label: translator.tl("display.fullscreen"),
                active: state.snapshot.display_mode == DisplayMode::Fullscreen,
                danger: false,
            },
        ];
        if state.snapshot.capabilities.supports_seamless {
            modes.push(AuraBtn {
                id: "mode:seamless",
                role: ElementRole::Chip,
                label: "Seamless".to_owned(),
                active: state.snapshot.display_mode == DisplayMode::Seamless,
                danger: false,
            });
        }
        draw_button_row(
            canvas,
            palette,
            glass_bg,
            [inner_x, y, inner_w, row_h],
            min_w,
            &modes,
            focused_id,
        );
        y += row_h + ROW_GAP;
    }

    // 4. Optional Live Shell Switcher (ONLY when state.shell_policy.can_switch()).
    if state.shell_policy.can_switch() && y + row_h <= bottom {
        let policy = state.shell_policy.normalized();
        let shells: Vec<AuraBtn> = policy
            .allowed
            .iter()
            .map(|&shell| AuraBtn {
                id: shell_button_id(shell),
                role: ElementRole::Chip,
                label: shell_display_name(shell, translator),
                active: state.active_shell == shell,
                danger: false,
            })
            .collect();
        draw_button_row(
            canvas,
            palette,
            glass_bg,
            [inner_x, y, inner_w, row_h],
            min_w,
            &shells,
            focused_id,
        );
        y += row_h + ROW_GAP;
    }

    // 5. Workspace Dock Buttons (Files, Apps, Presets, Pelorus, Pair, optional Hub, Disconnect).
    let mut dock = vec![
        AuraBtn {
            id: "modal:files",
            role: ElementRole::Button,
            label: translator.tl("sections.files.title"),
            active: false,
            danger: false,
        },
        AuraBtn {
            id: "modal:apps",
            role: ElementRole::Button,
            label: translator.tl("sections.apps.title"),
            active: false,
            danger: false,
        },
        AuraBtn {
            id: "modal:presets",
            role: ElementRole::Button,
            label: translator.tl("presets.title"),
            active: false,
            danger: false,
        },
        AuraBtn {
            id: "modal:pelorus",
            role: ElementRole::Button,
            label: translator.tl("pelorus.title"),
            active: false,
            danger: false,
        },
        AuraBtn {
            id: "modal:pair",
            role: ElementRole::Button,
            label: "Pair".to_owned(),
            active: false,
            danger: false,
        },
    ];
    if state.snapshot.capabilities.supports_sealskin_hub {
        dock.push(AuraBtn {
            id: "hub:open",
            role: ElementRole::Button,
            label: "Hub".to_owned(),
            active: false,
            danger: false,
        });
    }
    dock.push(AuraBtn {
        id: "disconnect",
        role: ElementRole::Button,
        label: if inner_w < 540.0 {
            "Leave".to_owned()
        } else {
            translator.tl("hub.disconnect")
        },
        active: false,
        danger: true,
    });

    let max_cols = ((inner_w + GAP) / (min_w + GAP)).floor() as usize;
    let dock_cols = if inner_w >= 540.0 {
        dock.len().min(max_cols.max(1))
    } else {
        4.min(max_cols.max(1))
    };
    let dock_rows = dock.len().div_ceil(dock_cols);
    for r in 0..dock_rows {
        if y + row_h > bottom {
            break;
        }
        let start = r * dock_cols;
        let end = (start + dock_cols).min(dock.len());
        draw_button_row(
            canvas,
            palette,
            glass_bg,
            [inner_x, y, inner_w, row_h],
            min_w,
            &dock[start..end],
            focused_id,
        );
        y += row_h + ROW_GAP;
    }

    canvas.end_region();
}

/// Draws the Tier-1 capsule header with brand title, Theme, Translucency, More/Less, and Close.
fn draw_capsule_header(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    focused_id: Option<&str>,
) {
    let min_w = if metrics.touch { TOUCH_HIT_PX } else { 52.0 };
    let narrow_hdr = rect[2] < 430.0;
    let btn_w = if narrow_hdr { min_w.max(52.0) } else { 66.0 };
    let right_w = 4.0 * btn_w + 3.0 * GAP;
    let title_w = (rect[2] - right_w - GAP).max(36.0);

    let title_rect = [rect[0], rect[1], title_w, rect[3]];
    let fg = best_ink(parent_bg, palette);
    let title_str = if title_w >= 120.0 {
        let proto = match state.snapshot.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "WebRTC",
        };
        format!("AURA | {proto}")
    } else {
        "AURA".to_owned()
    };
    let tbox = [
        rect[0] + 4.0,
        rect[1] + 6.0,
        (title_w - 8.0).max(12.0),
        rect[3] - 12.0,
    ];
    let font_sz = 14.0_f32.min(tbox[3]);
    let fitted = fit_text(&title_str, tbox[2], font_sz);
    canvas.text_clipped(tbox, font_sz, fg, TextAlign::Left, &fitted);
    canvas.tag_element(
        "aura_title",
        ElementRole::Label,
        &title_str,
        title_rect,
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );

    let mut bx = rect[0] + rect[2] - right_w;
    let hdr_btns = [
        (
            "theme:toggle",
            if state.theme_dark { "Dark" } else { "Light" },
            false,
        ),
        (
            "translucency:cycle",
            translucency_short(state.translucency),
            false,
        ),
        (
            "drawer:toggle",
            if state.drawer_open { "Less" } else { "More" },
            state.drawer_open,
        ),
        (
            "close_dashboard",
            if btn_w >= 62.0 { "Close" } else { "X" },
            false,
        ),
    ];
    for (id, label, active) in hdr_btns {
        draw_glass_button(
            canvas,
            palette,
            parent_bg,
            GlassButtonParams {
                id,
                role: ElementRole::Button,
                label,
                rect: [bx, rect[1], btn_w, rect[3]],
                active,
                danger: false,
                focused: focused_id == Some(id),
            },
        );
        bx += btn_w + GAP;
    }
}

/// Draws the Connection Health Ring card using `Canvas::progress_ring`.
fn draw_health_ring_card(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = palette.surface_2.blend_over(parent_bg);
    let fg = best_ink(card_bg, palette);
    canvas.rounded_rect(rect, 14.0, palette.surface_2);
    canvas.outline(rect, 14.0, 1.0, palette.border_subtle);

    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps);
    let rtt = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
    let health_frac = if matches!(state.snapshot.status, ConnectionStatus::Connected) {
        (fps / 60.0).clamp(0.15, 1.0)
    } else {
        0.15
    };

    let ring_r = ((rect[3] - 16.0) * 0.5).clamp(12.0, 24.0);
    let ring_cx = rect[0] + 12.0 + ring_r;
    let ring_cy = rect[1] + rect[3] * 0.5;
    let ring_col = status_color(state.snapshot.status, palette);
    canvas.progress_ring(
        [ring_cx, ring_cy],
        ring_r,
        4.0,
        health_frac,
        palette.surface_3,
        ring_col,
    );

    let text_x = ring_cx + ring_r + 10.0;
    let text_w = (rect[0] + rect[2] - text_x - 8.0).max(20.0);
    let fps_text = format!("{fps:.0} FPS");
    let rtt_text = format!("{rtt:.0} ms RTT");

    let top_h = (rect[3] * 0.48).max(12.0);
    let top_box = [text_x, rect[1] + 4.0, text_w, top_h - 4.0];
    let bot_box = [
        text_x,
        rect[1] + top_h,
        text_w,
        (rect[3] - top_h - 4.0).max(10.0),
    ];
    let sz_top = 12.0_f32.min(top_box[3]);
    let sz_bot = 10.0_f32.min(bot_box[3]);
    let fit_top = fit_text(&fps_text, top_box[2], sz_top);
    let fit_bot = fit_text(&rtt_text, bot_box[2], sz_bot);
    canvas.text_clipped(top_box, sz_top, fg, TextAlign::Left, &fit_top);
    canvas.text_clipped(
        bot_box,
        sz_bot,
        palette.text_muted,
        TextAlign::Left,
        &fit_bot,
    );

    canvas.tag_element(
        "aura_health_ring",
        ElementRole::Chart,
        &format!("{fps_text} {rtt_text}"),
        rect,
        false,
        false,
        Some(fg),
        Some(card_bg),
    );
}

/// Draws the 5 quick stream toggle pills (`stream:video` .. `stream:gamepad`).
fn draw_stream_toggles_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
    min_w: f32,
) {
    let state = aura.state;
    let palette = aura.palette;
    let focused_id = aura.focused_id;
    let streams = [
        AuraBtn {
            id: "stream:video",
            role: ElementRole::Toggle,
            label: "Video".to_owned(),
            active: setting_bool(state, ctx, "video_enabled", true),
            danger: false,
        },
        AuraBtn {
            id: "stream:audio",
            role: ElementRole::Toggle,
            label: "Audio".to_owned(),
            active: setting_bool(state, ctx, "audio_enabled", true),
            danger: false,
        },
        AuraBtn {
            id: "stream:microphone",
            role: ElementRole::Toggle,
            label: "Mic".to_owned(),
            active: setting_bool(state, ctx, "microphone_enabled", false),
            danger: false,
        },
        AuraBtn {
            id: "stream:webcam",
            role: ElementRole::Toggle,
            label: "Cam".to_owned(),
            active: setting_bool(state, ctx, "webcam_enabled", false),
            danger: false,
        },
        AuraBtn {
            id: "stream:gamepad",
            role: ElementRole::Toggle,
            label: "Pad".to_owned(),
            active: setting_bool(state, ctx, "gamepad_enabled", true),
            danger: false,
        },
    ];
    draw_button_row(
        canvas, palette, parent_bg, rect, min_w, &streams, focused_id,
    );
}

/// Draws the Tier-2 Slide-Over Drawer with 4 tabs (`Video`, `Display`, `Input`, `Stats`),
/// precedence chips, recording toggle, viewer grants, and live sparkline + transport tiles.
fn draw_tier2_drawer(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4], standalone: bool) {
    let state = aura.state;
    let metrics = aura.metrics;
    let palette = aura.palette;
    let translator = aura.translator;
    let focused_id = aura.focused_id;
    let row_h = if metrics.touch { TOUCH_HIT_PX } else { 36.0 };
    let min_w = if metrics.touch { TOUCH_HIT_PX } else { 52.0 };
    let glass_bg = palette
        .surface_1
        .lerp(palette.surface_2, 0.45)
        .blend_over(palette.bg_canvas);

    canvas.grad_v(rect, 18.0, palette.surface_1, palette.surface_2);
    canvas.outline(rect, 18.0, 1.0, palette.border_strong);

    let pad = if rect[3] < 400.0 { 8.0 } else { PANEL_PAD };
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(min_w);
    let bottom = rect[1] + rect[3] - pad;

    let chrome_h = pad + row_h + ROW_GAP + row_h + ROW_GAP;
    let chrome_rect = [rect[0], rect[1], rect[2], chrome_h.min(rect[3])];
    canvas.begin_region(
        RegionKind::Chrome,
        "Aura Drawer Header and Tabs",
        chrome_rect,
    );

    let mut y = rect[1] + pad;
    draw_drawer_header(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, inner_w, row_h],
        standalone,
    );
    y += row_h + ROW_GAP;

    // 4 Drawer Tabs (tab:0..tab:3).
    let tab_specs = [
        ("tab:0", "Video", "sections.video.title"),
        ("tab:1", "Display", "sections.screen.title"),
        ("tab:2", "Input", "category.input"),
        ("tab:3", "Stats", "sections.stats.title"),
    ];
    let active_tab = state.active_tab % 4;
    let tabs: Vec<AuraBtn> = tab_specs
        .iter()
        .enumerate()
        .map(|(idx, (id, en, key))| AuraBtn {
            id,
            role: ElementRole::Tab,
            label: terse_tab_label(translator, en, key),
            active: idx == active_tab,
            danger: false,
        })
        .collect();
    draw_button_row(
        canvas,
        palette,
        glass_bg,
        [inner_x, y, inner_w, row_h],
        min_w,
        &tabs,
        focused_id,
    );
    y += row_h + ROW_GAP;

    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < row_h {
        return;
    }
    let content_rect = [inner_x, y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "Aura Drawer Content", content_rect);

    match active_tab {
        0 => {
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
            draw_drawer_controls(canvas, aura, glass_bg, content_rect, row_h, &controls);
        }
        1 => {
            let controls: Vec<&'static ControlSpec> = filter_controls(
                Some(ControlCategory::Display),
                "",
                state.snapshot.transport,
                state.snapshot.capabilities,
                false,
            )
            .into_iter()
            .filter(|spec| !matches!(spec.id, "display.fullscreen" | "display.seamless_mode"))
            .collect();
            draw_drawer_controls(canvas, aura, glass_bg, content_rect, row_h, &controls);
        }
        2 => draw_drawer_input_and_grants(canvas, aura, glass_bg, content_rect, row_h),
        _ => draw_drawer_stats(canvas, state, palette, translator, glass_bg, content_rect),
    }

    canvas.end_region();
}

/// Draws the Tier-2 Drawer header with title, Recording toggle, and (when standalone) Back + Close.
fn draw_drawer_header(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    standalone: bool,
) {
    let state = aura.state;
    let metrics = aura.metrics;
    let palette = aura.palette;
    let focused_id = aura.focused_id;
    let show_rec = state.snapshot.capabilities.supports_recording;
    let btn_w = if metrics.touch { 62.0 } else { 64.0 };
    let mut actions: Vec<(&str, ElementRole, &str, bool, bool)> = Vec::new();
    if show_rec {
        actions.push((
            "recording:toggle",
            ElementRole::Toggle,
            if state.recording.active { "REC" } else { "Rec" },
            state.recording.active,
            state.recording.active,
        ));
    }
    if standalone {
        actions.push(("drawer:toggle", ElementRole::Button, "Back", false, false));
        actions.push((
            "close_dashboard",
            ElementRole::Button,
            "Close",
            false,
            false,
        ));
    }

    let right_w = if actions.is_empty() {
        0.0
    } else {
        (actions.len() as f32) * btn_w + ((actions.len() - 1) as f32) * GAP
    };
    let title_w = (rect[2] - right_w - if actions.is_empty() { 0.0 } else { GAP }).max(40.0);
    let title_rect = [rect[0], rect[1], title_w, rect[3]];
    let fg = best_ink(parent_bg, palette);
    let tbox = [
        rect[0] + 4.0,
        rect[1] + 6.0,
        (title_w - 8.0).max(12.0),
        rect[3] - 12.0,
    ];
    let font_sz = 13.0_f32.min(tbox[3]);
    let fitted = fit_text("Controls", tbox[2], font_sz);
    canvas.text_clipped(tbox, font_sz, fg, TextAlign::Left, &fitted);
    canvas.tag_element(
        "aura_drawer_title",
        ElementRole::Label,
        "Controls",
        title_rect,
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );

    let mut bx = rect[0] + rect[2] - right_w;
    for (id, role, label, active, danger) in actions {
        draw_glass_button(
            canvas,
            palette,
            parent_bg,
            GlassButtonParams {
                id,
                role,
                label,
                rect: [bx, rect[1], btn_w, rect[3]],
                active,
                danger,
                focused: focused_id == Some(id),
            },
        );
        bx += btn_w + GAP;
    }
}

/// Draws filtered `CONTROL_CATALOG` rows with terse precedence chips (`USR`/`SRV`/`AUTO`/`DEF`/`LOCK`).
fn draw_drawer_controls(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    row_h: f32,
    specs: &[&'static ControlSpec],
) {
    let state = aura.state;
    let palette = aura.palette;
    let translator = aura.translator;
    let focused_id = aura.focused_id;
    let bottom = rect[1] + rect[3];
    let ctx = conditional_ctx(state);
    let cols: usize = if rect[2] >= 560.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);

    for (idx, spec) in specs.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let y = rect[1] + (row as f32) * (row_h + ROW_GAP);
        if y + row_h > bottom {
            break;
        }
        let x = rect[0] + (col as f32) * (col_w + GAP);
        let item_rect = [x, y, col_w, row_h];
        let id = format!("control:{}", spec.id);
        let focused = focused_id == Some(id.as_str());

        let (val_text, prec_tag, active, locked) = control_row_info(state, &ctx, spec);
        let role = control_role(spec.widget);
        let interactive = !locked && !matches!(spec.widget, ControlWidgetKind::Readout);
        let fill = if active {
            palette.accent_soft.blend_over(palette.surface_2)
        } else {
            palette.surface_2
        };
        let bg_solid = fill.blend_over(parent_bg);
        let fg = best_ink(bg_solid, palette);

        if focused {
            canvas.glow_rect(item_rect, 10.0, palette.focus_halo);
        }
        canvas.rounded_rect(item_rect, 10.0, fill);
        canvas.outline(
            item_rect,
            10.0,
            if focused { 2.0 } else { 1.0 },
            if focused {
                palette.focus_halo
            } else if active {
                palette.accent
            } else {
                palette.border_subtle
            },
        );

        let chip_w = 42.0;
        let val_w = 64.0_f32.min(col_w * 0.25);
        let lbl_w = (col_w - chip_w - val_w - 26.0).max(20.0);
        let raw_lbl = clean_control_label(translator.tl(spec.label_key));

        let lbl_box = [x + 8.0, y + 6.0, lbl_w, row_h - 12.0];
        let val_box = [x + 8.0 + lbl_w + 4.0, y + 6.0, val_w, row_h - 12.0];
        let chip_rect = [
            x + col_w - chip_w - 6.0,
            y + (row_h - 20.0) * 0.5,
            chip_w,
            20.0,
        ];

        let fit_lbl = fit_text(&raw_lbl, lbl_box[2], 11.0);
        let fit_val = fit_text(&val_text, val_box[2], 11.0);
        canvas.text_clipped(lbl_box, 11.0, fg, TextAlign::Left, &fit_lbl);
        canvas.text_clipped(val_box, 11.0, fg, TextAlign::Right, &fit_val);

        // Precedence badge chip.
        let chip_bg = palette.surface_3.blend_over(bg_solid);
        let chip_fg = best_ink(chip_bg, palette);
        canvas.rounded_rect(chip_rect, 6.0, palette.surface_3);
        let chip_txt = [chip_rect[0] + 3.0, chip_rect[1] + 4.0, chip_w - 6.0, 12.0];
        let fit_chip = fit_text(prec_tag, chip_txt[2], 9.0);
        canvas.text_clipped(chip_txt, 9.0, chip_fg, TextAlign::Center, &fit_chip);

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

/// Draws Tab 2 (`Input`) inside the Tier-2 Drawer: Viewer Grants followed by Input controls.
fn draw_drawer_input_and_grants(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    row_h: f32,
) {
    let state = aura.state;
    let palette = aura.palette;
    let focused_id = aura.focused_id;
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    // Viewer Grants first so collaborators are immediately controllable.
    for entry in &state.viewer_grants {
        if y + row_h > bottom {
            break;
        }
        let btn_w = if rect[2] < 360.0 { 58.0 } else { 76.0 };
        let label_w = (rect[2] - btn_w * 2.0 - GAP * 2.0).max(40.0);
        let row_rect = [rect[0], y, label_w, row_h];
        let row_bg = palette.surface_2.blend_over(parent_bg);
        let fg = best_ink(row_bg, palette);
        canvas.rounded_rect(row_rect, 10.0, palette.surface_2);
        let tbox = [
            row_rect[0] + 8.0,
            row_rect[1] + 6.0,
            (label_w - 16.0).max(12.0),
            row_h - 12.0,
        ];
        let fit_name = fit_text(&entry.label, tbox[2], 11.0);
        canvas.text_clipped(tbox, 11.0, fg, TextAlign::Left, &fit_name);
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
        draw_glass_button(
            canvas,
            palette,
            parent_bg,
            GlassButtonParams {
                id: &input_id,
                role: ElementRole::Toggle,
                label: if entry.has_input { "In:ON" } else { "In:OFF" },
                rect: [input_x, y, btn_w, row_h],
                active: entry.has_input,
                danger: false,
                focused: focused_id == Some(input_id.as_str()),
            },
        );

        let pad_id = format!("grant_pad:{}", entry.client_id);
        let pad_x = input_x + btn_w + GAP;
        draw_glass_button(
            canvas,
            palette,
            parent_bg,
            GlassButtonParams {
                id: &pad_id,
                role: ElementRole::Toggle,
                label: if entry.has_pad { "Pad:ON" } else { "Pad:OFF" },
                rect: [pad_x, y, btn_w, row_h],
                active: entry.has_pad,
                danger: false,
                focused: focused_id == Some(pad_id.as_str()),
            },
        );

        y += row_h + ROW_GAP;
    }

    let controls = filter_controls(
        Some(ControlCategory::Input),
        "",
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    );
    draw_drawer_controls(
        canvas,
        aura,
        parent_bg,
        [rect[0], y, rect[2], (bottom - y).max(0.0)],
        row_h,
        &controls,
    );
}

/// Draws Tab 3 (`Stats`) inside the Tier-2 Drawer: live FPS sparkline and WS/WebRTC telemetry tiles.
fn draw_drawer_stats(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    translator: &Translator,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    let chart_h = if rect[3] < 240.0 { 56.0 } else { 78.0 };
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
        let hdr = format!("{fps:.0} FPS | {rtt:.1} ms | {proto}");
        let hbox = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 5.0,
            chart_rect[2] - 20.0,
            15.0,
        ];
        let fit_hdr = fit_text(&hdr, hbox[2], 11.0);
        canvas.text_clipped(hbox, 11.0, fg, TextAlign::Left, &fit_hdr);

        let series = state.telemetry.fps_series();
        let spark_rect = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 22.0,
            (chart_rect[2] - 20.0).max(10.0),
            (chart_h - 30.0).max(12.0),
        ];
        if !series.is_empty() {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(30.0);
            canvas.sparkline(spark_rect, &series, max_fps, palette.accent);
        } else {
            let fallback = [state.snapshot.telemetry.fps.max(1.0)];
            canvas.sparkline(spark_rect, &fallback, 60.0, palette.accent);
        }

        canvas.tag_element(
            "aura_stats_sparkline",
            ElementRole::Chart,
            &hdr,
            chart_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += chart_h + GAP;
    }

    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if rect[2] >= 540.0 {
        4
    } else if rect[2] >= 320.0 {
        2
    } else {
        1
    };
    let tile_h = if rect[3] < 240.0 { 36.0 } else { 42.0 };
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
        let top_box = [tx + 8.0, ty + 3.0, (tile_w - 16.0).max(12.0), 13.0];
        let bot_box = [
            tx + 8.0,
            ty + tile_h - 17.0,
            (tile_w - 16.0).max(12.0),
            13.0,
        ];
        let fit_lbl = fit_text(&lbl, top_box[2], 10.0);
        let fit_val = fit_text(&val, bot_box[2], 11.0);
        canvas.text_clipped(top_box, 10.0, palette.text_muted, TextAlign::Left, &fit_lbl);
        canvas.text_clipped(bot_box, 11.0, fg, TextAlign::Left, &fit_val);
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

/// Parameters describing one 1-click file-driven Preset Bento card.
struct PresetCardParams<'a> {
    id: &'a str,
    label: &'a str,
    subtitle: Option<&'a str>,
    rect: [f32; 4],
    active: bool,
    focused: bool,
}

/// Draws one 1-click file-driven Preset Bento card.
fn draw_preset_card(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    params: PresetCardParams<'_>,
) {
    let PresetCardParams {
        id,
        label,
        subtitle,
        rect,
        active,
        focused,
    } = params;
    let fill = if active {
        palette.accent_soft.blend_over(palette.surface_2)
    } else {
        palette.surface_2
    };
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, palette);

    if focused {
        canvas.glow_rect(rect, 12.0, palette.focus_halo);
    }
    canvas.rounded_rect(rect, 12.0, fill);
    canvas.outline(
        rect,
        12.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            palette.focus_halo
        } else if active {
            palette.accent
        } else {
            palette.border_subtle
        },
    );

    if let Some(sub) = subtitle {
        let top_box = [
            rect[0] + 8.0,
            rect[1] + 6.0,
            (rect[2] - 16.0).max(12.0),
            18.0,
        ];
        let bot_box = [
            rect[0] + 8.0,
            rect[1] + 26.0,
            (rect[2] - 16.0).max(12.0),
            16.0,
        ];
        let fit_top = fit_text(label, top_box[2], 12.0);
        let fit_sub = fit_text(sub, bot_box[2], 10.0);
        canvas.text_clipped(top_box, 12.0, fg, TextAlign::Center, &fit_top);
        canvas.text_clipped(
            bot_box,
            10.0,
            palette.text_muted,
            TextAlign::Center,
            &fit_sub,
        );
    } else {
        let box_rect = [
            rect[0] + 6.0,
            rect[1] + 6.0,
            (rect[2] - 12.0).max(10.0),
            (rect[3] - 12.0).max(10.0),
        ];
        let font_sz = 12.0_f32.min(box_rect[3]);
        let fit_lbl = fit_text(label, box_rect[2], font_sz);
        canvas.text_clipped(box_rect, font_sz, fg, TextAlign::Center, &fit_lbl);
    }

    canvas.tag_element(
        id,
        ElementRole::Card,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters describing one frosted glass button or chip in AURA.
struct GlassButtonParams<'a> {
    id: &'a str,
    role: ElementRole,
    label: &'a str,
    rect: [f32; 4],
    active: bool,
    danger: bool,
    focused: bool,
}

/// Draws a single frosted glass button with WCAG-verified contrast and focus halo.
fn draw_glass_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    params: GlassButtonParams<'_>,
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
    canvas.outline(
        params.rect,
        12.0,
        if params.focused { 2.0 } else { 1.0 },
        if params.focused {
            palette.focus_halo
        } else if params.danger {
            palette.danger
        } else if params.active {
            palette.accent
        } else {
            palette.border_subtle
        },
    );

    let text_rect = [
        params.rect[0] + 6.0,
        params.rect[1] + 5.0,
        (params.rect[2] - 12.0).max(8.0),
        (params.rect[3] - 10.0).max(10.0),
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

/// Entry for a uniform single-row glass button strip.
struct AuraBtn<'a> {
    id: &'a str,
    role: ElementRole,
    label: String,
    active: bool,
    danger: bool,
}

/// Lays out `items` evenly across `rect` with explicit [`GAP`] spacing and zero overlap.
fn draw_button_row(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    parent_bg: Color,
    rect: [f32; 4],
    min_w: f32,
    items: &[AuraBtn<'_>],
    focused_id: Option<&str>,
) {
    if items.is_empty() {
        return;
    }
    let count = items.len();
    let item_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(min_w);
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + GAP);
        if x + item_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        draw_glass_button(
            canvas,
            palette,
            parent_bg,
            GlassButtonParams {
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

/// Formats a terse preset metadata subtitle (`"12M 60fps"`), when bitrate or FPS is specified.
fn preset_subtitle(bitrate_kbps: Option<u32>, fps: Option<u32>) -> Option<String> {
    match (bitrate_kbps, fps) {
        (Some(kbps), Some(f)) => Some(format!("{}M {f}fps", (kbps + 500) / 1000)),
        (Some(kbps), None) => Some(format!("{kbps}kbps")),
        (None, Some(f)) => Some(format!("{f}fps")),
        (None, None) => None,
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

/// Returns a short display label for `pct` translucency.
fn translucency_short(pct: u8) -> &'static str {
    match translucency_tier(pct) {
        Translucency::Opaque => "Solid",
        Translucency::Subtle => "Subtle",
        Translucency::Balanced => "Glass",
        Translucency::Airy => "Airy",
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

/// Picks a concise tab label using English short names or localized `Translator` lookups.
fn terse_tab_label(translator: &Translator, en_short: &str, key: &str) -> String {
    if translator.locale() == Locale::En {
        en_short.to_owned()
    } else {
        translator.tl(key)
    }
}

/// Builds a terse connection health string for the top-center Edge Beacon.
fn idle_beacon_label(state: &UiState) -> String {
    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps);
    let rtt = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
    match state.snapshot.status {
        ConnectionStatus::Connected if fps > 0.5 => format!("{fps:.0}fps {rtt:.0}ms"),
        ConnectionStatus::Connected => "AURA Live".to_owned(),
        ConnectionStatus::Connecting => "Connecting".to_owned(),
        ConnectionStatus::Reconnecting => "Reconnecting".to_owned(),
        ConnectionStatus::Failed => "Offline".to_owned(),
        ConnectionStatus::Disconnected => "AURA Ready".to_owned(),
    }
}

/// Maps connection status to a palette indicator color.
fn status_color(status: ConnectionStatus, palette: &ShellPalette) -> Color {
    match status {
        ConnectionStatus::Connected => palette.success,
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => palette.warning,
        ConnectionStatus::Failed => palette.danger,
        ConnectionStatus::Disconnected => palette.accent,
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

/// Returns `(value_text, precedence_chip, active, locked)` for a drawer control row.
fn control_row_info(
    state: &UiState,
    ctx: &ConditionalContext,
    spec: &ControlSpec,
) -> (String, &'static str, bool, bool) {
    let resolved = spec.setting_key.map(|key| state.settings.resolve(key, ctx));
    let prec = resolved
        .as_ref()
        .map_or(SettingPrecedence::ServerDefault, |r| r.precedence);
    let prec_tag = match prec {
        SettingPrecedence::Locked => "LOCK",
        SettingPrecedence::ExplicitClient => "USR",
        SettingPrecedence::ServerOverride => "SRV",
        SettingPrecedence::Conditional => "AUTO",
        SettingPrecedence::ServerDefault => "DEF",
    };
    let locked = prec == SettingPrecedence::Locked;
    let val = resolved.map(|r| r.value).unwrap_or(Value::Null);

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let on = val.as_bool().unwrap_or(false);
            (
                if on { "ON" } else { "OFF" }.to_owned(),
                prec_tag,
                on,
                locked,
            )
        }
        ControlWidgetKind::Slider { min, unit, .. } => {
            let num = val.as_f64().unwrap_or(min);
            let txt = if unit.is_empty() {
                format!("{num:.0}")
            } else {
                format!("{num:.0}{unit}")
            };
            (txt, prec_tag, false, locked)
        }
        ControlWidgetKind::Select { options } => {
            let txt = val
                .as_str()
                .or_else(|| options.first().copied())
                .unwrap_or("auto")
                .to_owned();
            (txt, prec_tag, false, locked)
        }
        ControlWidgetKind::Action => ("Run".to_owned(), prec_tag, false, locked),
        ControlWidgetKind::TextInput => {
            let txt = val
                .as_str()
                .map(str::to_owned)
                .or_else(|| val.as_i64().map(|n| n.to_string()))
                .unwrap_or_else(|| "auto".to_owned());
            (txt, prec_tag, false, locked)
        }
        ControlWidgetKind::Readout => ("-".to_owned(), prec_tag, false, false),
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
