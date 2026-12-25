/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native-only Session Hub and SealSkin application launcher view.
//!
//! The Session Hub is rendered only on native clients where
//! [`crate::contract::ClientCapabilities::supports_sealskin_hub`] is `true` and is omitted on
//! browser WebAssembly builds. It organizes direct Selkies host bookmarks, SealSkin application
//! catalogs, running session reattachment, and pairing credentials in a strict safe-area 2D grid
//! designed for mouse, touch (`>= 48px` hit targets), keyboard, and 4-way gamepad navigation.

use crate::contract::{ConnectionStatus, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{HubTab, SealSkinAuthKind, UiState};
use crate::theme::{Color, ShellPalette};
use crate::widgets::{contrast_ink, fit_text, palette_for_state};

/// Renders the native Session Hub into `canvas`.
///
/// Returns immediately without drawing when the host does not advertise
/// `capabilities.supports_sealskin_hub`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    if !state.snapshot.capabilities.supports_sealskin_hub {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    canvas.clear(palette.bg_canvas);

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() { 8.0 } else { 14.0 };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let mut cursor_y = safe[1] + if metrics.height <= 420 { 8.0 } else { 12.0 };
    let bottom_limit = safe[1] + safe[3] - if metrics.height <= 420 { 8.0 } else { 12.0 };

    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;
    let connected = matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let inline_shells = can_switch_shell && inner_w >= 680.0;

    // 1. Header bar.
    let header_h = btn_h + 8.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    canvas.begin_region(RegionKind::Chrome, "hub_header", header_rect);

    let header_bg = palette.surface_1.blend_over(palette.bg_canvas);
    draw_panel(canvas, shell, header_rect, 10.0, header_bg);
    canvas.outline(header_rect, 10.0, 1.0, palette.border_subtle);

    let gap = 6.0_f32;
    let btn_y = cursor_y + 4.0;
    let mut right_edge = inner_x + inner_w - 6.0;

    if connected {
        let resume_w = if metrics.is_compact() { 84.0 } else { 96.0 };
        right_edge -= resume_w;
        draw_hub_button(
            canvas,
            &palette,
            shell,
            "hub:resume",
            ElementRole::Button,
            "Resume",
            [right_edge, btn_y, resume_w, btn_h],
            focused_id == Some("hub:resume"),
            false,
            true,
        );
        right_edge -= gap;
    }

    let theme_w = if metrics.is_compact() { 68.0 } else { 76.0 };
    right_edge -= theme_w;
    let theme_label = if state.theme_dark { "Light" } else { "Dark" };
    draw_hub_button(
        canvas,
        &palette,
        shell,
        "theme:toggle",
        ElementRole::Button,
        theme_label,
        [right_edge, btn_y, theme_w, btn_h],
        focused_id == Some("theme:toggle"),
        false,
        false,
    );
    right_edge -= gap;

    let title_w = if inline_shells {
        136.0_f32
    } else {
        (right_edge - (inner_x + 12.0)).max(40.0)
    };
    let title_text = fit_text("SELKIES HUB", title_w, 16.0);
    let _ = canvas.text_clipped(
        [inner_x + 12.0, btn_y, title_w, btn_h],
        16.0,
        palette.text_primary,
        TextAlign::Left,
        &title_text,
    );

    if inline_shells {
        let shell_w = if inner_w >= 900.0 { 88.0 } else { 74.0 };
        let start_x = inner_x + 12.0 + title_w + gap;
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = start_x + (idx as f32) * (shell_w + gap);
            if sx + shell_w > right_edge {
                break;
            }
            let sh_id = format!("shell:{}", sh.as_str());
            draw_hub_button(
                canvas,
                &palette,
                shell,
                &sh_id,
                ElementRole::Chip,
                shell_short_name(sh),
                [sx, btn_y, shell_w, btn_h],
                focused_id == Some(sh_id.as_str()),
                sh == state.active_shell,
                false,
            );
        }
    }

    canvas.end_region();
    cursor_y += header_h + 8.0;

    // Optional dedicated shell switcher strip on narrow viewports.
    if can_switch_shell && !inline_shells && !allowed_shells.is_empty() {
        let strip_h = btn_h;
        let strip_rect = [inner_x, cursor_y, inner_w, strip_h];
        canvas.begin_region(RegionKind::Chrome, "hub_shells", strip_rect);
        let count = allowed_shells.len();
        let sw = (inner_w - gap * ((count.saturating_sub(1)) as f32)) / (count as f32);
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = inner_x + (idx as f32) * (sw + gap);
            let sh_id = format!("shell:{}", sh.as_str());
            draw_hub_button(
                canvas,
                &palette,
                shell,
                &sh_id,
                ElementRole::Chip,
                shell_short_name(sh),
                [sx, cursor_y, sw, strip_h],
                focused_id == Some(sh_id.as_str()),
                sh == state.active_shell,
                false,
            );
        }
        canvas.end_region();
        cursor_y += strip_h + 8.0;
    }

    // 2. Four Hub navigation tabs.
    let tab_h = btn_h;
    let tab_rect = [inner_x, cursor_y, inner_w, tab_h];
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", tab_rect);
    let tabs = [
        (HubTab::DirectHosts, "hub:tab:0", "Direct"),
        (HubTab::SealSkinApps, "hub:tab:1", "Apps"),
        (HubTab::RunningSessions, "hub:tab:2", "Sessions"),
        (HubTab::PairConnect, "hub:tab:3", "Pair"),
    ];
    let tab_w = (inner_w - gap * 3.0) / 4.0;
    for (idx, (tab_kind, tab_id, label)) in tabs.into_iter().enumerate() {
        let tx = inner_x + (idx as f32) * (tab_w + gap);
        draw_hub_button(
            canvas,
            &palette,
            shell,
            tab_id,
            ElementRole::Tab,
            label,
            [tx, cursor_y, tab_w, tab_h],
            focused_id == Some(tab_id),
            state.hub.active_tab == tab_kind,
            false,
        );
    }
    canvas.end_region();
    cursor_y += tab_h + 8.0;

    // 3. Content panel.
    let content_h = (bottom_limit - cursor_y).max(60.0);
    let content_rect = [inner_x, cursor_y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "hub_content", content_rect);

    match state.hub.active_tab {
        HubTab::DirectHosts => {
            draw_direct_hosts(canvas, state, metrics, &palette, content_rect, focused_id);
        }
        HubTab::SealSkinApps => {
            draw_sealskin_apps(canvas, state, metrics, &palette, content_rect, focused_id);
        }
        HubTab::RunningSessions => {
            draw_running_sessions(canvas, state, metrics, &palette, content_rect, focused_id);
        }
        HubTab::PairConnect => {
            draw_pair_connect(canvas, state, metrics, &palette, content_rect, focused_id);
        }
    }

    canvas.end_region();
}

/// Renders saved direct Selkies host cards in a responsive 1- or 2-column grid.
fn draw_direct_hosts(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };

    if state.hub.saved_hosts.is_empty() {
        let surface = palette.surface_1.blend_over(palette.bg_canvas);
        draw_panel(canvas, shell, area, 10.0, surface);
        canvas.outline(area, 10.0, 1.0, palette.border_subtle);
        let msg = fit_text(
            "No saved direct hosts yet. Pair a Selkies server to begin.",
            (area[2] - 24.0).max(0.0),
            13.0,
        );
        let _ = canvas.text_clipped(
            [
                area[0] + 12.0,
                area[1] + 16.0,
                (area[2] - 24.0).max(0.0),
                22.0,
            ],
            13.0,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_hub_button(
            canvas,
            palette,
            shell,
            "modal:pair",
            ElementRole::Button,
            "Pair Host",
            [area[0] + 12.0, area[1] + 48.0, 148.0, btn_h],
            focused_id == Some("modal:pair"),
            false,
            true,
        );
        return;
    }

    let gap = 10.0_f32;
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if area[3] < 240.0 { 84.0 } else { 96.0 };
    let max_rows = ((area[3] + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    for (idx, host) in state.hub.saved_hosts.iter().take(max_cards).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = area[0] + (col as f32) * (col_w + gap);
        let y = area[1] + (row as f32) * (card_h + gap);
        if y + card_h > area[1] + area[3] + 0.5 {
            break;
        }
        let rect = [x, y, col_w, card_h];
        let action_id = format!("hub:connect:{}", host.id);
        let is_focused = focused_id == Some(action_id.as_str());
        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_1)
        } else {
            surface_1
        };
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.glow_rect(rect, 10.0, palette.focus_halo);
        }
        draw_panel(canvas, shell, rect, 10.0, bg);
        canvas.outline(
            rect,
            10.0,
            if is_focused { 2.0 } else { 1.0 },
            if is_focused {
                palette.focus_halo
            } else {
                palette.border_subtle
            },
        );

        let badge = match host.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "RTC",
        };
        let title_str = format!("{} [{}]", host.name, badge);
        let fitted_title = fit_text(&title_str, (col_w - 24.0).max(0.0), 14.0);
        let fitted_url = fit_text(&host.url, (col_w - 24.0).max(0.0), 12.0);
        let status_str = if host.tls_fingerprint.is_some() {
            "TLS pinned | Click to connect"
        } else {
            "Direct Selkies host | Click to connect"
        };
        let fitted_status = fit_text(status_str, (col_w - 24.0).max(0.0), 11.0);

        canvas.tag_element(
            &action_id,
            ElementRole::Card,
            &host.name,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );
        let _ = canvas.text_clipped(
            [x + 12.0, y + 10.0, (col_w - 24.0).max(0.0), 20.0],
            14.0,
            ink,
            TextAlign::Left,
            &fitted_title,
        );
        let _ = canvas.text_clipped(
            [x + 12.0, y + 34.0, (col_w - 24.0).max(0.0), 18.0],
            12.0,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_url,
        );
        let _ = canvas.text_clipped(
            [x + 12.0, y + 56.0, (col_w - 24.0).max(0.0), 16.0],
            11.0,
            palette.text_muted,
            TextAlign::Left,
            &fitted_status,
        );
    }
}

/// Renders the SealSkin application catalog cards and any active launch progress banner.
fn draw_sealskin_apps(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };

    let Some(ws) = state.hub.sealskin.as_ref() else {
        let surface = palette.surface_1.blend_over(palette.bg_canvas);
        draw_panel(canvas, shell, area, 10.0, surface);
        canvas.outline(area, 10.0, 1.0, palette.border_subtle);
        let msg = fit_text(
            "No SealSkin workspace linked. Open Pair to add an Application Key.",
            (area[2] - 24.0).max(0.0),
            13.0,
        );
        let _ = canvas.text_clipped(
            [
                area[0] + 12.0,
                area[1] + 16.0,
                (area[2] - 24.0).max(0.0),
                22.0,
            ],
            13.0,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_hub_button(
            canvas,
            palette,
            shell,
            "hub:tab:3",
            ElementRole::Button,
            "Open Pair",
            [area[0] + 12.0, area[1] + 48.0, 148.0, btn_h],
            focused_id == Some("hub:tab:3"),
            false,
            true,
        );
        return;
    };

    let mut grid_y = area[1];
    if let Some(launch) = ws.active_launch.as_ref() {
        let banner_h = 44.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
        draw_panel(canvas, shell, banner, 8.0, surface_2);
        canvas.outline(banner, 8.0, 1.0, palette.accent);

        let label = format!(
            "Launching {}: {} ({}%)",
            launch.app_name, launch.stage, launch.pct
        );
        let fitted = fit_text(&label, (area[2] - 24.0).max(0.0), 12.0);
        let _ = canvas.text_clipped(
            [
                area[0] + 12.0,
                grid_y + 6.0,
                (area[2] - 24.0).max(0.0),
                18.0,
            ],
            12.0,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );

        let track = [
            area[0] + 12.0,
            grid_y + 28.0,
            (area[2] - 24.0).max(10.0),
            8.0,
        ];
        let track_bg = palette.surface_3.blend_over(palette.bg_canvas);
        canvas.rounded_rect(track, 4.0, track_bg);
        let frac = f32::from(launch.pct.min(100)) / 100.0;
        let fill_w = (track[2] * frac).max(4.0);
        canvas.rounded_rect([track[0], track[1], fill_w, track[3]], 4.0, palette.accent);

        grid_y += banner_h + 8.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = 10.0_f32;
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 600.0 {
        2
    } else {
        1
    };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 200.0 { 76.0 } else { 90.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    for (idx, app) in ws.apps.iter().take(max_cards).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = area[0] + (col as f32) * (col_w + gap);
        let y = grid_y + (row as f32) * (card_h + gap);
        if y + card_h > area[1] + area[3] + 0.5 {
            break;
        }
        let rect = [x, y, col_w, card_h];
        let action_id = format!("hub:launch:{}", app.id);
        let is_focused = focused_id == Some(action_id.as_str());
        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_1)
        } else {
            surface_1
        };
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.glow_rect(rect, 10.0, palette.focus_halo);
        }
        draw_panel(canvas, shell, rect, 10.0, bg);
        canvas.outline(
            rect,
            10.0,
            if is_focused { 2.0 } else { 1.0 },
            if is_focused {
                palette.focus_halo
            } else {
                palette.border_subtle
            },
        );

        let fitted_name = fit_text(&app.name, (col_w - 24.0).max(0.0), 14.0);
        let meta = if app.running_count > 0 {
            format!("{} | {} running", app.category, app.running_count)
        } else {
            format!("{} | Ready", app.category)
        };
        let fitted_meta = fit_text(&meta, (col_w - 24.0).max(0.0), 12.0);

        canvas.tag_element(
            &action_id,
            ElementRole::Card,
            &app.name,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );
        let _ = canvas.text_clipped(
            [x + 12.0, y + 12.0, (col_w - 24.0).max(0.0), 20.0],
            14.0,
            ink,
            TextAlign::Left,
            &fitted_name,
        );
        let _ = canvas.text_clipped(
            [x + 12.0, y + 38.0, (col_w - 24.0).max(0.0), 18.0],
            12.0,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_meta,
        );
    }
}

/// Renders active SealSkin sessions with Reattach and Stop controls.
fn draw_running_sessions(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let running = state
        .hub
        .sealskin
        .as_ref()
        .map(|ws| ws.running.as_slice())
        .unwrap_or(&[]);

    if running.is_empty() {
        let surface = palette.surface_1.blend_over(palette.bg_canvas);
        draw_panel(canvas, shell, area, 10.0, surface);
        canvas.outline(area, 10.0, 1.0, palette.border_subtle);
        let msg = fit_text(
            "No active SealSkin sessions running.",
            (area[2] - 24.0).max(0.0),
            13.0,
        );
        let _ = canvas.text_clipped(
            [
                area[0] + 12.0,
                area[1] + 16.0,
                (area[2] - 24.0).max(0.0),
                22.0,
            ],
            13.0,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let gap = 8.0_f32;
    let row_h = btn_h + 14.0;
    let max_rows = ((area[3] + gap) / (row_h + gap)).floor().max(1.0) as usize;
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    for (idx, sess) in running.iter().take(max_rows).enumerate() {
        let y = area[1] + (idx as f32) * (row_h + gap);
        if y + row_h > area[1] + area[3] + 0.5 {
            break;
        }
        let row_rect = [area[0], y, area[2], row_h];
        draw_panel(canvas, shell, row_rect, 10.0, surface_1);
        canvas.outline(row_rect, 10.0, 1.0, palette.border_subtle);

        let stop_w = if metrics.is_compact() { 68.0 } else { 80.0 };
        let attach_w = if metrics.is_compact() { 78.0 } else { 96.0 };
        let btn_y = y + (row_h - btn_h) * 0.5;
        let stop_x = area[0] + area[2] - 8.0 - stop_w;
        let stop_id = format!("hub:stop:{}", sess.session_id);

        let mut text_right = stop_x - 8.0;
        if sess.can_reattach {
            let attach_x = stop_x - 8.0 - attach_w;
            let attach_id = format!("hub:reattach:{}", sess.session_id);
            draw_hub_button(
                canvas,
                palette,
                shell,
                &attach_id,
                ElementRole::Button,
                "Attach",
                [attach_x, btn_y, attach_w, btn_h],
                focused_id == Some(attach_id.as_str()),
                false,
                true,
            );
            text_right = attach_x - 8.0;
        }

        draw_hub_button(
            canvas,
            palette,
            shell,
            &stop_id,
            ElementRole::Button,
            "Stop",
            [stop_x, btn_y, stop_w, btn_h],
            focused_id == Some(stop_id.as_str()),
            false,
            false,
        );

        let text_w = (text_right - (area[0] + 12.0)).max(40.0);
        let fitted_name = fit_text(&sess.app_name, text_w, 14.0);
        let status_line = format!("{} | {}", sess.status, sess.session_id);
        let fitted_status = fit_text(&status_line, text_w, 11.0);
        let _ = canvas.text_clipped(
            [area[0] + 12.0, y + 10.0, text_w, 20.0],
            14.0,
            palette.text_primary,
            TextAlign::Left,
            &fitted_name,
        );
        let _ = canvas.text_clipped(
            [area[0] + 12.0, y + 32.0, text_w, 16.0],
            11.0,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_status,
        );
    }
}

/// Renders the SealSkin Application Key, Key-File E2EE v2, and QR pairing panel.
fn draw_pair_connect(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 10.0_f32;
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    let (left_rect, right_rect) = if area[2] >= 600.0 {
        let half_w = (area[2] - gap) * 0.5;
        let card_h = area[3].min(200.0);
        (
            [area[0], area[1], half_w, card_h],
            [area[0] + half_w + gap, area[1], half_w, card_h],
        )
    } else {
        let half_h = ((area[3] - gap) * 0.5).clamp(116.0, 170.0);
        (
            [area[0], area[1], area[2], half_h],
            [area[0], area[1] + half_h + gap, area[2], half_h],
        )
    };

    // Card 1: SealSkin Application Key & Key-File E2EE v2 status.
    draw_panel(canvas, shell, left_rect, 10.0, surface_1);
    canvas.outline(left_rect, 10.0, 1.0, palette.border_subtle);
    let (ws_url, auth_label, conn_label) = match state.hub.sealskin.as_ref() {
        Some(ws) => {
            let auth = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => "Auth: Application Key",
                SealSkinAuthKind::KeyFileE2eeV2 => "Auth: Key-File E2EE v2",
            };
            let status = if ws.connected {
                "Status: Linked"
            } else {
                "Status: Offline"
            };
            (ws.server_url.as_str(), auth, status)
        }
        None => (
            "No SealSkin server configured",
            "Auth: Application Key / E2EE v2",
            "Status: Unlinked",
        ),
    };
    let lw = (left_rect[2] - 24.0).max(0.0);
    let _ = canvas.text_clipped(
        [left_rect[0] + 12.0, left_rect[1] + 10.0, lw, 20.0],
        14.0,
        palette.text_primary,
        TextAlign::Left,
        &fit_text("SealSkin Workspace", lw, 14.0),
    );
    let _ = canvas.text_clipped(
        [left_rect[0] + 12.0, left_rect[1] + 34.0, lw, 18.0],
        12.0,
        palette.text_secondary,
        TextAlign::Left,
        &fit_text(ws_url, lw, 12.0),
    );
    if left_rect[3] >= 120.0 {
        let _ = canvas.text_clipped(
            [left_rect[0] + 12.0, left_rect[1] + 54.0, lw, 16.0],
            11.0,
            palette.text_muted,
            TextAlign::Left,
            &fit_text(&format!("{auth_label} | {conn_label}"), lw, 11.0),
        );
    }
    let qr_btn_y = left_rect[1] + left_rect[3] - btn_h - 10.0;
    let qr_btn_w = lw.clamp(120.0, 180.0);
    draw_hub_button(
        canvas,
        palette,
        shell,
        "modal:pair",
        ElementRole::Button,
        "Show Pair QR",
        [left_rect[0] + 12.0, qr_btn_y, qr_btn_w, btn_h],
        focused_id == Some("modal:pair"),
        false,
        true,
    );

    // Card 2: Direct TLS TOFU & Diagnostics.
    if right_rect[1] + right_rect[3] <= area[1] + area[3] + 0.5 {
        draw_panel(canvas, shell, right_rect, 10.0, surface_1);
        canvas.outline(right_rect, 10.0, 1.0, palette.border_subtle);
        let rw = (right_rect[2] - 24.0).max(0.0);
        let _ = canvas.text_clipped(
            [right_rect[0] + 12.0, right_rect[1] + 10.0, rw, 20.0],
            14.0,
            palette.text_primary,
            TextAlign::Left,
            &fit_text("TOFU TLS & Diagnostics", rw, 14.0),
        );
        let _ = canvas.text_clipped(
            [right_rect[0] + 12.0, right_rect[1] + 34.0, rw, 18.0],
            12.0,
            palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Verify pinned TLS fingerprints and inspect transport.",
                rw,
                12.0,
            ),
        );
        let diag_btn_y = right_rect[1] + right_rect[3] - btn_h - 10.0;
        let diag_btn_w = rw.clamp(120.0, 180.0);
        draw_hub_button(
            canvas,
            palette,
            shell,
            "modal:diagnostics",
            ElementRole::Button,
            "Diagnostics",
            [right_rect[0] + 12.0, diag_btn_y, diag_btn_w, btn_h],
            focused_id == Some("modal:diagnostics"),
            false,
            false,
        );
    }
}

/// Short display label for a [`UiShellId`] inside compact Hub headers.
const fn shell_short_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "Vec01",
        UiShellId::Pulse => "Pulse",
    }
}

/// Draws a Hub panel using the active shell's corner geometry.
fn draw_panel(canvas: &mut Canvas, shell: UiShellId, rect: [f32; 4], radius: f32, color: Color) {
    if shell == UiShellId::Vector01 {
        canvas.chamfer_rect(rect, radius.min(8.0), color);
    } else {
        canvas.rounded_rect(rect, radius, color);
    }
}

/// Draws an interactive button inside the Session Hub with WCAG-safe contrast and zero clipping.
#[expect(
    clippy::too_many_arguments,
    reason = "internal Hub button helper keeps tag and paint calls synchronized"
)]
fn draw_hub_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    id: &str,
    role: ElementRole,
    label: &str,
    rect: [f32; 4],
    focused: bool,
    active: bool,
    primary: bool,
) {
    let base = palette.surface_2.blend_over(palette.bg_canvas);
    let fill = if primary {
        palette.accent
    } else if active {
        palette.accent_soft.blend_over(base)
    } else {
        base
    };
    let ink = contrast_ink(fill, palette);
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        8.0
    };

    if focused {
        canvas.glow_rect(rect, radius, palette.focus_halo);
    }
    draw_panel(canvas, shell, rect, radius, fill);
    canvas.outline(
        rect,
        radius,
        if focused { 2.0 } else { 1.0 },
        if focused {
            palette.focus_halo
        } else if active || primary {
            palette.accent
        } else {
            palette.border_subtle
        },
    );

    let font_size = if rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let text_rect = [
        rect[0] + 6.0,
        rect[1] + 4.0,
        (rect[2] - 12.0).max(0.0),
        (rect[3] - 8.0).max(0.0),
    ];
    let fitted = fit_text(label, text_rect[2], font_size);
    canvas.tag_element(id, role, label, rect, focused, true, Some(ink), Some(fill));
    let _ = canvas.text_clipped(text_rect, font_size, ink, TextAlign::Center, &fitted);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{ClientCapabilities, InputOwnership};
    use crate::input::ViewportPreset;
    use crate::state::{
        LaunchProgress, RunningSessionCard, SavedHost, SealSkinAppCard, SealSkinWorkspace,
    };

    fn sample_hub_state(tab: HubTab) -> UiState {
        let mut state = UiState::new();
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::Hub;
        state.hub.active_tab = tab;
        state.hub.saved_hosts = vec![
            SavedHost {
                id: "workstation".to_owned(),
                name: "Linux Workstation".to_owned(),
                url: "https://workstation.lan:8080".to_owned(),
                transport: TransportKind::WebRtc,
                tls_fingerprint: Some("sha256:abcd1234".to_owned()),
                last_connected_ms: Some(1_700_000_000_000),
            },
            SavedHost {
                id: "studio".to_owned(),
                name: "Studio Render Node".to_owned(),
                url: "https://studio.lan:8443".to_owned(),
                transport: TransportKind::WebSockets,
                tls_fingerprint: None,
                last_connected_ms: None,
            },
        ];
        state.hub.sealskin = Some(SealSkinWorkspace {
            server_url: "https://sealskin.example.com".to_owned(),
            auth_kind: SealSkinAuthKind::KeyFileE2eeV2,
            connected: true,
            apps: vec![
                SealSkinAppCard {
                    id: "firefox".to_owned(),
                    name: "Firefox".to_owned(),
                    category: "Browser".to_owned(),
                    running_count: 1,
                },
                SealSkinAppCard {
                    id: "vscode".to_owned(),
                    name: "VS Code".to_owned(),
                    category: "Development".to_owned(),
                    running_count: 0,
                },
            ],
            running: vec![RunningSessionCard {
                session_id: "sess-1".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            }],
            active_launch: Some(LaunchProgress {
                launch_id: "l-1".to_owned(),
                app_name: "VS Code".to_owned(),
                stage: "Allocating GPU".to_owned(),
                pct: 60,
                error: None,
            }),
        });
        state
    }

    #[test]
    fn hub_renders_with_zero_lints_across_all_tabs_and_viewports() {
        for tab in [
            HubTab::DirectHosts,
            HubTab::SealSkinApps,
            HubTab::RunningSessions,
            HubTab::PairConnect,
        ] {
            let state = sample_hub_state(tab);
            for preset in ViewportPreset::ALL {
                let metrics = preset.metrics();
                let mut canvas = Canvas::new_inspect(metrics);
                draw(&mut canvas, &state, &metrics, Some("hub:tab:0"));
                let tree = canvas.into_inspect_tree();
                let lints = tree.lints();
                assert!(
                    lints.is_empty(),
                    "hub tab {tab:?} on {preset:?} emitted lints: {lints:?}"
                );
            }
        }
    }

    #[test]
    fn hub_is_never_drawn_on_web_capabilities() {
        let mut state = sample_hub_state(HubTab::DirectHosts);
        state.snapshot.capabilities = ClientCapabilities::web();
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, None);
        let tree = canvas.into_inspect_tree();
        assert!(tree.elements.is_empty());
        assert!(tree.regions.is_empty());
    }
}
