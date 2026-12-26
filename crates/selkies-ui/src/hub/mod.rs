/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native-only Session Hub and SealSkin application launcher view.
//!
//! The Session Hub is rendered only on native clients where
//! [`crate::contract::ClientCapabilities::supports_sealskin_hub`] is `true` and is omitted on
//! browser WebAssembly builds. It unifies all four Selkies visual themes (`TACTILE`, `AURA`,
//! `VECTOR-01`, and `PULSE`) with SealSkin's web home launcher model: live 16:9 running-session
//! desktop preview thumbnails, uploaded application logos, hardware/URL capability chips, live
//! search and URL filtering, inline launch progress bars, and integrated native desktop CSD window
//! controls inside the Hub header.
//!
//! On GPU canvases, cards animate via smooth springs (`hub_transition`, `hub_tab_indicator`, and
//! per-card hover elevation), analytic shadows, ambient radial blooms, and mipmapped RGBA8
//! textures. On CPU software and inspection canvases, surfaces fall back cleanly to flat
//! antialiased geometry and bilinear RGBA8 fallback thumbnails with zero blur passes.

mod aura;
mod pulse;
mod tactile;
mod vector01;

use crate::contract::UiShellId;
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{SealSkinAppCard, SealSkinAuthKind, UiState};
use crate::theme::{Color, ShellPalette};
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, tinted_badge_colors,
};

/// Theme-specific visual DNA parameters applied across every panel, card, and button in the Hub.
#[derive(Clone, Copy)]
pub(super) struct HubThemeStyle {
    pub(super) panel_radius: f32,
    pub(super) btn_radius: f32,
    pub(super) chamfer: f32,
    pub(super) specular_alpha: u8,
    pub(super) shadow_alpha: u8,
    pub(super) recessed_bevel: bool,
    pub(super) neon_stage: bool,
}

impl HubThemeStyle {
    /// Derives unmistakable visual styling parameters for `shell` and `theme_dark`.
    pub(super) const fn for_shell(shell: UiShellId, theme_dark: bool) -> Self {
        match shell {
            UiShellId::Tactile => tactile::theme_style(theme_dark),
            UiShellId::Aura => aura::theme_style(theme_dark),
            UiShellId::Vector01 => vector01::theme_style(theme_dark),
            UiShellId::Pulse => pulse::theme_style(theme_dark),
        }
    }
}

/// Visual styling descriptor for an elevated Hub container or card.
pub(super) struct HubPanelStyle {
    pub(super) radius: f32,
    pub(super) chamfer: f32,
    pub(super) fill_top: Color,
    pub(super) fill_bot: Color,
    pub(super) border: Color,
    pub(super) border_width: f32,
    pub(super) specular_alpha: u8,
    pub(super) shadow: Color,
    pub(super) accent_bar: Option<Color>,
    pub(super) recessed_bevel: bool,
}

/// Interactive button specification for the Session Hub header, tabs, and action cards.
pub(super) struct HubButtonSpec<'a> {
    pub(super) id: &'a str,
    pub(super) role: ElementRole,
    pub(super) label: &'a str,
    pub(super) icon: Option<&'a str>,
    pub(super) rect: [f32; 4],
    pub(super) focused: bool,
    pub(super) active: bool,
    pub(super) primary: bool,
    pub(super) danger: bool,
}

/// Window CSD button kind rendered at the far right of the Hub header on windowed desktop builds.
#[derive(Clone, Copy)]
pub(super) enum CsdKind {
    Minimize,
    Maximize,
    Close,
}

/// Returns `true` when `query` looks like a direct web URL or hostname (matching SealSkin home UI).
pub(crate) fn looks_like_url(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return lower.len() > 8;
    }
    if let Some((host, _)) = trimmed.split_once('/') {
        host.contains('.') && host.len() >= 4 && !host.starts_with('.') && !host.ends_with('.')
    } else {
        trimmed.contains('.')
            && trimmed.len() >= 4
            && !trimmed.starts_with('.')
            && !trimmed.ends_with('.')
    }
}

/// Filters `apps` by `query`, preferring `url_support` apps when `query` looks like a URL.
pub(super) fn filter_sealskin_apps<'a>(
    apps: &'a [SealSkinAppCard],
    query: &str,
) -> (Vec<&'a SealSkinAppCard>, bool) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (apps.iter().collect(), false);
    }
    if looks_like_url(trimmed) {
        let url_apps: Vec<&SealSkinAppCard> = apps.iter().filter(|a| a.url_support).collect();
        if !url_apps.is_empty() {
            return (url_apps, true);
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let matched = apps
        .iter()
        .filter(|app| {
            app.name.to_ascii_lowercase().contains(&lower)
                || app.category.to_ascii_lowercase().contains(&lower)
                || app.id.to_ascii_lowercase().contains(&lower)
        })
        .collect();
    (matched, looks_like_url(trimmed))
}

/// Renders the native Session Hub into `canvas` by dispatching to the active theme submodule.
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

    match state.active_shell {
        UiShellId::Tactile => tactile::draw(canvas, state, metrics, focused_id),
        UiShellId::Aura => aura::draw(canvas, state, metrics, focused_id),
        UiShellId::Vector01 => vector01::draw(canvas, state, metrics, focused_id),
        UiShellId::Pulse => pulse::draw(canvas, state, metrics, focused_id),
    }
}

/// Draws the theme-adapted Selkies Hub brand medallion in the header.
pub(super) fn draw_brand_medallion(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    header_bg: Color,
    rect: [f32; 4],
) {
    let (b_fg, b_bg, b_border) = tinted_badge_colors(palette.accent, header_bg, palette);
    match shell {
        UiShellId::Vector01 => {
            canvas.chamfer_rect(rect, 5.0, b_bg);
            canvas.chamfer_outline(rect, 5.0, 1.0, b_border);
            canvas.icon(rect, 15.0, icons::ui::MONITOR, b_fg);
        }
        UiShellId::Pulse => {
            ui_kit::draw_selkies_mark(
                canvas,
                rect,
                palette.accent,
                palette.focus_halo,
                Color::WHITE,
            );
        }
        UiShellId::Aura => {
            ui_kit::draw_selkies_mark(
                canvas,
                rect,
                palette.focus_halo,
                palette.accent,
                contrast_ink(palette.accent, palette),
            );
        }
        UiShellId::Tactile => {
            canvas.rounded_rect(rect, 7.0, b_bg);
            canvas.outline(rect, 7.0, 1.0, b_border);
            canvas.icon(rect, 16.0, icons::ui::MONITOR, b_fg);
        }
    }
}

/// Renders an integrated native desktop CSD window button (Minimize, Maximize, or Close).
pub(super) fn draw_csd_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    theme_dark: bool,
    rect: [f32; 4],
    kind: CsdKind,
    focused: bool,
) {
    let (id, label, is_close) = match kind {
        CsdKind::Minimize => ("hub:win_min", "Minimize Window", false),
        CsdKind::Maximize => ("hub:win_max", "Maximize Window", false),
        CsdKind::Close => ("hub:win_close", "Close Window", true),
    };
    let base = palette.surface_2.blend_over(palette.bg_canvas);
    let fill = if is_close && focused {
        palette.danger
    } else if is_close {
        palette.danger.with_alpha(34).blend_over(base)
    } else if focused {
        palette.accent_soft.blend_over(base)
    } else {
        base
    };
    let ink = contrast_ink(fill, palette);
    let theme_style = HubThemeStyle::for_shell(shell, theme_dark);
    let r = theme_style.btn_radius.min(8.0);
    let border = if focused {
        palette.focus_halo
    } else if is_close {
        palette.danger.with_alpha(128)
    } else {
        palette.border_subtle
    };

    if focused {
        canvas.focus_glow(
            rect,
            r,
            8.0,
            if is_close {
                palette.danger.with_alpha(150)
            } else {
                palette.focus_halo.with_alpha(150)
            },
        );
    }

    draw_hub_panel(
        canvas,
        shell,
        rect,
        HubPanelStyle {
            radius: r,
            chamfer: theme_style.chamfer.min(5.0),
            fill_top: lifted_surface(fill, palette, theme_dark),
            fill_bot: fill,
            border,
            border_width: if focused { 2.0 } else { 1.0 },
            specular_alpha: 24,
            shadow: Color::TRANSPARENT,
            accent_bar: None,
            recessed_bevel: theme_style.recessed_bevel,
        },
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

    match kind {
        CsdKind::Minimize => {
            let bar_w = 10.0_f32.min(rect[2] - 8.0).max(4.0);
            let bx = rect[0] + (rect[2] - bar_w) * 0.5;
            let by = rect[1] + rect[3] * 0.5 + 2.0;
            canvas.rounded_rect([bx, by, bar_w, 1.8], 0.9, ink);
        }
        CsdKind::Maximize => {
            canvas.icon(rect, 13.0, icons::ui::FULLSCREEN, ink);
        }
        CsdKind::Close => {
            let icon_col = if !focused && palette.danger.contrast_ratio(fill) >= 4.5 {
                palette.danger
            } else {
                ink
            };
            canvas.icon(rect, 13.0, icons::ui::CLOSE, icon_col);
        }
    }
}

/// Renders a subtle PromptFont navigation footer bar across the bottom of the Hub.
pub(super) fn draw_prompt_footer(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_footer", rect);
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let bg = palette.surface_1.blend_over(palette.bg_canvas);
    draw_hub_panel(
        canvas,
        shell,
        rect,
        HubPanelStyle {
            radius: theme_style.btn_radius,
            chamfer: theme_style.chamfer.min(5.0),
            fill_top: lifted_surface(bg, palette, state.theme_dark),
            fill_bot: bg,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: if state.theme_dark { 22 } else { 54 },
            shadow: Color::TRANSPARENT,
            accent_bar: None,
            recessed_bevel: theme_style.recessed_bevel,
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

    // Theme DNA indicator tag on the far right of the footer.
    let theme_tag = match shell {
        UiShellId::Tactile => "TACTILE CONSOLE",
        UiShellId::Aura => "AURA GLASS",
        UiShellId::Vector01 => "VEC-01 HUD",
        UiShellId::Pulse => "PULSE STAGE",
    };
    let tag_w = canvas.measure_text_face(Face::MonoBold, 10.0, theme_tag).0 + 8.0;
    if right_limit - x >= tag_w + 12.0 {
        let _ = canvas.text_clipped_face(
            [right_limit - tag_w, rect[1] + 2.0, tag_w, rect[3] - 4.0],
            10.0,
            Face::MonoBold,
            palette.text_muted,
            TextAlign::Right,
            theme_tag,
        );
    }

    canvas.end_region();
}

/// Renders a SealSkin application's uploaded RGBA8 logo (GPU texture + CPU fallback) or a themed
/// Phosphor icon badge while loading.
pub(super) fn draw_app_logo_or_badge(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    shell: UiShellId,
    card_bg: Color,
    app: &SealSkinAppCard,
    rect: [f32; 4],
) {
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let r = theme_style.btn_radius.min(10.0);
    if let Some((tex_id, img)) = state.hub_app_logo(&app.id) {
        let backing = palette.surface_3.blend_over(palette.bg_canvas);
        if theme_style.chamfer > 0.0 {
            canvas.chamfer_rect(rect, 5.0, backing);
        } else {
            canvas.rounded_rect(rect, r, backing);
        }
        canvas.image_rgba(
            rect,
            tex_id,
            r,
            theme_style.chamfer.min(5.0),
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            false,
        );
        if theme_style.chamfer > 0.0 {
            canvas.chamfer_outline(rect, 5.0, 1.0, palette.border_subtle);
        } else {
            canvas.outline(rect, r, 1.0, palette.border_subtle);
        }
        return;
    }

    let app_tint = if app.running_count > 0 {
        palette.success
    } else if app.url_support {
        palette.accent
    } else {
        palette.focus_halo
    };
    let (ifg, ibg, iborder) = tinted_badge_colors(app_tint, card_bg, palette);
    if theme_style.chamfer > 0.0 {
        canvas.chamfer_rect(rect, 5.0, ibg);
        canvas.chamfer_outline(rect, 5.0, 1.0, iborder);
    } else {
        canvas.rounded_rect(rect, r, ibg);
        canvas.outline(rect, r, 1.0, iborder);
    }
    let glyph = if app.category.eq_ignore_ascii_case("browser") || app.url_support {
        icons::ui::MONITOR
    } else if app.category.eq_ignore_ascii_case("gaming") {
        icons::ui::GAMEPAD
    } else if app.category.eq_ignore_ascii_case("development") {
        icons::ui::TERMINAL
    } else {
        icons::ui::GRID
    };
    canvas.icon(rect, (rect[3] * 0.52).clamp(14.0, 20.0), glyph, ifg);
}

/// Draws a live container launch progress track with gradient fill.
pub(super) fn draw_launch_progress_bar(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    track: [f32; 4],
    pct: u8,
) {
    let r = track[3] * 0.5;
    let track_bg = palette.surface_3.blend_over(palette.bg_canvas);
    canvas.rounded_rect(track, r, track_bg);
    let frac = f32::from(pct.min(100)) / 100.0;
    let fill_w = (track[2] * frac).max(6.0).min(track[2]);
    if canvas.is_gpu() {
        canvas.grad_h(
            [track[0], track[1], fill_w, track[3]],
            r,
            palette.focus_halo,
            palette.accent,
        );
    } else {
        canvas.rounded_rect([track[0], track[1], fill_w, track[3]], r, palette.accent);
    }
}

/// Draws an illuminated emerald/amber LED indicator dot with subtle GPU radial glow halo.
pub(super) fn draw_live_led_dot(
    canvas: &mut Canvas,
    center: [f32; 2],
    color: Color,
    state: &UiState,
) {
    if canvas.is_gpu() {
        let pulse = 0.78 + 0.22 * (state.motion.pulse_secs * 3.0).sin();
        let halo_a = (150.0 * pulse).round().clamp(0.0, 255.0) as u8;
        canvas.radial_glow(center, 9.0, color.with_alpha(halo_a));
    }
    canvas.circle(center, 3.6, color);
}

/// Renders the SealSkin Application Key, Key-File E2EE v2, and TOFU TLS pairing cards.
pub(super) fn draw_pair_connect(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let gap = if shell == UiShellId::Aura { 14.0 } else { 12.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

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
            radius: theme_style.panel_radius,
            chamfer: theme_style.chamfer,
            fill_top: lifted_surface(surface_1, palette, state.theme_dark),
            fill_bot: surface_1,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: theme_style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
            accent_bar: Some(palette.accent),
            recessed_bevel: theme_style.recessed_bevel,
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
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: Some(palette.success),
                recessed_bevel: theme_style.recessed_bevel,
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

/// Computes the slightly brighter top edge tint for a vertical frosted glass panel gradient.
pub(super) fn lifted_surface(base: Color, palette: &ShellPalette, theme_dark: bool) -> Color {
    if theme_dark {
        palette
            .surface_2
            .blend_over(palette.bg_canvas)
            .lerp(base, 0.35)
    } else {
        Color::WHITE.lerp(base, 0.65)
    }
}

/// Draws a Hub panel using each shell's unmistakable visual grammar: chamfered HUD on Vector-01,
/// machined bevels + left hardware rail on Tactile, frosted glass on Aura, and dark spotlight
/// elevation on Pulse.
pub(super) fn draw_hub_panel(
    canvas: &mut Canvas,
    shell: UiShellId,
    rect: [f32; 4],
    style: HubPanelStyle,
) {
    if shell == UiShellId::Vector01 || style.chamfer > 0.0 {
        let cut = style.chamfer.max(style.radius.min(7.0));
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

    // Tactile machined rail accent and recessed bottom bevel lip.
    if style.recessed_bevel {
        let inset = style.radius.clamp(3.0, rect[2] * 0.25);
        let line_w = (rect[2] - inset * 2.0).max(0.0);
        if line_w > 2.0 {
            canvas.hairline_h(
                rect[0] + inset,
                rect[1] + rect[3] - 1.5,
                line_w,
                Color::rgba(0, 0, 0, 72),
            );
        }
        if let Some(bar_col) = style.accent_bar
            && bar_col.a > 0
            && rect[3] >= 28.0
        {
            let pad_y = (style.radius * 0.75).clamp(4.0, rect[3] * 0.3);
            let bar_h = (rect[3] - pad_y * 2.0).max(4.0);
            canvas.rounded_rect([rect[0] + 2.0, rect[1] + pad_y, 3.0, bar_h], 1.5, bar_col);
        }
    }
}

/// Draws an interactive button inside the Session Hub with optional Phosphor icon, focus halo,
/// theme-matched styling, WCAG-safe contrast, and zero text clipping.
pub(super) fn draw_hub_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    theme_dark: bool,
    spec: HubButtonSpec<'_>,
) {
    let theme_style = HubThemeStyle::for_shell(shell, theme_dark);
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
    let radius = theme_style.btn_radius;

    if spec.focused {
        canvas.focus_glow(
            spec.rect,
            radius,
            if theme_style.neon_stage { 11.0 } else { 9.0 },
            palette.focus_halo.with_alpha(156),
        );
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

    // Pulse primary buttons use energetic horizontal accent-to-focus gradient on GPU.
    if spec.primary && canvas.is_gpu() && theme_style.neon_stage {
        canvas.shadow(
            spec.rect,
            radius,
            10.0,
            3.0,
            palette.accent.with_alpha(if theme_dark { 104 } else { 54 }),
        );
        canvas.grad_h(spec.rect, radius, palette.accent, palette.focus_halo);
        canvas.outline(
            spec.rect,
            radius,
            if spec.focused { 2.0 } else { 1.0 },
            if spec.focused {
                Color::WHITE
            } else {
                Color::rgba(255, 255, 255, 64)
            },
        );
    } else {
        draw_hub_panel(
            canvas,
            shell,
            spec.rect,
            HubPanelStyle {
                radius,
                chamfer: theme_style.chamfer.min(5.0),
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
                recessed_bevel: theme_style.recessed_bevel && !spec.primary,
            },
        );
    }

    let font_size: f32 = if spec.rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let face = if shell == UiShellId::Vector01 {
        if spec.primary || spec.active || spec.focused {
            Face::MonoBold
        } else {
            Face::Mono
        }
    } else if spec.primary || spec.active || spec.focused {
        Face::Bold
    } else {
        Face::Regular
    };

    let accessible = if spec.label.is_empty() {
        spec.id
    } else {
        spec.label
    };
    canvas.tag_element(
        spec.id,
        spec.role,
        accessible,
        spec.rect,
        spec.focused,
        true,
        Some(ink),
        Some(fill),
    );

    let pad_x = 8.0_f32;
    let inner_w = (spec.rect[2] - pad_x * 2.0).max(0.0);
    if let Some(glyph) = spec.icon
        && spec.label.is_empty()
    {
        let icon_sz = (font_size + 2.0).min(16.0);
        canvas.icon(spec.rect, icon_sz, glyph, ink);
    } else if let Some(glyph) = spec.icon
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
    use crate::batch::{UiCmd, UiTextureFormat, UiTextureUpload};
    use crate::contract::{
        ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, ShellPolicy,
        TransportKind, UiCommand,
    };
    use crate::input::{MouseButton, UiInput, ViewportPreset};
    use crate::runtime::SelkiesUi;
    use crate::state::{
        HubTab, LaunchProgress, RunningSessionCard, SavedHost, SealSkinAppCard, SealSkinWorkspace,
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
                    logo_path: Some("/icons/firefox.png".to_owned()),
                    nvidia_support: true,
                    url_support: true,
                    dri3_support: true,
                },
                SealSkinAppCard {
                    id: "vscode".to_owned(),
                    name: "VS Code".to_owned(),
                    category: "Development".to_owned(),
                    running_count: 0,
                    logo_path: Some("/icons/vscode.png".to_owned()),
                    nvidia_support: false,
                    url_support: false,
                    dri3_support: true,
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
    fn hub_renders_with_zero_lints_and_full_gamepad_reachability_across_tabs_themes_and_viewports()
    {
        for shell in UiShellId::ALL {
            for dark in [true, false] {
                for tab in [
                    HubTab::DirectHosts,
                    HubTab::SealSkinApps,
                    HubTab::RunningSessions,
                    HubTab::PairConnect,
                ] {
                    let mut state = sample_hub_state(tab);
                    state.active_shell = shell;
                    state.snapshot.active_shell = shell;
                    state.theme_dark = dark;
                    state.hub_transition.snap(1.0);
                    state.hub_tab_indicator.snap(tab.index() as f32);

                    for preset in ViewportPreset::ALL {
                        let mut metrics = preset.metrics();
                        metrics.dark_mode = dark;
                        let mut canvas = Canvas::new_inspect(metrics);
                        draw(&mut canvas, &state, &metrics, Some("hub:tab:0"));
                        let tree = canvas.into_inspect_tree();
                        let lints = tree.lints();
                        assert!(
                            lints.is_empty(),
                            "hub {shell:?} dark={dark} tab {tab:?} on {preset:?} emitted lints: {lints:?}"
                        );

                        // GPU canvas emits themed panels, shadows, and ambient blooms.
                        let mut gpu = Canvas::new_gpu(metrics);
                        draw(&mut gpu, &state, &metrics, Some("hub:tab:0"));
                        let frame = gpu.into_gpu_frame().expect("gpu frame");
                        assert!(!frame.is_empty());

                        // 100% 4-way gamepad reachability across every interactive Hub control.
                        let mut rt = SelkiesUi::new(state.clone(), metrics);
                        let nav = rt.audit_nav();
                        assert_eq!(
                            nav.reachable, nav.total_interactive,
                            "hub {shell:?} tab {tab:?} on {preset:?} unreachable elements: {nav:?}"
                        );
                        assert!(
                            nav.mouse_only.is_empty(),
                            "hub {shell:?} tab {tab:?} on {preset:?} mouse-only: {:?}",
                            nav.mouse_only
                        );
                        assert!(
                            nav.dead_ends.is_empty(),
                            "hub {shell:?} tab {tab:?} on {preset:?} dead-ends: {:?}",
                            nav.dead_ends
                        );
                        assert_eq!(
                            nav.direction_mismatches, 0,
                            "hub {shell:?} tab {tab:?} on {preset:?} direction mismatches: {nav:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hub_uploads_and_renders_app_logos_and_session_previews_on_gpu_and_cpu() {
        let mut state = sample_hub_state(HubTab::RunningSessions);
        let logo_rgba = [240_u8, 96, 32, 255].repeat(16 * 16);
        let shot_rgba = [24_u8, 196, 132, 255].repeat(32 * 18);
        let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba);
        let shot_tex = state.set_hub_session_preview("sess-1", 32, 18, shot_rgba);

        let mut rt = SelkiesUi::new(state, ViewportPreset::Desktop720p.metrics());
        let gpu_frame = rt.draw_gpu();
        assert!(gpu_frame.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full {
                id,
                width: 16,
                height: 16,
                format: UiTextureFormat::Rgba8,
                ..
            } if *id == logo_tex
        )));
        assert!(gpu_frame.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full {
                id,
                width: 32,
                height: 18,
                format: UiTextureFormat::Rgba8,
                ..
            } if *id == shot_tex
        )));
        assert!(
            gpu_frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == shot_tex))
        );

        // CPU fallback blits real screenshot pixels without panicking.
        let cpu_surface = rt.draw_cpu();
        let has_preview_green = cpu_surface
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[1] > 160 && px[0] < 60 && px[3] == 255);
        assert!(
            has_preview_green,
            "CPU fallback must blit real session screenshot thumbnail pixels"
        );

        // Switch to Apps tab and verify uploaded app logo emits an Image draw command on GPU.
        rt.state.hub.active_tab = HubTab::SealSkinApps;
        let apps_frame = rt.draw_gpu();
        assert!(
            apps_frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == logo_tex))
        );
    }

    #[test]
    fn hub_integrated_csd_buttons_drag_and_double_click_emit_typed_window_commands() {
        let state = sample_hub_state(HubTab::SealSkinApps);
        let mut rt = SelkiesUi::new(state, ViewportPreset::Desktop1080p.metrics());
        let tree = rt.inspect();

        // Integrated CSD controls appear on windowed desktop native and emit Window* commands.
        for (id, expected) in [
            ("hub:win_min", UiCommand::WindowMinimize),
            ("hub:win_max", UiCommand::WindowToggleMaximize),
            ("hub:win_close", UiCommand::WindowClose),
            ("hub:refresh", UiCommand::HubRefresh),
        ] {
            let el = tree
                .find_id(id)
                .unwrap_or_else(|| panic!("expected {id} in desktop Hub header"))
                .clone();
            let cx = el.rect[0] + el.rect[2] * 0.5;
            let cy = el.rect[1] + el.rect[3] * 0.5;
            let _ = rt.handle_input(&UiInput::PointerDown {
                x: cx,
                y: cy,
                button: MouseButton::Left,
            });
            let cmds = rt.handle_input(&UiInput::PointerUp {
                x: cx,
                y: cy,
                button: MouseButton::Left,
            });
            assert_eq!(cmds, vec![expected]);
        }

        // Empty space on Hub header starts drag on first press and maximizes on double-click.
        let header = tree
            .regions
            .iter()
            .find(|r| r.label == "hub_header")
            .expect("hub_header region")
            .rect;
        let drag_x = header[0] + header[2] * 0.55;
        let drag_y = header[1] + header[3] * 0.5;
        assert!(
            tree.hit_test(drag_x, drag_y).is_none(),
            "expected empty header space at ({drag_x}, {drag_y})"
        );
        let drag_cmds = rt.handle_input(&UiInput::PointerDown {
            x: drag_x,
            y: drag_y,
            button: MouseButton::Left,
        });
        assert_eq!(drag_cmds, vec![UiCommand::WindowStartDrag]);

        let dbl_cmds = rt.handle_input(&UiInput::PointerDown {
            x: drag_x,
            y: drag_y,
            button: MouseButton::Left,
        });
        assert_eq!(dbl_cmds, vec![UiCommand::WindowToggleMaximize]);

        // Fullscreen and mobile hide CSD buttons cleanly.
        rt.state.snapshot.display_mode = DisplayMode::Fullscreen;
        let fs_tree = rt.inspect();
        assert!(fs_tree.find_id("hub:win_min").is_none());
        assert!(fs_tree.find_id("hub:win_max").is_none());
        assert!(fs_tree.find_id("hub:win_close").is_none());

        rt.state.snapshot.display_mode = DisplayMode::Windowed;
        rt.state.snapshot.capabilities = ClientCapabilities::mobile_native();
        let mob_tree = rt.inspect();
        assert!(mob_tree.find_id("hub:win_min").is_none());
    }

    #[test]
    fn hub_search_filters_by_name_and_url_support_and_return_to_hub_round_trips_all_shells() {
        let mut state = sample_hub_state(HubTab::SealSkinApps);
        let mut rt = SelkiesUi::new(state.clone(), ViewportPreset::Desktop1080p.metrics());

        // URL filter keeps only URL-capable apps (Firefox), hiding VS Code.
        let _ = rt.handle_input(&UiInput::TextInput("https://example.org".to_owned()));
        let tree = rt.inspect();
        assert!(tree.find_id("hub:launch:firefox").is_some());
        assert!(tree.find_id("hub:launch:vscode").is_none());
        assert!(tree.find_id("hub:search_clear").is_some());

        // Escape clears the search query and restores all apps.
        let _ = rt.handle_input(&UiInput::KeyPress {
            key: crate::input::KeyCode::Escape,
            mods: crate::input::Modifiers::NONE,
        });
        let restored = rt.inspect();
        assert!(restored.find_id("hub:launch:vscode").is_some());

        // In-session dashboards expose `session:return_hub` across all 4 shells and keep session live.
        state.snapshot.input_ownership = InputOwnership::OsdCaptured;
        state.dashboard_open = true;
        for shell in UiShellId::ALL {
            let mut s = state.clone();
            s.active_shell = shell;
            s.snapshot.active_shell = shell;
            let mut ui = SelkiesUi::new(s, ViewportPreset::Desktop1080p.metrics());
            let in_session = ui.inspect();
            let hub_btn = in_session
                .find_id("session:return_hub")
                .unwrap_or_else(|| panic!("{shell:?} missing session:return_hub"))
                .clone();
            let cx = hub_btn.rect[0] + hub_btn.rect[2] * 0.5;
            let cy = hub_btn.rect[1] + hub_btn.rect[3] * 0.5;
            let _ = ui.handle_input(&UiInput::PointerDown {
                x: cx,
                y: cy,
                button: MouseButton::Left,
            });
            let cmds = ui.handle_input(&UiInput::PointerUp {
                x: cx,
                y: cy,
                button: MouseButton::Left,
            });
            assert_eq!(cmds, vec![UiCommand::ReturnToHub]);
            assert_eq!(ui.state.snapshot.input_ownership, InputOwnership::Hub);
            assert_eq!(ui.state.snapshot.status, ConnectionStatus::Connected);
            assert!(ui.state.is_in_hub());

            // Clicking hub:resume returns smoothly to Streaming.
            let hub_tree = ui.inspect();
            let resume_btn = hub_tree.find_id("hub:resume").expect("hub:resume").clone();
            let rx = resume_btn.rect[0] + resume_btn.rect[2] * 0.5;
            let ry = resume_btn.rect[1] + resume_btn.rect[3] * 0.5;
            let _ = ui.handle_input(&UiInput::PointerDown {
                x: rx,
                y: ry,
                button: MouseButton::Left,
            });
            let resume_cmds = ui.handle_input(&UiInput::PointerUp {
                x: rx,
                y: ry,
                button: MouseButton::Left,
            });
            assert_eq!(
                resume_cmds,
                vec![UiCommand::SetInputOwnership(InputOwnership::Streaming)]
            );
            assert!(!ui.state.is_in_hub());
        }
    }

    #[test]
    fn hub_zoom_transition_interpolates_video_rect_opacity_and_snaps_on_cpu() {
        use crate::contract::Rect;
        use crate::state::HubTransitionKind;

        let state = sample_hub_state(HubTab::SealSkinApps);
        let mut rt = SelkiesUi::new(state, ViewportPreset::Desktop1080p.metrics());
        let viewport = Rect::new(0, 0, 1920, 1080);

        // Clicking an app launch card records its bounding Rect and starts a ZoomIn transition.
        let card = rt
            .inspect()
            .find_id("hub:launch:firefox")
            .expect("firefox card")
            .clone();
        let cx = card.rect[0] + card.rect[2] * 0.5;
        let cy = card.rect[1] + card.rect[3] * 0.5;
        let _ = rt.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let _ = rt.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomIn);
        assert_eq!(rt.state.hub.transition.session_id_or_app_id, "firefox");
        assert_eq!(
            rt.state.hub.transition.origin_rect,
            Rect::from_f32(card.rect)
        );
        assert_eq!(rt.state.hub.transition.hub_opacity(), 1.0);

        // Mid-transition on GPU produces an intermediate video rect and faded hub opacity.
        let _ = rt.tick(160, true);
        assert!(rt.state.hub.transition.is_active());
        let mid_rect = rt
            .state
            .hub
            .transition
            .active_video_rect(viewport)
            .expect("active zoom-in rect");
        assert!(mid_rect.w > rt.state.hub.transition.origin_rect.w && mid_rect.w < viewport.w);
        assert!(
            rt.state.hub.transition.hub_opacity() > 0.0
                && rt.state.hub.transition.hub_opacity() < 1.0
        );

        // Completing GPU animation returns to Idle (zero-poll idle invariant).
        let _ = rt.tick(200, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::Idle);
        assert!(
            rt.state
                .hub
                .transition
                .active_video_rect(viewport)
                .is_none()
        );

        // Starting ZoomOut contracts from viewport back toward origin_rect and snaps cleanly on CPU.
        rt.state
            .hub
            .transition
            .start_zoom_out(Rect::from_f32(card.rect), "sess-1");
        let _ = rt.tick(160, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomOut);
        let zoom_out_rect = rt
            .state
            .hub
            .transition
            .active_video_rect(viewport)
            .expect("active zoom-out rect");
        assert!(
            zoom_out_rect.w < viewport.w && zoom_out_rect.w > rt.state.hub.transition.origin_rect.w
        );

        let _ = rt.tick(16, false);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::Idle);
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
