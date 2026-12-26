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
//!
//! On GPU canvases, elevated cards use [`crate::ui_kit::glass_panel`] with analytic drop shadows,
//! 1px top specular highlights, and subtle ambient magenta/violet/cyan radial glows; on CPU
//! software and inspection canvases, surfaces fall back cleanly to flat antialiased geometry with
//! zero blur or animation passes.

use crate::contract::{ConnectionStatus, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{HubTab, SealSkinAuthKind, UiState};
use crate::theme::{Color, ShellPalette};
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, palette_for_state, tinted_badge_colors,
};

/// Visual styling descriptor for an elevated Hub container or card.
struct HubPanelStyle {
    radius: f32,
    fill_top: Color,
    fill_bot: Color,
    border: Color,
    border_width: f32,
    specular_alpha: u8,
    shadow: Color,
    accent_bar: Option<Color>,
}

/// Interactive button specification for the Session Hub header, tabs, and action cards.
struct HubButtonSpec<'a> {
    id: &'a str,
    role: ElementRole,
    label: &'a str,
    icon: Option<&'a str>,
    rect: [f32; 4],
    focused: bool,
    active: bool,
    primary: bool,
    danger: bool,
}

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

    // Ambient GPU-only console backdrop atmosphere (subtle violet, magenta, and cyan blooms).
    if canvas.is_gpu() {
        let vw = metrics.width as f32;
        let vh = metrics.height as f32;
        let max_dim = vw.max(vh);
        let (a_violet, a_magenta, a_cyan) = if state.theme_dark {
            (38_u8, 30_u8, 28_u8)
        } else {
            (22_u8, 18_u8, 18_u8)
        };
        canvas.radial_glow(
            [vw * 0.16, vh * 0.12],
            max_dim * 0.48,
            Color::rgba(139, 92, 246, a_violet),
        );
        canvas.radial_glow(
            [vw * 0.86, vh * 0.18],
            max_dim * 0.44,
            Color::rgba(236, 72, 153, a_magenta),
        );
        canvas.radial_glow(
            [vw * 0.62, vh * 0.90],
            max_dim * 0.46,
            Color::rgba(34, 211, 238, a_cyan),
        );
        if shell == UiShellId::Vector01 {
            canvas.dot_grid(
                metrics.viewport_rect(),
                24.0,
                palette
                    .accent
                    .with_alpha(if state.theme_dark { 18 } else { 14 }),
            );
        }
    }

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() { 8.0 } else { 16.0 };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let mut cursor_y = safe[1] + if metrics.height <= 420 { 8.0 } else { 12.0 };
    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 28.0 } else { 0.0 };
    let footer_gap = if show_footer { 8.0 } else { 0.0 };
    let bottom_limit =
        safe[1] + safe[3] - if metrics.height <= 420 { 8.0 } else { 12.0 } - footer_h - footer_gap;

    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;
    let connected = matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let inline_shells = can_switch_shell && inner_w >= 720.0;

    // 1. Elevated glass header bar.
    let header_h = btn_h + 12.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    canvas.begin_region(RegionKind::Chrome, "hub_header", header_rect);

    let header_bot = palette.surface_1.blend_over(palette.bg_canvas);
    let header_top = lifted_surface(header_bot, &palette, state.theme_dark);
    draw_hub_panel(
        canvas,
        shell,
        header_rect,
        HubPanelStyle {
            radius: if shell == UiShellId::Vector01 {
                6.0
            } else {
                14.0
            },
            fill_top: header_top,
            fill_bot: header_bot,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: if state.theme_dark { 38 } else { 88 },
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 140 } else { 48 }),
            accent_bar: None,
        },
    );

    let gap = 6.0_f32;
    let btn_y = cursor_y + 6.0;
    let mut right_edge = inner_x + inner_w - 8.0;

    if connected {
        let resume_w = if metrics.is_compact() { 94.0 } else { 108.0 };
        right_edge -= resume_w;
        draw_hub_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:resume",
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [right_edge, btn_y, resume_w, btn_h],
                focused: focused_id == Some("hub:resume"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        right_edge -= gap;
    }

    let theme_w = if metrics.is_compact() { 82.0 } else { 90.0 };
    right_edge -= theme_w;
    let (theme_label, theme_icon) = if state.theme_dark {
        ("Light", icons::ui::SUN)
    } else {
        ("Dark", icons::ui::MOON)
    };
    draw_hub_button(
        canvas,
        &palette,
        shell,
        state.theme_dark,
        HubButtonSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: theme_label,
            icon: Some(theme_icon),
            rect: [right_edge, btn_y, theme_w, btn_h],
            focused: focused_id == Some("theme:toggle"),
            active: false,
            primary: false,
            danger: false,
        },
    );
    right_edge -= gap;

    // Left brand mark: Phosphor monitor badge + bold uppercase SELKIES HUB title.
    let brand_badge = btn_h.min(32.0);
    let brand_x = inner_x + 10.0;
    let brand_y = btn_y + (btn_h - brand_badge) * 0.5;
    let (b_fg, b_bg, b_border) = tinted_badge_colors(palette.accent, header_bot, &palette);
    let badge_r = if shell == UiShellId::Vector01 {
        4.0
    } else {
        8.0
    };
    canvas.rounded_rect([brand_x, brand_y, brand_badge, brand_badge], badge_r, b_bg);
    canvas.outline(
        [brand_x, brand_y, brand_badge, brand_badge],
        badge_r,
        1.0,
        b_border,
    );
    canvas.icon(
        [brand_x, brand_y, brand_badge, brand_badge],
        16.0,
        icons::ui::MONITOR,
        b_fg,
    );

    let title_x = brand_x + brand_badge + 10.0;
    let title_w = if inline_shells {
        132.0_f32
    } else {
        (right_edge - title_x - 4.0).max(40.0)
    };
    let title_sz = if metrics.is_compact() { 14.0 } else { 16.0 };
    let title_text = fit_text_face(Face::Bold, "SELKIES HUB", title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &title_text,
    );

    if inline_shells {
        let shell_w = if inner_w >= 960.0 { 88.0 } else { 74.0 };
        let start_x = title_x + title_w + 10.0;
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
                state.theme_dark,
                HubButtonSpec {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_short_name(sh),
                    icon: None,
                    rect: [sx, btn_y, shell_w, btn_h],
                    focused: focused_id == Some(sh_id.as_str()),
                    active: sh == state.active_shell,
                    primary: false,
                    danger: false,
                },
            );
        }
    }

    canvas.end_region();
    cursor_y += header_h + 10.0;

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
                state.theme_dark,
                HubButtonSpec {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_short_name(sh),
                    icon: None,
                    rect: [sx, cursor_y, sw, strip_h],
                    focused: focused_id == Some(sh_id.as_str()),
                    active: sh == state.active_shell,
                    primary: false,
                    danger: false,
                },
            );
        }
        canvas.end_region();
        cursor_y += strip_h + 10.0;
    }

    // 2. Four Hub navigation tabs with Phosphor icons and active accent underline bar.
    let tab_h = btn_h;
    let tab_rect = [inner_x, cursor_y, inner_w, tab_h];
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", tab_rect);
    let tabs = [
        (
            HubTab::DirectHosts,
            "hub:tab:0",
            "Direct",
            icons::ui::MONITOR,
        ),
        (HubTab::SealSkinApps, "hub:tab:1", "Apps", icons::ui::GRID),
        (
            HubTab::RunningSessions,
            "hub:tab:2",
            "Sessions",
            icons::ui::PLAY,
        ),
        (HubTab::PairConnect, "hub:tab:3", "Pair", icons::ui::QR),
    ];
    let tab_w = (inner_w - gap * 3.0) / 4.0;
    for (idx, (tab_kind, tab_id, label, icon_glyph)) in tabs.into_iter().enumerate() {
        let tx = inner_x + (idx as f32) * (tab_w + gap);
        let active = state.hub.active_tab == tab_kind;
        let show_icon = tab_w >= 86.0;
        draw_hub_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: tab_id,
                role: ElementRole::Tab,
                label,
                icon: if show_icon { Some(icon_glyph) } else { None },
                rect: [tx, cursor_y, tab_w, tab_h],
                focused: focused_id == Some(tab_id),
                active,
                primary: false,
                danger: false,
            },
        );
        if active {
            let bar_w = (tab_w * 0.42).clamp(24.0, 72.0);
            let bar_x = tx + (tab_w - bar_w) * 0.5;
            let bar_y = cursor_y + tab_h - 3.0;
            canvas.rounded_rect([bar_x, bar_y, bar_w, 2.5], 1.25, palette.accent);
        }
    }
    canvas.end_region();
    cursor_y += tab_h + 10.0;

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

    // 4. Optional PromptFont console/keyboard legend footer on roomy viewports.
    if show_footer {
        let footer_rect = [inner_x, bottom_limit + footer_gap, inner_w, footer_h];
        draw_prompt_footer(canvas, state, &palette, footer_rect);
    }
}

/// Renders a subtle PromptFont navigation footer bar across the bottom of the Hub.
fn draw_prompt_footer(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_footer", rect);
    let bg = palette.surface_1.blend_over(palette.bg_canvas);
    let r = if state.active_shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };
    draw_hub_panel(
        canvas,
        state.active_shell,
        rect,
        HubPanelStyle {
            radius: r,
            fill_top: lifted_surface(bg, palette, state.theme_dark),
            fill_bot: bg,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: if state.theme_dark { 22 } else { 54 },
            shadow: Color::TRANSPARENT,
            accent_bar: None,
        },
    );

    let items = [
        (icons::prompt::DPAD, "Navigate"),
        (icons::prompt::A, "Select"),
        (icons::prompt::LB, "Prev Tab"),
        (icons::prompt::RB, "Next Tab"),
        (icons::prompt::B, "Back"),
    ];
    let mut x = rect[0] + 12.0;
    let right_limit = rect[0] + rect[2] - 12.0;
    for (glyph, label) in items {
        let label_w = canvas.measure_text_face(Face::Mono, 11.0, label).0.ceil() + 4.0;
        let item_w = 18.0 + 4.0 + label_w;
        if x + item_w > right_limit {
            break;
        }
        canvas.prompt_glyph(
            [x, rect[1] + (rect[3] - 16.0) * 0.5, 16.0, 16.0],
            14.0,
            glyph,
            palette.text_secondary,
        );
        let _ = canvas.text_clipped_face(
            [x + 20.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
            11.0,
            Face::Mono,
            palette.text_muted,
            TextAlign::Left,
            label,
        );
        x += item_w + 14.0;
    }

    canvas.end_region();
}

/// Renders saved direct Selkies host cards in a responsive 1- or 2-column glass grid.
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
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    if state.hub.saved_hosts.is_empty() {
        draw_hub_panel(
            canvas,
            shell,
            area,
            HubPanelStyle {
                radius: if shell == UiShellId::Vector01 {
                    6.0
                } else {
                    14.0
                },
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 32 } else { 76 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 120 } else { 44 }),
                accent_bar: None,
            },
        );
        let pad_x = 16.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [area[0] + pad_x, area[1] + 16.0, 20.0, 20.0],
            18.0,
            icons::ui::PLUG,
            palette.accent,
        );
        let title = fit_text_face(
            Face::Bold,
            "No Saved Direct Hosts",
            (inner_w - 28.0).max(0.0),
            15.0,
        );
        let _ = canvas.text_clipped_face(
            [
                area[0] + pad_x + 28.0,
                area[1] + 16.0,
                (inner_w - 28.0).max(0.0),
                22.0,
            ],
            15.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &title,
        );
        let msg = fit_text(
            "Pair a Selkies server to save direct WebRTC or WebSockets endpoints.",
            inner_w,
            13.0,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 44.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair Host",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 74.0, 156.0, btn_h],
                focused: focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    }

    let mut grid_y = area[1];
    if area[3] >= 180.0 {
        let count_tag = format!("{} SAVED", state.hub.saved_hosts.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            "DIRECT SELKIES HOSTS",
            Some((&count_tag, palette.text_muted)),
            palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = 12.0_f32;
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 220.0 { 92.0 } else { 108.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);
    let card_radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        14.0
    };

    for (idx, host) in state.hub.saved_hosts.iter().take(max_cards).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = area[0] + (col as f32) * (col_w + gap);
        let y = grid_y + (row as f32) * (card_h + gap);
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
        let fill_top = lifted_surface(bg, palette, state.theme_dark);
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.focus_glow(rect, card_radius, 11.0, palette.focus_halo.with_alpha(150));
        }
        draw_hub_panel(
            canvas,
            shell,
            rect,
            HubPanelStyle {
                radius: card_radius,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_focused {
                    48
                } else if state.theme_dark {
                    32
                } else {
                    80
                },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 132 } else { 44 }),
                accent_bar: if is_focused {
                    Some(palette.focus_halo)
                } else {
                    Some(match host.transport {
                        TransportKind::WebRtc => palette.success,
                        TransportKind::WebSockets => palette.accent,
                    })
                },
            },
        );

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

        let pad_x = 14.0_f32;
        let top_y = y + 12.0;
        let badge_h = 20.0_f32;
        let (transport_label, transport_tint) = match host.transport {
            TransportKind::WebSockets => ("WS", palette.accent),
            TransportKind::WebRtc => ("RTC", palette.success),
        };
        let tr_w = badge_pill_width(canvas, transport_label, badge_h);
        let tls_w = if host.tls_fingerprint.is_some() && col_w >= 330.0 {
            badge_pill_width(canvas, "TLS PINNED", badge_h)
        } else {
            0.0
        };

        let mut badge_right = x + col_w - pad_x;
        if tls_w > 0.0 {
            badge_right -= tls_w;
            let (fg, bbg, border) = tinted_badge_colors(palette.success, bg, palette);
            ui_kit::badge_pill(
                canvas,
                [badge_right, top_y + 1.0, tls_w, badge_h],
                "TLS PINNED",
                fg,
                bbg,
                border,
            );
            badge_right -= 6.0;
        }
        badge_right -= tr_w;
        let (tfg, tbg, tborder) = tinted_badge_colors(transport_tint, bg, palette);
        ui_kit::badge_pill(
            canvas,
            [badge_right, top_y + 1.0, tr_w, badge_h],
            transport_label,
            tfg,
            tbg,
            tborder,
        );

        // Left host monitor icon medallion + bold host name.
        let icon_box = 24.0_f32;
        let (ifg, ibg, iborder) = tinted_badge_colors(transport_tint, bg, palette);
        let ir = if shell == UiShellId::Vector01 {
            4.0
        } else {
            7.0
        };
        canvas.rounded_rect([x + pad_x, top_y, icon_box, icon_box], ir, ibg);
        canvas.outline([x + pad_x, top_y, icon_box, icon_box], ir, 1.0, iborder);
        canvas.icon(
            [x + pad_x, top_y, icon_box, icon_box],
            14.0,
            icons::ui::MONITOR,
            ifg,
        );

        let title_x = x + pad_x + icon_box + 8.0;
        let title_w = (badge_right - title_x - 8.0).max(32.0);
        let fitted_title = fit_text_face(Face::Bold, &host.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y, title_w, 24.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );

        // Monospaced host URL.
        let url_y = top_y + 30.0;
        let url_w = (col_w - pad_x * 2.0).max(0.0);
        let fitted_url = fit_text_face(Face::Mono, &host.url, url_w, 12.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x, url_y, url_w, 18.0],
            12.0,
            Face::Mono,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_url,
        );

        // Bottom metadata row with TLS shield or direct plug icon.
        let foot_y = y + card_h - 26.0;
        let (foot_icon, foot_icon_col, status_str) = if host.tls_fingerprint.is_some() {
            (icons::ui::SHIELD, palette.success, "TLS pinned certificate")
        } else {
            (icons::ui::PLUG, palette.text_muted, "Direct Selkies host")
        };
        canvas.icon(
            [x + pad_x, foot_y + 1.0, 14.0, 14.0],
            13.0,
            foot_icon,
            foot_icon_col,
        );

        let show_cta = col_w >= 260.0;
        let cta_w = if show_cta { 68.0 } else { 0.0 };
        let status_w = (col_w - pad_x * 2.0 - 20.0 - cta_w).max(20.0);
        let fitted_status = fit_text(status_str, status_w, 11.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x + 20.0, foot_y, status_w, 16.0],
            11.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &fitted_status,
        );

        if show_cta {
            let cta_x = x + col_w - pad_x - cta_w;
            let _ = canvas.text_clipped_face(
                [cta_x, foot_y, cta_w - 14.0, 16.0],
                10.0,
                Face::MonoBold,
                if is_focused {
                    ink
                } else {
                    palette.text_secondary
                },
                TextAlign::Right,
                "CONNECT",
            );
            canvas.icon(
                [x + col_w - pad_x - 12.0, foot_y + 1.0, 12.0, 14.0],
                12.0,
                icons::ui::CHEVRON_RIGHT,
                if is_focused { ink } else { palette.text_muted },
            );
        }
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
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    let Some(ws) = state.hub.sealskin.as_ref() else {
        draw_hub_panel(
            canvas,
            shell,
            area,
            HubPanelStyle {
                radius: if shell == UiShellId::Vector01 {
                    6.0
                } else {
                    14.0
                },
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 32 } else { 76 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 120 } else { 44 }),
                accent_bar: None,
            },
        );
        let pad_x = 16.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [area[0] + pad_x, area[1] + 16.0, 20.0, 20.0],
            18.0,
            icons::ui::GRID,
            palette.accent,
        );
        let title = fit_text_face(
            Face::Bold,
            "No SealSkin Workspace Linked",
            (inner_w - 28.0).max(0.0),
            15.0,
        );
        let _ = canvas.text_clipped_face(
            [
                area[0] + pad_x + 28.0,
                area[1] + 16.0,
                (inner_w - 28.0).max(0.0),
                22.0,
            ],
            15.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &title,
        );
        let msg = fit_text(
            "Open Pair to link an Application Key or Key-File E2EE v2 credential.",
            inner_w,
            13.0,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 44.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:tab:3",
                role: ElementRole::Button,
                label: "Open Pair",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 74.0, 156.0, btn_h],
                focused: focused_id == Some("hub:tab:3"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    };

    let mut grid_y = area[1];
    if let Some(launch) = ws.active_launch.as_ref() {
        let banner_h = 52.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
        draw_hub_panel(
            canvas,
            shell,
            banner,
            HubPanelStyle {
                radius: if shell == UiShellId::Vector01 {
                    5.0
                } else {
                    12.0
                },
                fill_top: lifted_surface(surface_2, palette, state.theme_dark),
                fill_bot: surface_2,
                border: palette.accent,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 40 } else { 84 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 112 } else { 40 }),
                accent_bar: Some(palette.accent),
            },
        );

        canvas.icon(
            [area[0] + 12.0, grid_y + 9.0, 16.0, 16.0],
            14.0,
            icons::ui::PLAY,
            palette.accent,
        );
        let pct_str = format!("{}%", launch.pct.min(100));
        let pct_w = 46.0_f32;
        let label = format!("Launching {}: {}", launch.app_name, launch.stage);
        let label_w = (area[2] - 40.0 - pct_w).max(0.0);
        let fitted = fit_text_face(Face::Bold, &label, label_w, 12.0);
        let _ = canvas.text_clipped_face(
            [area[0] + 34.0, grid_y + 8.0, label_w, 18.0],
            12.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 12.0 - pct_w, grid_y + 8.0, pct_w, 18.0],
            12.0,
            Face::MonoBold,
            palette.accent,
            TextAlign::Right,
            &pct_str,
        );

        let track = [
            area[0] + 12.0,
            grid_y + 33.0,
            (area[2] - 24.0).max(10.0),
            8.0,
        ];
        let track_bg = palette.surface_3.blend_over(palette.bg_canvas);
        canvas.rounded_rect(track, 4.0, track_bg);
        let frac = f32::from(launch.pct.min(100)) / 100.0;
        let fill_w = (track[2] * frac).max(6.0);
        if canvas.is_gpu() {
            canvas.grad_h(
                [track[0], track[1], fill_w, track[3]],
                4.0,
                palette.focus_halo,
                palette.accent,
            );
        } else {
            canvas.rounded_rect([track[0], track[1], fill_w, track[3]], 4.0, palette.accent);
        }

        grid_y += banner_h + 10.0;
    }

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 150.0 {
        let auth_tag = match ws.auth_kind {
            SealSkinAuthKind::ApplicationKey => "APP KEY",
            SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
        };
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            "SEALSKIN APPLICATION CATALOG",
            Some((auth_tag, palette.focus_halo)),
            palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = 12.0_f32;
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 600.0 {
        2
    } else {
        1
    };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 200.0 { 82.0 } else { 96.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);
    let card_radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        14.0
    };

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
        let fill_top = lifted_surface(bg, palette, state.theme_dark);
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.focus_glow(rect, card_radius, 11.0, palette.focus_halo.with_alpha(150));
        }
        draw_hub_panel(
            canvas,
            shell,
            rect,
            HubPanelStyle {
                radius: card_radius,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_focused {
                    48
                } else if state.theme_dark {
                    32
                } else {
                    80
                },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 126 } else { 42 }),
                accent_bar: if app.running_count > 0 {
                    Some(palette.success)
                } else if is_focused {
                    Some(palette.focus_halo)
                } else {
                    None
                },
            },
        );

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

        let pad_x = 14.0_f32;
        let top_y = y + 12.0;
        let icon_box = 24.0_f32;
        let app_tint = if app.running_count > 0 {
            palette.success
        } else {
            palette.accent
        };
        let (ifg, ibg, iborder) = tinted_badge_colors(app_tint, bg, palette);
        let ir = if shell == UiShellId::Vector01 {
            4.0
        } else {
            7.0
        };
        canvas.rounded_rect([x + pad_x, top_y, icon_box, icon_box], ir, ibg);
        canvas.outline([x + pad_x, top_y, icon_box, icon_box], ir, 1.0, iborder);
        canvas.icon(
            [x + pad_x, top_y, icon_box, icon_box],
            14.0,
            icons::ui::GRID,
            ifg,
        );

        let badge_h = 20.0_f32;
        let (badge_label, badge_tint) = if app.running_count > 0 {
            ("RUNNING", palette.success)
        } else {
            ("READY", palette.text_muted)
        };
        let badge_w = if col_w >= 210.0 {
            badge_pill_width(canvas, badge_label, badge_h)
        } else {
            0.0
        };
        if badge_w > 0.0 {
            let bx = x + col_w - pad_x - badge_w;
            if app.running_count > 0 {
                let (bfg, bbg, bborder) = tinted_badge_colors(badge_tint, bg, palette);
                ui_kit::badge_pill(
                    canvas,
                    [bx, top_y + 1.0, badge_w, badge_h],
                    badge_label,
                    bfg,
                    bbg,
                    bborder,
                );
            } else {
                let bbg = palette.surface_3.blend_over(palette.bg_canvas);
                ui_kit::badge_pill(
                    canvas,
                    [bx, top_y + 1.0, badge_w, badge_h],
                    badge_label,
                    palette.text_secondary,
                    bbg,
                    palette.border_subtle,
                );
            }
        }

        let title_x = x + pad_x + icon_box + 8.0;
        let title_w = (col_w
            - pad_x * 2.0
            - icon_box
            - 8.0
            - if badge_w > 0.0 { badge_w + 8.0 } else { 0.0 })
        .max(24.0);
        let fitted_name = fit_text_face(Face::Bold, &app.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y, title_w, 24.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_name,
        );

        let meta_y = y + card_h - 28.0;
        let meta = if app.running_count > 0 {
            format!("{} | {} active", app.category, app.running_count)
        } else {
            app.category.clone()
        };
        let meta_w = (col_w - pad_x * 2.0 - 22.0).max(20.0);
        let fitted_meta = fit_text(&meta, meta_w, 12.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x, meta_y, meta_w, 18.0],
            12.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_meta,
        );
        canvas.icon(
            [x + col_w - pad_x - 14.0, meta_y + 1.0, 14.0, 14.0],
            13.0,
            icons::ui::PLAY,
            if is_focused { ink } else { palette.accent },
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
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);
    let running = state
        .hub
        .sealskin
        .as_ref()
        .map(|ws| ws.running.as_slice())
        .unwrap_or(&[]);

    if running.is_empty() {
        draw_hub_panel(
            canvas,
            shell,
            area,
            HubPanelStyle {
                radius: if shell == UiShellId::Vector01 {
                    6.0
                } else {
                    14.0
                },
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 32 } else { 76 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 120 } else { 44 }),
                accent_bar: None,
            },
        );
        let pad_x = 16.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [area[0] + pad_x, area[1] + 16.0, 18.0, 18.0],
            16.0,
            icons::ui::MONITOR,
            palette.text_muted,
        );
        let msg = fit_text(
            "No active SealSkin sessions running.",
            (inner_w - 26.0).max(0.0),
            13.0,
        );
        let _ = canvas.text_clipped_face(
            [
                area[0] + pad_x + 26.0,
                area[1] + 15.0,
                (inner_w - 26.0).max(0.0),
                22.0,
            ],
            13.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let mut list_y = area[1];
    if area[3] >= 160.0 {
        let count_tag = format!("{} ACTIVE", running.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, list_y, (area[2] - 4.0).max(0.0), 18.0],
            "RUNNING SEALSKIN SESSIONS",
            Some((&count_tag, palette.success)),
            palette.text_muted,
        );
        list_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - list_y).max(0.0);
    let gap = 10.0_f32;
    let row_h = btn_h + 20.0;
    let max_rows = ((avail_h + gap) / (row_h + gap)).floor().max(1.0) as usize;
    let row_radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        13.0
    };

    for (idx, sess) in running.iter().take(max_rows).enumerate() {
        let y = list_y + (idx as f32) * (row_h + gap);
        if y + row_h > area[1] + area[3] + 0.5 {
            break;
        }
        let row_rect = [area[0], y, area[2], row_h];
        draw_hub_panel(
            canvas,
            shell,
            row_rect,
            HubPanelStyle {
                radius: row_radius,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 32 } else { 76 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 118 } else { 40 }),
                accent_bar: Some(palette.success),
            },
        );

        let stop_w = if metrics.is_compact() { 76.0 } else { 90.0 };
        let attach_w = if metrics.is_compact() { 88.0 } else { 108.0 };
        let btn_y = y + (row_h - btn_h) * 0.5;
        let stop_x = area[0] + area[2] - 10.0 - stop_w;
        let stop_id = format!("hub:stop:{}", sess.session_id);

        let mut text_right = stop_x - 8.0;
        if sess.can_reattach {
            let attach_x = stop_x - 8.0 - attach_w;
            let attach_id = format!("hub:reattach:{}", sess.session_id);
            draw_hub_button(
                canvas,
                palette,
                shell,
                state.theme_dark,
                HubButtonSpec {
                    id: &attach_id,
                    role: ElementRole::Button,
                    label: "Attach",
                    icon: Some(icons::ui::PLAY),
                    rect: [attach_x, btn_y, attach_w, btn_h],
                    focused: focused_id == Some(attach_id.as_str()),
                    active: false,
                    primary: true,
                    danger: false,
                },
            );
            text_right = attach_x - 8.0;
        }

        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: &stop_id,
                role: ElementRole::Button,
                label: "Stop",
                icon: Some(icons::ui::STOP),
                rect: [stop_x, btn_y, stop_w, btn_h],
                focused: focused_id == Some(stop_id.as_str()),
                active: false,
                primary: false,
                danger: true,
            },
        );

        let icon_box = 28.0_f32;
        let icon_x = area[0] + 14.0;
        let icon_y = y + (row_h - icon_box) * 0.5;
        let (ifg, ibg, iborder) = tinted_badge_colors(palette.success, surface_1, palette);
        let ir = if shell == UiShellId::Vector01 {
            4.0
        } else {
            8.0
        };
        canvas.rounded_rect([icon_x, icon_y, icon_box, icon_box], ir, ibg);
        canvas.outline([icon_x, icon_y, icon_box, icon_box], ir, 1.0, iborder);
        canvas.icon(
            [icon_x, icon_y, icon_box, icon_box],
            15.0,
            icons::ui::PLAY,
            ifg,
        );

        let text_x = icon_x + icon_box + 10.0;
        let avail_text_w = (text_right - text_x).max(40.0);
        let badge_label = sess.status.to_ascii_uppercase();
        let badge_h = 19.0_f32;
        let badge_w = if avail_text_w >= 190.0 {
            badge_pill_width(canvas, &badge_label, badge_h).min(88.0)
        } else {
            0.0
        };
        let name_w = (avail_text_w - if badge_w > 0.0 { badge_w + 8.0 } else { 0.0 }).max(32.0);
        let fitted_name = fit_text_face(Face::Bold, &sess.app_name, name_w, 14.0);
        let _ = canvas.text_clipped_face(
            [text_x, y + 10.0, name_w, 20.0],
            14.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fitted_name,
        );
        if badge_w > 0.0 {
            let (bfg, bbg, bborder) = tinted_badge_colors(palette.success, surface_1, palette);
            let name_drawn_w = canvas
                .measure_text_face(Face::Bold, 14.0, &fitted_name)
                .0
                .min(name_w);
            ui_kit::badge_pill(
                canvas,
                [text_x + name_drawn_w + 8.0, y + 10.0, badge_w, badge_h],
                &badge_label,
                bfg,
                bbg,
                bborder,
            );
        }

        let fitted_id = fit_text_face(Face::Mono, &sess.session_id, avail_text_w, 11.0);
        let _ = canvas.text_clipped_face(
            [text_x, y + 34.0, avail_text_w, 16.0],
            11.0,
            Face::Mono,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_id,
        );
    }
}

/// Renders the SealSkin Application Key, Key-File E2EE v2, and TOFU TLS pairing cards.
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
    let gap = 12.0_f32;
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);
    let card_radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        14.0
    };

    let (left_rect, right_rect) = if area[2] >= 600.0 {
        let half_w = (area[2] - gap) * 0.5;
        let card_h = area[3].min(220.0);
        (
            [area[0], area[1], half_w, card_h],
            [area[0] + half_w + gap, area[1], half_w, card_h],
        )
    } else {
        let half_h = ((area[3] - gap) * 0.5).clamp(116.0, 180.0);
        (
            [area[0], area[1], area[2], half_h],
            [area[0], area[1] + half_h + gap, area[2], half_h],
        )
    };

    // Card 1: SealSkin Application Key & Key-File E2EE v2 status.
    draw_hub_panel(
        canvas,
        shell,
        left_rect,
        HubPanelStyle {
            radius: card_radius,
            fill_top: lifted_surface(surface_1, palette, state.theme_dark),
            fill_bot: surface_1,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: if state.theme_dark { 36 } else { 82 },
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 132 } else { 44 }),
            accent_bar: Some(palette.accent),
        },
    );
    let (ws_url, auth_badge, auth_tint, conn_label, conn_col) = match state.hub.sealskin.as_ref() {
        Some(ws) => {
            let (badge, tint) = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => ("APP KEY", palette.accent),
                SealSkinAuthKind::KeyFileE2eeV2 => ("E2EE V2", palette.focus_halo),
            };
            let (status, scol) = if ws.connected {
                ("Linked workspace", palette.success)
            } else {
                ("Workspace offline", palette.warning)
            };
            (ws.server_url.as_str(), badge, tint, status, scol)
        }
        None => (
            "No SealSkin server configured",
            "UNLINKED",
            palette.text_muted,
            "Ready for Application Key or E2EE v2",
            palette.text_muted,
        ),
    };
    let pad_x = 14.0_f32;
    let lw = (left_rect[2] - pad_x * 2.0).max(0.0);
    let badge_h = 20.0_f32;
    let auth_w = if lw >= 210.0 {
        badge_pill_width(canvas, auth_badge, badge_h)
    } else {
        0.0
    };

    canvas.icon(
        [left_rect[0] + pad_x, left_rect[1] + 13.0, 18.0, 18.0],
        16.0,
        icons::ui::LOCK,
        auth_tint,
    );
    let ltitle_w = (lw - 26.0 - if auth_w > 0.0 { auth_w + 8.0 } else { 0.0 }).max(32.0);
    let _ = canvas.text_clipped_face(
        [
            left_rect[0] + pad_x + 24.0,
            left_rect[1] + 12.0,
            ltitle_w,
            22.0,
        ],
        15.0,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &fit_text_face(Face::Bold, "SealSkin Workspace", ltitle_w, 15.0),
    );
    if auth_w > 0.0 {
        let (bfg, bbg, bborder) = tinted_badge_colors(auth_tint, surface_1, palette);
        ui_kit::badge_pill(
            canvas,
            [
                left_rect[0] + left_rect[2] - pad_x - auth_w,
                left_rect[1] + 12.0,
                auth_w,
                badge_h,
            ],
            auth_badge,
            bfg,
            bbg,
            bborder,
        );
    }

    let _ = canvas.text_clipped_face(
        [left_rect[0] + pad_x, left_rect[1] + 40.0, lw, 18.0],
        12.0,
        Face::Mono,
        palette.text_secondary,
        TextAlign::Left,
        &fit_text_face(Face::Mono, ws_url, lw, 12.0),
    );
    let qr_btn_y = left_rect[1] + left_rect[3] - btn_h - 12.0;
    if qr_btn_y >= left_rect[1] + 82.0 {
        canvas.icon(
            [left_rect[0] + pad_x, left_rect[1] + 63.0, 14.0, 14.0],
            13.0,
            icons::ui::CHECK_CIRCLE,
            conn_col,
        );
        let status_w = (lw - 20.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [
                left_rect[0] + pad_x + 20.0,
                left_rect[1] + 62.0,
                status_w,
                16.0,
            ],
            11.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &fit_text(conn_label, status_w, 11.0),
        );
    }
    if lw >= 296.0 {
        let pair_gap = 8.0_f32;
        let pair_w = ((lw - pair_gap) * 0.5).min(176.0);
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:pair",
                role: ElementRole::Button,
                label: "Connect SealSkin",
                icon: Some(icons::ui::PLUG),
                rect: [left_rect[0] + pad_x, qr_btn_y, pair_w, btn_h],
                focused: focused_id == Some("hub:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair QR",
                icon: Some(icons::ui::QR),
                rect: [
                    left_rect[0] + pad_x + pair_w + pair_gap,
                    qr_btn_y,
                    pair_w,
                    btn_h,
                ],
                focused: focused_id == Some("modal:pair"),
                active: false,
                primary: false,
                danger: false,
            },
        );
    } else {
        let qr_btn_w = lw.clamp(136.0, 196.0);
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Show Pair QR",
                icon: Some(icons::ui::QR),
                rect: [left_rect[0] + pad_x, qr_btn_y, qr_btn_w, btn_h],
                focused: focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
    }

    // Card 2: Direct TLS TOFU & Diagnostics.
    if right_rect[1] + right_rect[3] <= area[1] + area[3] + 0.5 {
        draw_hub_panel(
            canvas,
            shell,
            right_rect,
            HubPanelStyle {
                radius: card_radius,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 36 } else { 82 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 132 } else { 44 }),
                accent_bar: Some(palette.success),
            },
        );
        let rw = (right_rect[2] - pad_x * 2.0).max(0.0);
        let pinned_count = state
            .hub
            .saved_hosts
            .iter()
            .filter(|h| h.tls_fingerprint.is_some())
            .count();
        let tls_badge = if pinned_count > 0 {
            "TLS PINNED"
        } else {
            "TOFU TLS"
        };
        let tls_w = if rw >= 220.0 {
            badge_pill_width(canvas, tls_badge, badge_h)
        } else {
            0.0
        };

        canvas.icon(
            [right_rect[0] + pad_x, right_rect[1] + 13.0, 18.0, 18.0],
            16.0,
            icons::ui::SHIELD,
            palette.success,
        );
        let rtitle_w = (rw - 26.0 - if tls_w > 0.0 { tls_w + 8.0 } else { 0.0 }).max(32.0);
        let _ = canvas.text_clipped_face(
            [
                right_rect[0] + pad_x + 24.0,
                right_rect[1] + 12.0,
                rtitle_w,
                22.0,
            ],
            15.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::Bold, "TOFU TLS & Diagnostics", rtitle_w, 15.0),
        );
        if tls_w > 0.0 {
            let (bfg, bbg, bborder) = tinted_badge_colors(palette.success, surface_1, palette);
            ui_kit::badge_pill(
                canvas,
                [
                    right_rect[0] + right_rect[2] - pad_x - tls_w,
                    right_rect[1] + 12.0,
                    tls_w,
                    badge_h,
                ],
                tls_badge,
                bfg,
                bbg,
                bborder,
            );
        }

        let _ = canvas.text_clipped_face(
            [right_rect[0] + pad_x, right_rect[1] + 40.0, rw, 18.0],
            12.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Verify pinned TLS fingerprints and inspect transport.",
                rw,
                12.0,
            ),
        );
        let diag_btn_y = right_rect[1] + right_rect[3] - btn_h - 12.0;
        if diag_btn_y >= right_rect[1] + 82.0 {
            let fp_preview = state
                .hub
                .saved_hosts
                .iter()
                .find_map(|h| h.tls_fingerprint.as_deref())
                .unwrap_or("No pinned certificate yet");
            let _ = canvas.text_clipped_face(
                [right_rect[0] + pad_x, right_rect[1] + 62.0, rw, 16.0],
                11.0,
                Face::Mono,
                palette.text_muted,
                TextAlign::Left,
                &fit_text_face(Face::Mono, fp_preview, rw, 11.0),
            );
        }
        let diag_btn_w = rw.clamp(136.0, 196.0);
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "modal:diagnostics",
                role: ElementRole::Button,
                label: "Diagnostics",
                icon: Some(icons::ui::TERMINAL),
                rect: [right_rect[0] + pad_x, diag_btn_y, diag_btn_w, btn_h],
                focused: focused_id == Some("modal:diagnostics"),
                active: false,
                primary: false,
                danger: false,
            },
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

/// Computes the slightly brighter top edge tint for a vertical frosted glass panel gradient.
fn lifted_surface(base: Color, palette: &ShellPalette, theme_dark: bool) -> Color {
    if theme_dark {
        palette
            .surface_2
            .blend_over(palette.bg_canvas)
            .lerp(base, 0.35)
    } else {
        Color::WHITE.lerp(base, 0.65)
    }
}

/// Draws a Hub panel using [`ui_kit::glass_panel`] on GPU, [`ui_kit::chamfer_panel`] on Vector-01,
/// and a clean flat antialiased fallback on CPU software surfaces.
fn draw_hub_panel(canvas: &mut Canvas, shell: UiShellId, rect: [f32; 4], style: HubPanelStyle) {
    if shell == UiShellId::Vector01 {
        let cut = style.radius.min(8.0);
        if canvas.is_gpu() && style.shadow.a > 0 {
            canvas.shadow(rect, cut, 14.0, 5.0, style.shadow);
        }
        ui_kit::chamfer_panel(
            canvas,
            rect,
            cut,
            style.fill_bot,
            style.border,
            style.accent_bar,
        );
        if style.border_width > 1.0 && style.border.a > 0 {
            canvas.chamfer_outline(rect, cut, style.border_width, style.border);
        }
        return;
    }

    if canvas.is_gpu() {
        ui_kit::glass_panel(
            canvas,
            rect,
            style.radius,
            style.fill_top,
            style.fill_bot,
            style.border,
            style.specular_alpha,
            style.shadow,
        );
        if style.border_width > 1.0 && style.border.a > 0 {
            canvas.outline(rect, style.radius, style.border_width, style.border);
        }
    } else {
        canvas.rounded_rect(rect, style.radius, style.fill_bot);
        if style.specular_alpha > 0 {
            let inset = style.radius.clamp(2.0, rect[2] * 0.25);
            let line_w = (rect[2] - inset * 2.0).max(0.0);
            if line_w > 1.0 {
                canvas.hairline_h(
                    rect[0] + inset,
                    rect[1] + 1.0,
                    line_w,
                    Color::rgba(255, 255, 255, style.specular_alpha / 2),
                );
            }
        }
        if style.border.a > 0 {
            canvas.outline(rect, style.radius, style.border_width, style.border);
        }
    }
}

/// Draws an interactive button inside the Session Hub with optional Phosphor icon, focus halo,
/// WCAG-safe contrast, and zero text clipping.
fn draw_hub_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    theme_dark: bool,
    spec: HubButtonSpec<'_>,
) {
    let base = palette.surface_2.blend_over(palette.bg_canvas);
    let fill = if spec.primary {
        palette.accent
    } else if spec.active {
        palette.accent_soft.blend_over(base)
    } else if spec.danger {
        palette.danger.with_alpha(30).blend_over(base)
    } else {
        base
    };
    let fill_top = if spec.primary {
        fill.lerp(Color::WHITE, 0.14)
    } else if theme_dark {
        fill.lerp(Color::WHITE, 0.06)
    } else {
        Color::WHITE.lerp(fill, 0.72)
    };
    let ink = contrast_ink(fill, palette);
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };

    if spec.focused {
        canvas.focus_glow(spec.rect, radius, 9.0, palette.focus_halo.with_alpha(150));
    }
    let border = if spec.focused {
        palette.focus_halo
    } else if spec.active || spec.primary {
        palette.accent
    } else if spec.danger {
        palette.danger.with_alpha(128)
    } else {
        palette.border_subtle
    };
    draw_hub_panel(
        canvas,
        shell,
        spec.rect,
        HubPanelStyle {
            radius,
            fill_top,
            fill_bot: fill,
            border,
            border_width: if spec.focused { 2.0 } else { 1.0 },
            specular_alpha: if spec.primary { 54 } else { 26 },
            shadow: if spec.primary {
                Color::rgba(0, 0, 0, if theme_dark { 116 } else { 48 })
            } else {
                Color::rgba(0, 0, 0, if theme_dark { 64 } else { 26 })
            },
            accent_bar: None,
        },
    );

    let font_size: f32 = if spec.rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let face = if spec.primary || spec.active || spec.focused {
        Face::Bold
    } else {
        Face::Regular
    };

    canvas.tag_element(
        spec.id,
        spec.role,
        spec.label,
        spec.rect,
        spec.focused,
        true,
        Some(ink),
        Some(fill),
    );

    let pad_x = 8.0_f32;
    let inner_w = (spec.rect[2] - pad_x * 2.0).max(0.0);
    if let Some(glyph) = spec.icon
        && inner_w >= 54.0
    {
        let icon_sz = (font_size + 2.0).min(15.0);
        let icon_gap = 6.0_f32;
        let max_text_w = (inner_w - icon_sz - icon_gap).max(0.0);
        let fitted = fit_text_face(face, spec.label, max_text_w, font_size);
        let text_w = canvas.measure_text_face(face, font_size, &fitted).0;
        let group_w = icon_sz + icon_gap + text_w;
        let start_x = spec.rect[0] + (spec.rect[2] - group_w) * 0.5;
        let icon_color =
            if spec.danger && !spec.primary && palette.danger.contrast_ratio(fill) >= 3.0 {
                palette.danger
            } else {
                ink
            };
        canvas.icon(
            [
                start_x,
                spec.rect[1] + (spec.rect[3] - icon_sz) * 0.5,
                icon_sz,
                icon_sz,
            ],
            icon_sz,
            glyph,
            icon_color,
        );
        let text_rect = [
            start_x + icon_sz + icon_gap,
            spec.rect[1] + 4.0,
            text_w.min(max_text_w).max(1.0),
            (spec.rect[3] - 8.0).max(0.0),
        ];
        let _ = canvas.text_clipped_face(text_rect, font_size, face, ink, TextAlign::Left, &fitted);
    } else {
        let text_rect = [
            spec.rect[0] + pad_x,
            spec.rect[1] + 4.0,
            inner_w,
            (spec.rect[3] - 8.0).max(0.0),
        ];
        let fitted = fit_text_face(face, spec.label, text_rect[2], font_size);
        let _ =
            canvas.text_clipped_face(text_rect, font_size, face, ink, TextAlign::Center, &fitted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, InputOwnership, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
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
    fn hub_renders_with_zero_lints_and_full_gamepad_reachability_across_tabs_and_viewports() {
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

                // GPU canvas emits glass panels, drop shadows, and ambient radial glows.
                let mut gpu = Canvas::new_gpu(metrics);
                draw(&mut gpu, &state, &metrics, Some("hub:tab:0"));
                let frame = gpu.into_gpu_frame().expect("gpu frame");
                assert!(!frame.is_empty());

                // 100% 4-way gamepad reachability across every interactive Hub control.
                let mut rt = SelkiesUi::new(state.clone(), metrics);
                let nav = rt.audit_nav();
                assert_eq!(
                    nav.reachable, nav.total_interactive,
                    "hub tab {tab:?} on {preset:?} unreachable elements: {nav:?}"
                );
                assert!(
                    nav.mouse_only.is_empty(),
                    "hub tab {tab:?} on {preset:?} mouse-only: {:?}",
                    nav.mouse_only
                );
                assert!(
                    nav.dead_ends.is_empty(),
                    "hub tab {tab:?} on {preset:?} dead-ends: {:?}",
                    nav.dead_ends
                );
                assert_eq!(
                    nav.direction_mismatches, 0,
                    "hub tab {tab:?} on {preset:?} direction mismatches: {nav:?}"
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

    #[test]
    fn hub_omits_shell_switcher_when_shell_policy_is_locked() {
        let mut state = sample_hub_state(HubTab::DirectHosts);
        state.shell_policy = ShellPolicy::locked(UiShellId::Pulse);
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, Some("hub:tab:0"));
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        assert!(
            tree.elements.iter().all(|el| !el.id.starts_with("shell:")),
            "locked shell policy must suppress all shell:* switcher buttons"
        );
    }
}
