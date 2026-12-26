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

use crate::contract::{ConnectionStatus, DisplayMode, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{HubTab, RunningSessionCard, SealSkinAppCard, SealSkinAuthKind, UiState};
use crate::theme::{Color, ShellPalette};
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, palette_for_state, tinted_badge_colors,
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
    pub(super) index_callouts: bool,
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

/// Shared Session Hub layout engine invoked by each per-theme submodule with its own
/// [`HubThemeStyle`] and themed backdrop painter.
pub(super) fn draw_hub_layout(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
    theme_style: HubThemeStyle,
    draw_backdrop: fn(&mut Canvas, &UiState, &DisplayMetrics, &ShellPalette, f32),
) {
    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let enter_t = if canvas.is_gpu() {
        let spring_t = state.hub_transition.current.clamp(0.0, 1.0);
        let zoom_opacity = state.hub.transition.hub_opacity();
        (spring_t * zoom_opacity).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let enter_slide_y = (1.0 - enter_t) * 14.0;

    canvas.clear(palette.bg_canvas);
    draw_backdrop(canvas, state, metrics, &palette, enter_t);

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() {
        8.0
    } else if shell == UiShellId::Aura {
        18.0
    } else {
        14.0
    };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let mut cursor_y = safe[1] + if metrics.height <= 420 { 8.0 } else { 12.0 } + enter_slide_y;
    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 28.0 } else { 0.0 };
    let footer_gap = if show_footer { 8.0 } else { 0.0 };
    let bottom_limit =
        safe[1] + safe[3] - if metrics.height <= 420 { 8.0 } else { 12.0 } - footer_h - footer_gap;

    let btn_h = if metrics.touch { 48.0 } else { 34.0 };
    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;
    let connected = matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let caps = state.snapshot.capabilities;
    let show_csd = caps.is_native
        && !caps.is_mobile
        && state.snapshot.display_mode != DisplayMode::Fullscreen
        && !(metrics.touch && metrics.is_compact());
    let inline_shells = can_switch_shell && inner_w >= 860.0;

    // 1. Integrated Hub Header Bar (brand, shell selector, Resume/Refresh/Theme, and desktop CSD).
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
            radius: theme_style.panel_radius,
            chamfer: theme_style.chamfer,
            fill_top: header_top,
            fill_bot: header_bot,
            border: if shell == UiShellId::Tactile || shell == UiShellId::Vector01 {
                palette.border_strong
            } else {
                palette.border_subtle
            },
            border_width: 1.0,
            specular_alpha: theme_style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
            accent_bar: if shell == UiShellId::Tactile || shell == UiShellId::Vector01 {
                Some(palette.accent)
            } else {
                None
            },
            recessed_bevel: theme_style.recessed_bevel,
        },
    );
    if shell == UiShellId::Tactile {
        canvas.hairline_h(
            header_rect[0] + 12.0,
            header_rect[1] + header_rect[3] - 2.0,
            (header_rect[2] - 24.0).max(0.0),
            Color::rgba(0, 0, 0, if state.theme_dark { 110 } else { 32 }),
        );
    } else if shell == UiShellId::Vector01 {
        canvas.hairline_h(
            header_rect[0] + 8.0,
            header_rect[1] + 1.0,
            (header_rect[2] - 16.0).max(0.0),
            palette.accent.with_alpha(150),
        );
    }

    let gap = 6.0_f32;
    let btn_y = cursor_y + 6.0;
    let mut right_edge = inner_x + inner_w - 8.0;

    // Far-right integrated native desktop CSD buttons (`hub:win_min`, `hub:win_max`, `hub:win_close`).
    if show_csd {
        let csd_w = if metrics.touch { 44.0 } else { 32.0 };
        let csd_gap = 4.0_f32;
        right_edge -= csd_w;
        draw_csd_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Close,
            focused_id == Some("hub:win_close"),
        );
        right_edge -= csd_gap + csd_w;
        draw_csd_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Maximize,
            focused_id == Some("hub:win_max"),
        );
        right_edge -= csd_gap + csd_w;
        draw_csd_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Minimize,
            focused_id == Some("hub:win_min"),
        );
        right_edge -= gap + 4.0;
        canvas.hairline_v(
            right_edge + 2.0,
            btn_y + 5.0,
            (btn_h - 10.0).max(4.0),
            palette.border_subtle,
        );
        right_edge -= 4.0;
    }

    if connected {
        let resume_w = if metrics.is_compact() {
            if metrics.touch { 88.0 } else { 82.0 }
        } else {
            116.0
        };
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

    let theme_w = if metrics.is_compact() {
        if metrics.touch { 66.0 } else { 62.0 }
    } else {
        86.0
    };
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
            icon: if theme_w >= 80.0 {
                Some(theme_icon)
            } else {
                None
            },
            rect: [right_edge, btn_y, theme_w, btn_h],
            focused: focused_id == Some("theme:toggle"),
            active: false,
            primary: false,
            danger: false,
        },
    );
    right_edge -= gap;

    // Manual catalog/sessions/screenshots refresh trigger (`hub:refresh`).
    let show_refresh = inner_w >= 460.0 || !connected;
    if show_refresh {
        let refresh_w = if metrics.touch {
            if inner_w >= 620.0 { 96.0 } else { 48.0 }
        } else if inner_w >= 620.0 {
            88.0
        } else {
            36.0
        };
        if right_edge - refresh_w >= inner_x + 120.0 {
            right_edge -= refresh_w;
            draw_hub_button(
                canvas,
                &palette,
                shell,
                state.theme_dark,
                HubButtonSpec {
                    id: "hub:refresh",
                    role: ElementRole::Button,
                    label: if refresh_w >= 80.0 { "Refresh" } else { "" },
                    icon: Some(icons::ui::REPEAT),
                    rect: [right_edge, btn_y, refresh_w, btn_h],
                    focused: focused_id == Some("hub:refresh"),
                    active: false,
                    primary: false,
                    danger: false,
                },
            );
            right_edge -= gap;
        }
    }

    // Left brand mark: themed medallion + bold SELKIES HUB title.
    let brand_badge = btn_h.min(30.0);
    let brand_x = inner_x + 12.0;
    let brand_y = btn_y + (btn_h - brand_badge) * 0.5;
    draw_brand_medallion(
        canvas,
        &palette,
        shell,
        header_bot,
        [brand_x, brand_y, brand_badge, brand_badge],
    );

    let title_x = brand_x + brand_badge + 10.0;
    let title_raw = if shell == UiShellId::Vector01 {
        "SELKIES // HUB"
    } else {
        "SELKIES HUB"
    };
    let title_w = if inline_shells {
        142.0_f32
    } else {
        (right_edge - title_x - 4.0).max(40.0)
    };
    let title_sz = if metrics.is_compact() { 13.5 } else { 15.5 };
    let title_face = if shell == UiShellId::Vector01 {
        Face::MonoBold
    } else {
        Face::Bold
    };
    let title_text = fit_text_face(title_face, title_raw, title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        title_face,
        palette.text_primary,
        TextAlign::Left,
        &title_text,
    );

    // Inline shell switcher chips on wide viewports (leaving generous center drag space).
    if inline_shells {
        let shell_w = if inner_w >= 1120.0 { 84.0 } else { 72.0 };
        let start_x = title_x + title_w + 10.0;
        let max_shell_x = right_edge - 48.0;
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = start_x + (idx as f32) * (shell_w + gap);
            if sx + shell_w > max_shell_x {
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

    // Optional dedicated shell switcher strip on narrow/medium viewports.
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

    // 2. Four Hub Navigation Tabs with GPU-animated sliding indicator.
    let tab_h = btn_h;
    let tab_rect = [inner_x, cursor_y, inner_w, tab_h];
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", tab_rect);
    let running_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.running.len());
    let apps_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.apps.len());
    let tab_w = (inner_w - gap * 3.0) / 4.0;
    let apps_label = if apps_count > 0 && tab_w >= 120.0 {
        format!("Apps ({apps_count})")
    } else {
        "Apps".to_owned()
    };
    let sessions_label = if running_count > 0 && tab_w >= 136.0 {
        format!("Sessions ({running_count})")
    } else {
        "Sessions".to_owned()
    };
    let tabs = [
        (
            HubTab::DirectHosts,
            "hub:tab:0",
            "Direct",
            icons::ui::MONITOR,
        ),
        (
            HubTab::SealSkinApps,
            "hub:tab:1",
            apps_label.as_str(),
            icons::ui::GRID,
        ),
        (
            HubTab::RunningSessions,
            "hub:tab:2",
            sessions_label.as_str(),
            icons::ui::PLAY,
        ),
        (HubTab::PairConnect, "hub:tab:3", "Pair", icons::ui::QR),
    ];

    for (idx, (tab_kind, tab_id, label, icon_glyph)) in tabs.into_iter().enumerate() {
        let tx = inner_x + (idx as f32) * (tab_w + gap);
        let active = state.hub.active_tab == tab_kind;
        let show_icon = tab_w >= 92.0;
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
    }

    // Smooth GPU sliding tab indicator bar driven by `state.hub_tab_indicator`.
    let tab_pos = if canvas.is_gpu() {
        state.hub_tab_indicator.current.clamp(0.0, 3.0)
    } else {
        state.hub.active_tab.index() as f32
    };
    let ind_tab_x = inner_x + tab_pos * (tab_w + gap);
    let bar_w = (tab_w * 0.46).clamp(26.0, 84.0);
    let bar_x = ind_tab_x + (tab_w - bar_w) * 0.5;
    let bar_h = if shell == UiShellId::Tactile {
        3.0
    } else {
        2.5
    };
    let bar_y = cursor_y + tab_h - bar_h - 0.5;
    if canvas.is_gpu() && shell == UiShellId::Pulse {
        canvas.focus_glow(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            6.0,
            palette.accent.with_alpha(140),
        );
        canvas.grad_h(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            palette.accent,
            palette.focus_halo,
        );
    } else if canvas.is_gpu() && shell == UiShellId::Aura {
        canvas.focus_glow(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            5.0,
            palette.focus_halo.with_alpha(120),
        );
        canvas.grad_h(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            palette.focus_halo,
            palette.accent,
        );
    } else {
        canvas.rounded_rect([bar_x, bar_y, bar_w, bar_h], bar_h * 0.5, palette.accent);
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

/// Renders saved direct Selkies host cards in a responsive 1- or 2-column themed grid.
pub(super) fn draw_direct_hosts(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    if state.hub.saved_hosts.is_empty() {
        draw_hub_panel(
            canvas,
            shell,
            area,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: None,
                recessed_bevel: theme_style.recessed_bevel,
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
            if shell == UiShellId::Vector01 {
                "SYS // DIRECT SELKIES HOSTS"
            } else {
                "DIRECT SELKIES HOSTS"
            },
            Some((&count_tag, palette.text_muted)),
            palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = if shell == UiShellId::Aura { 14.0 } else { 12.0 };
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 220.0 { 92.0 } else { 110.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);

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
        let elev = if canvas.is_gpu() {
            state.hub_card_elevation_value(&action_id)
        } else {
            0.0
        };
        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_1)
        } else {
            surface_1
        };
        let fill_top = lifted_surface(bg, palette, state.theme_dark);
        let ink = contrast_ink(bg, palette);

        if is_focused || elev > 0.05 {
            let halo_a = if is_focused {
                if theme_style.neon_stage { 188 } else { 150 }
            } else {
                (96.0 * elev).round() as u8
            };
            canvas.focus_glow(
                rect,
                theme_style.panel_radius,
                11.0 + elev * 4.0,
                palette.focus_halo.with_alpha(halo_a),
            );
        }
        draw_hub_panel(
            canvas,
            shell,
            rect,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else if elev > 0.25 {
                    palette.border_strong
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_focused {
                    theme_style.specular_alpha.saturating_add(24)
                } else {
                    theme_style.specular_alpha
                },
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: Some(if is_focused {
                    palette.focus_halo
                } else {
                    match host.transport {
                        TransportKind::WebRtc => palette.success,
                        TransportKind::WebSockets => palette.accent,
                    }
                }),
                recessed_bevel: theme_style.recessed_bevel,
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
            TransportKind::WebRtc => ("WEBRTC", palette.success),
        };
        let tr_w = badge_pill_width(canvas, transport_label, badge_h);
        let tls_w = if host.tls_fingerprint.is_some() && col_w >= 340.0 {
            badge_pill_width(canvas, "TLS PINNED", badge_h)
        } else {
            0.0
        };

        let mut badge_right = x + col_w - pad_x;
        if theme_style.index_callouts && col_w >= 260.0 {
            let idx_str = format!("{:02}", idx + 1);
            let idx_w = 22.0;
            badge_right -= idx_w;
            let _ = canvas.text_clipped_face(
                [badge_right, top_y + 2.0, idx_w, 18.0],
                10.5,
                Face::MonoBold,
                palette.text_muted,
                TextAlign::Right,
                &idx_str,
            );
            badge_right -= 6.0;
        }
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
        let icon_box = 26.0_f32;
        let (ifg, ibg, iborder) = tinted_badge_colors(transport_tint, bg, palette);
        let ir = theme_style.btn_radius.min(8.0);
        if theme_style.chamfer > 0.0 {
            canvas.chamfer_rect([x + pad_x, top_y, icon_box, icon_box], 4.0, ibg);
            canvas.chamfer_outline([x + pad_x, top_y, icon_box, icon_box], 4.0, 1.0, iborder);
        } else {
            canvas.rounded_rect([x + pad_x, top_y, icon_box, icon_box], ir, ibg);
            canvas.outline([x + pad_x, top_y, icon_box, icon_box], ir, 1.0, iborder);
        }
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
            [title_x, top_y + 1.0, title_w, 24.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );

        // Monospaced host URL.
        let url_y = top_y + 32.0;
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
        let cta_w = if show_cta { 70.0 } else { 0.0 };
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

/// Renders the SealSkin application catalog with live search/URL filtering, uploaded app logos,
/// hardware/URL capability chips, and live launch progress bars.
pub(super) fn draw_sealskin_apps(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    let Some(ws) = state.hub.sealskin.as_ref() else {
        draw_hub_panel(
            canvas,
            shell,
            area,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: None,
                recessed_bevel: theme_style.recessed_bevel,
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

    // 1. Live Search / Quick Launch URL filter input bar (inspired by SealSkin web home).
    let search_h = if metrics.touch { 46.0 } else { 36.0 };
    if area[3] >= search_h + 90.0 {
        let query = state.hub.search_query.as_str();
        let has_query = !query.is_empty();
        let is_url_query = looks_like_url(query);
        let clear_w = if has_query {
            if metrics.touch { 46.0 } else { 36.0 }
        } else {
            0.0
        };
        let search_gap = if has_query { 6.0 } else { 0.0 };
        let grid_gap = if shell == UiShellId::Aura { 14.0 } else { 12.0 };
        let preview_cols: usize = if area[2] >= 960.0 {
            3
        } else if area[2] >= 580.0 {
            2
        } else {
            1
        };
        // Align search bar cleanly to column 0 width on multi-column layouts so 4-way D-pad
        // moves cleanly across app columns without capturing onto a full-width bar above.
        let search_slot_w = if preview_cols >= 2 {
            let col0_w = (area[2] - grid_gap * ((preview_cols - 1) as f32)) / (preview_cols as f32);
            (col0_w - 4.0).clamp(200.0, 440.0).min(area[2])
        } else {
            area[2]
        };
        let input_w = (search_slot_w - clear_w - search_gap).max(80.0);
        let input_rect = [area[0], grid_y, input_w, search_h];
        let search_focused = focused_id == Some("hub:search");
        let input_bg = palette.surface_2.blend_over(palette.bg_canvas);
        let input_ink = contrast_ink(input_bg, palette);

        if search_focused {
            canvas.focus_glow(
                input_rect,
                theme_style.btn_radius,
                8.0,
                palette.focus_halo.with_alpha(132),
            );
        }
        draw_hub_panel(
            canvas,
            shell,
            input_rect,
            HubPanelStyle {
                radius: theme_style.btn_radius,
                chamfer: theme_style.chamfer.min(6.0),
                fill_top: lifted_surface(input_bg, palette, state.theme_dark),
                fill_bot: input_bg,
                border: if search_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if search_focused { 2.0 } else { 1.0 },
                specular_alpha: 26,
                shadow: Color::TRANSPARENT,
                accent_bar: if is_url_query {
                    Some(palette.success)
                } else {
                    None
                },
                recessed_bevel: theme_style.recessed_bevel,
            },
        );
        canvas.tag_element(
            "hub:search",
            ElementRole::Input,
            if has_query {
                query
            } else {
                "Search apps or paste URL"
            },
            input_rect,
            search_focused,
            true,
            Some(input_ink),
            Some(input_bg),
        );

        let icon_x = input_rect[0] + 12.0;
        canvas.icon(
            [icon_x, input_rect[1] + (search_h - 16.0) * 0.5, 16.0, 16.0],
            14.0,
            if is_url_query {
                icons::ui::PLUG
            } else {
                icons::ui::SEARCH
            },
            if is_url_query {
                palette.success
            } else if search_focused {
                palette.accent
            } else {
                palette.text_muted
            },
        );

        let url_pill_w = if is_url_query && input_w >= 260.0 {
            badge_pill_width(canvas, "URL", 20.0)
        } else {
            0.0
        };
        if url_pill_w > 0.0 {
            let (fg, bbg, border) = tinted_badge_colors(palette.success, input_bg, palette);
            ui_kit::badge_pill(
                canvas,
                [
                    input_rect[0] + input_w - 10.0 - url_pill_w,
                    input_rect[1] + (search_h - 20.0) * 0.5,
                    url_pill_w,
                    20.0,
                ],
                "URL",
                fg,
                bbg,
                border,
            );
        }

        let text_x = icon_x + 22.0;
        let text_w = (input_w
            - 44.0
            - if url_pill_w > 0.0 {
                url_pill_w + 8.0
            } else {
                0.0
            })
        .max(24.0);
        let display_str = if has_query {
            query
        } else {
            "Search apps or paste a URL to filter..."
        };
        let display_col = if has_query {
            input_ink
        } else {
            palette.text_muted
        };
        let display_face = if is_url_query {
            Face::Mono
        } else {
            Face::Regular
        };
        let fitted = fit_text_face(display_face, display_str, text_w, 12.5);
        let _ = canvas.text_clipped_face(
            [text_x, input_rect[1] + 4.0, text_w, search_h - 8.0],
            12.5,
            display_face,
            display_col,
            TextAlign::Left,
            &fitted,
        );

        if has_query {
            let clear_rect = [
                input_rect[0] + input_w + search_gap,
                grid_y,
                clear_w,
                search_h,
            ];
            draw_hub_button(
                canvas,
                palette,
                shell,
                state.theme_dark,
                HubButtonSpec {
                    id: "hub:search_clear",
                    role: ElementRole::Button,
                    label: "",
                    icon: Some(icons::ui::CLOSE),
                    rect: clear_rect,
                    focused: focused_id == Some("hub:search_clear"),
                    active: false,
                    primary: false,
                    danger: false,
                },
            );
        }

        // Right-aligned SealSkin workspace status & auth badge on multi-column toolbars.
        let meta_x = area[0] + search_slot_w + 12.0;
        let meta_w = (area[0] + area[2] - meta_x).max(0.0);
        if meta_w >= 120.0 {
            let auth_tag = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => "APP KEY",
                SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
            };
            let auth_w = badge_pill_width(canvas, auth_tag, 20.0);
            let auth_x = area[0] + area[2] - auth_w;
            let (bfg, bbg, bborder) =
                tinted_badge_colors(palette.focus_halo, palette.bg_canvas, palette);
            ui_kit::badge_pill(
                canvas,
                [auth_x, grid_y + (search_h - 20.0) * 0.5, auth_w, 20.0],
                auth_tag,
                bfg,
                bbg,
                bborder,
            );
            let url_w = (auth_x - meta_x - 8.0).max(0.0);
            if url_w >= 64.0 {
                let fitted_ws = fit_text_face(Face::Mono, &ws.server_url, url_w, 11.0);
                let _ = canvas.text_clipped_face(
                    [meta_x, grid_y + 4.0, url_w, search_h - 8.0],
                    11.0,
                    Face::Mono,
                    palette.text_muted,
                    TextAlign::Right,
                    &fitted_ws,
                );
            }
        }

        grid_y += search_h + 10.0;
    }

    // 2. Live launch progress banner when an app container is starting.
    if let Some(launch) = ws.active_launch.as_ref()
        && area[1] + area[3] - grid_y >= 136.0
    {
        let banner_h = 50.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
        draw_hub_panel(
            canvas,
            shell,
            banner,
            HubPanelStyle {
                radius: theme_style.panel_radius.min(12.0),
                chamfer: theme_style.chamfer.min(6.0),
                fill_top: lifted_surface(surface_2, palette, state.theme_dark),
                fill_bot: surface_2,
                border: palette.accent,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: Some(palette.accent),
                recessed_bevel: theme_style.recessed_bevel,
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
            [area[0] + 34.0, grid_y + 7.0, label_w, 18.0],
            12.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 12.0 - pct_w, grid_y + 7.0, pct_w, 18.0],
            12.0,
            Face::MonoBold,
            palette.accent,
            TextAlign::Right,
            &pct_str,
        );

        let track = [
            area[0] + 12.0,
            grid_y + 32.0,
            (area[2] - 24.0).max(10.0),
            8.0,
        ];
        draw_launch_progress_bar(canvas, palette, track, launch.pct);
        grid_y += banner_h + 10.0;
    }

    let (filtered_apps, url_filtered) = filter_sealskin_apps(&ws.apps, &state.hub.search_query);

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 140.0 {
        let auth_tag = match ws.auth_kind {
            SealSkinAuthKind::ApplicationKey => "APP KEY",
            SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
        };
        let header_title = if url_filtered {
            "URL-CAPABLE SEALSKIN APPS"
        } else if shell == UiShellId::Vector01 {
            "CATALOG // SEALSKIN APPLICATIONS"
        } else {
            "SEALSKIN APPLICATION CATALOG"
        };
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            header_title,
            Some((auth_tag, palette.focus_halo)),
            palette.text_muted,
        );
        grid_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    if filtered_apps.is_empty() {
        let empty_rect = [area[0], grid_y, area[2], avail_h.clamp(60.0, 132.0)];
        draw_hub_panel(
            canvas,
            shell,
            empty_rect,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::TRANSPARENT,
                accent_bar: None,
                recessed_bevel: theme_style.recessed_bevel,
            },
        );
        let msg = if state.hub.search_query.trim().is_empty() {
            "No applications published in this SealSkin catalog yet."
        } else {
            "No applications match your current filter."
        };
        let _ = canvas.text_clipped_face(
            [
                empty_rect[0] + 16.0,
                empty_rect[1] + 16.0,
                (empty_rect[2] - 32.0).max(20.0),
                22.0,
            ],
            13.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &fit_text(msg, (empty_rect[2] - 32.0).max(20.0), 13.0),
        );
        return;
    }

    let gap = if shell == UiShellId::Aura { 14.0 } else { 12.0 };
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 580.0 {
        2
    } else {
        1
    };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 190.0 { 84.0 } else { 108.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);

    for (idx, app) in filtered_apps.into_iter().take(max_cards).enumerate() {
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
        let elev = if canvas.is_gpu() {
            state.hub_card_elevation_value(&action_id)
        } else {
            0.0
        };
        let card_launch = ws
            .active_launch
            .as_ref()
            .filter(|l| l.app_name.eq_ignore_ascii_case(&app.name));
        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_1)
        } else {
            surface_1
        };
        let fill_top = lifted_surface(bg, palette, state.theme_dark);
        let ink = contrast_ink(bg, palette);

        if is_focused || elev > 0.05 {
            let glow_col = if theme_style.neon_stage {
                palette.accent
            } else {
                palette.focus_halo
            };
            let glow_a = if is_focused {
                if theme_style.neon_stage { 190 } else { 150 }
            } else {
                (108.0 * elev).round() as u8
            };
            canvas.focus_glow(
                rect,
                theme_style.panel_radius,
                11.0 + elev * 4.0,
                glow_col.with_alpha(glow_a),
            );
        }

        draw_hub_panel(
            canvas,
            shell,
            rect,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else if card_launch.is_some() {
                    palette.accent
                } else if elev > 0.25 {
                    palette.border_strong
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_focused {
                    theme_style.specular_alpha.saturating_add(24)
                } else {
                    theme_style.specular_alpha
                },
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: if app.running_count > 0 {
                    Some(palette.success)
                } else if card_launch.is_some() {
                    Some(palette.accent)
                } else if is_focused {
                    Some(palette.focus_halo)
                } else if shell == UiShellId::Tactile {
                    Some(palette.border_strong)
                } else {
                    None
                },
                recessed_bevel: theme_style.recessed_bevel,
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
        let logo_sz = if card_h >= 100.0 { 38.0 } else { 30.0 };
        let logo_rect = [x + pad_x, top_y, logo_sz, logo_sz];
        draw_app_logo_or_badge(canvas, state, palette, shell, bg, app, logo_rect);

        // Right-side status badges (running count, Vector-01 index callout, or Pulse instant-play).
        let badge_h = 20.0_f32;
        let mut right_cursor = x + col_w - pad_x;
        if theme_style.index_callouts && col_w >= 220.0 {
            let idx_str = format!("{:02}", idx + 1);
            let idx_w = 22.0;
            right_cursor -= idx_w;
            let _ = canvas.text_clipped_face(
                [right_cursor, top_y + 1.0, idx_w, 18.0],
                10.5,
                Face::MonoBold,
                palette.text_muted,
                TextAlign::Right,
                &idx_str,
            );
            right_cursor -= 6.0;
        }
        let running_label = if app.running_count > 0 {
            format!("{} LIVE", app.running_count)
        } else if theme_style.neon_stage {
            "PLAY".to_owned()
        } else {
            "READY".to_owned()
        };
        let badge_w = if col_w >= 210.0 {
            badge_pill_width(canvas, &running_label, badge_h)
        } else {
            0.0
        };
        if badge_w > 0.0 {
            right_cursor -= badge_w;
            if app.running_count > 0 {
                let (bfg, bbg, bborder) = tinted_badge_colors(palette.success, bg, palette);
                ui_kit::badge_pill(
                    canvas,
                    [right_cursor, top_y + 1.0, badge_w, badge_h],
                    &running_label,
                    bfg,
                    bbg,
                    bborder,
                );
            } else if theme_style.neon_stage {
                let (bfg, bbg, bborder) = tinted_badge_colors(palette.accent, bg, palette);
                ui_kit::badge_pill(
                    canvas,
                    [right_cursor, top_y + 1.0, badge_w, badge_h],
                    &running_label,
                    bfg,
                    bbg,
                    bborder,
                );
            } else {
                let bbg = palette.surface_3.blend_over(palette.bg_canvas);
                ui_kit::badge_pill(
                    canvas,
                    [right_cursor, top_y + 1.0, badge_w, badge_h],
                    &running_label,
                    palette.text_secondary,
                    bbg,
                    palette.border_subtle,
                );
            }
            right_cursor -= 6.0;
        }

        // App title + category subtitle beside logo.
        let title_x = x + pad_x + logo_sz + 10.0;
        let title_w = (right_cursor - title_x).max(24.0);
        let fitted_name = fit_text_face(Face::Bold, &app.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y, title_w, 20.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_name,
        );
        let cat_w = (x + col_w - pad_x - title_x).max(24.0);
        let fitted_cat = fit_text(&app.category, cat_w, 11.5);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 21.0, cat_w, 16.0],
            11.5,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_cat,
        );

        // Bottom row: hardware/URL capability chips or inline live launch progress bar.
        if let Some(launch) = card_launch {
            let prog_y = y + card_h - 18.0;
            let track = [x + pad_x, prog_y, (col_w - pad_x * 2.0).max(20.0), 7.0];
            draw_launch_progress_bar(canvas, palette, track, launch.pct);
        } else {
            let chip_y = y + card_h - 28.0;
            let chip_h = 18.0_f32;
            let mut chip_x = x + pad_x;
            let chip_limit = x + col_w - pad_x - 22.0;

            let mut chips: Vec<(&str, Color)> = Vec::with_capacity(4);
            if shell == UiShellId::Vector01 {
                if app.nvidia_support {
                    chips.push(("NVENC", palette.success));
                }
                if app.dri3_support {
                    chips.push(("DRI3", palette.accent));
                }
                if app.url_support {
                    chips.push(("URL", palette.warning));
                }
            } else {
                if app.nvidia_support || app.dri3_support {
                    chips.push(("GPU", palette.success));
                }
                if app.url_support {
                    chips.push(("URL", palette.accent));
                }
            }

            for (label, tint) in chips {
                let cw = badge_pill_width(canvas, label, chip_h);
                if chip_x + cw > chip_limit {
                    break;
                }
                let (fg, cbg, border) = tinted_badge_colors(tint, bg, palette);
                ui_kit::badge_pill(canvas, [chip_x, chip_y, cw, chip_h], label, fg, cbg, border);
                chip_x += cw + 5.0;
            }

            // Right launch play icon.
            canvas.icon(
                [x + col_w - pad_x - 16.0, chip_y + 2.0, 14.0, 14.0],
                13.0,
                icons::ui::PLAY,
                if is_focused { ink } else { palette.accent },
            );
        }
    }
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

/// Renders active SealSkin sessions with 16:9 live desktop preview thumbnails, pulsing LIVE
/// badges, prominent background-session resume banner, and Resume / Stop controls.
pub(super) fn draw_running_sessions(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let btn_h = if metrics.touch { 48.0 } else { 34.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);
    let connected = matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let running = state
        .hub
        .sealskin
        .as_ref()
        .map(|ws| ws.running.as_slice())
        .unwrap_or(&[]);

    let mut cursor_y = area[1];

    // Hero-style active background session banner when connected and height permits.
    let banner_h = btn_h + 18.0;
    if connected && area[3] >= banner_h + 150.0 {
        let banner_rect = [area[0], cursor_y, area[2], banner_h];
        let banner_bg = palette.accent_soft.blend_over(surface_1);
        if canvas.is_gpu() && theme_style.neon_stage {
            canvas.focus_glow(
                banner_rect,
                theme_style.panel_radius,
                12.0,
                palette.success.with_alpha(96),
            );
        }
        draw_hub_panel(
            canvas,
            shell,
            banner_rect,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(banner_bg, palette, state.theme_dark),
                fill_bot: banner_bg,
                border: palette.success,
                border_width: 1.5,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: Some(palette.success),
                recessed_bevel: theme_style.recessed_bevel,
            },
        );

        let resume_w = if metrics.is_compact() { 116.0 } else { 154.0 };
        let resume_x = banner_rect[0] + banner_rect[2] - 10.0 - resume_w;
        let resume_y = banner_rect[1] + (banner_h - btn_h) * 0.5;
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:resume_session",
                role: ElementRole::Button,
                label: if metrics.is_compact() {
                    "Resume"
                } else {
                    "Resume Session"
                },
                icon: Some(icons::ui::PLAY),
                rect: [resume_x, resume_y, resume_w, btn_h],
                focused: focused_id == Some("hub:resume_session"),
                active: false,
                primary: true,
                danger: false,
            },
        );

        // Illuminated LED indicator + active session message.
        let led_cx = banner_rect[0] + 22.0;
        let led_cy = banner_rect[1] + banner_h * 0.5;
        draw_live_led_dot(canvas, [led_cx, led_cy], palette.success, state);

        let text_x = banner_rect[0] + 36.0;
        let text_w = (resume_x - text_x - 10.0).max(32.0);
        let title_ink = contrast_ink(banner_bg, palette);
        let headline = fit_text_face(
            Face::Bold,
            "Active Session Live in Background",
            text_w,
            13.5,
        );
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 9.0, text_w, 18.0],
            13.5,
            Face::Bold,
            title_ink,
            TextAlign::Left,
            &headline,
        );
        let sub = fit_text(
            "Stream remains connected while you manage sessions or launch apps.",
            text_w,
            11.0,
        );
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 28.0, text_w, 16.0],
            11.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &sub,
        );
        cursor_y += banner_h + 10.0;
    }

    if running.is_empty() {
        let empty_h = (area[1] + area[3] - cursor_y).max(60.0);
        let empty_rect = [area[0], cursor_y, area[2], empty_h];
        draw_hub_panel(
            canvas,
            shell,
            empty_rect,
            HubPanelStyle {
                radius: theme_style.panel_radius,
                chamfer: theme_style.chamfer,
                fill_top: lifted_surface(surface_1, palette, state.theme_dark),
                fill_bot: surface_1,
                border: palette.border_subtle,
                border_width: 1.0,
                specular_alpha: theme_style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
                accent_bar: None,
                recessed_bevel: theme_style.recessed_bevel,
            },
        );
        let pad_x = 16.0_f32;
        let inner_w = (empty_rect[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [empty_rect[0] + pad_x, empty_rect[1] + 16.0, 18.0, 18.0],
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
                empty_rect[0] + pad_x + 26.0,
                empty_rect[1] + 15.0,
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

    let remaining_h = (area[1] + area[3] - cursor_y).max(0.0);
    if remaining_h >= 160.0 {
        let count_tag = format!("{} ACTIVE", running.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, cursor_y, (area[2] - 4.0).max(0.0), 18.0],
            if shell == UiShellId::Vector01 {
                "LIVE // RUNNING SEALSKIN SESSIONS"
            } else {
                "RUNNING SEALSKIN SESSIONS"
            },
            Some((&count_tag, palette.success)),
            palette.text_muted,
        );
        cursor_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - cursor_y).max(0.0);
    let gap = if shell == UiShellId::Aura { 14.0 } else { 12.0 };

    // On roomy viewports (>= 210px height), render full 16:9 Live Preview Cards in a responsive grid.
    // On short landscape phone viewports (< 210px height), render compact horizontal 16:9 preview rows.
    if avail_h >= 210.0 {
        let cols: usize = if area[2] >= 1120.0 {
            3
        } else if area[2] >= 580.0 {
            2
        } else {
            1
        };
        let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
        let foot_h = btn_h + 18.0;
        let ideal_preview_h = ((col_w - 16.0) * 9.0 / 16.0).clamp(96.0, 184.0);
        let max_card_h = avail_h.min(ideal_preview_h + foot_h + 12.0);
        let preview_h = (max_card_h - foot_h - 12.0).max(84.0);
        let card_h = preview_h + foot_h + 12.0;
        let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
        let max_cards = max_rows.saturating_mul(cols);

        for (idx, sess) in running.iter().take(max_cards).enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let x = area[0] + (col as f32) * (col_w + gap);
            let y = cursor_y + (row as f32) * (card_h + gap);
            if y + card_h > area[1] + area[3] + 0.5 {
                break;
            }
            draw_session_preview_card(
                canvas,
                state,
                metrics,
                palette,
                sess,
                idx,
                [x, y, col_w, card_h],
                preview_h,
                btn_h,
                focused_id,
            );
        }
    } else {
        let row_h = (btn_h + 22.0).min(avail_h.max(btn_h + 4.0));
        let max_rows = ((avail_h + gap) / (row_h + gap)).floor().max(1.0) as usize;
        for (idx, sess) in running.iter().take(max_rows).enumerate() {
            let y = cursor_y + (idx as f32) * (row_h + gap);
            if y + row_h > area[1] + area[3] + 0.5 {
                break;
            }
            draw_session_compact_row(
                canvas,
                state,
                metrics,
                palette,
                sess,
                idx,
                [area[0], y, area[2], row_h],
                btn_h,
                focused_id,
            );
        }
    }
}

/// Draws a full 16:9 live desktop preview card for one running SealSkin session.
#[expect(
    clippy::too_many_arguments,
    reason = "session preview card helper passes canvas, state, metrics, palette, session, index, rect, preview height, button height, and focus"
)]
pub(super) fn draw_session_preview_card(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    sess: &RunningSessionCard,
    idx: usize,
    rect: [f32; 4],
    preview_h: f32,
    btn_h: f32,
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let card_focused =
        focused_id == Some(attach_id.as_str()) || focused_id == Some(stop_id.as_str());
    let elev = if canvas.is_gpu() {
        state
            .hub_card_elevation_value(&attach_id)
            .max(state.hub_card_elevation_value(&stop_id))
    } else {
        0.0
    };

    if card_focused || elev > 0.05 {
        let glow_a = if card_focused {
            if theme_style.neon_stage { 172 } else { 132 }
        } else {
            (92.0 * elev).round() as u8
        };
        canvas.focus_glow(
            rect,
            theme_style.panel_radius,
            10.0 + elev * 4.0,
            palette.success.with_alpha(glow_a),
        );
    }

    draw_hub_panel(
        canvas,
        shell,
        rect,
        HubPanelStyle {
            radius: theme_style.panel_radius,
            chamfer: theme_style.chamfer,
            fill_top: lifted_surface(surface_1, palette, state.theme_dark),
            fill_bot: surface_1,
            border: if card_focused {
                palette.focus_halo
            } else {
                palette.border_subtle
            },
            border_width: if card_focused { 1.5 } else { 1.0 },
            specular_alpha: theme_style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, theme_style.shadow_alpha),
            accent_bar: Some(palette.success),
            recessed_bevel: theme_style.recessed_bevel,
        },
    );

    // 16:9 Live Desktop Preview viewport.
    let pad = 8.0_f32;
    let preview_rect = [
        rect[0] + pad,
        rect[1] + pad,
        (rect[2] - pad * 2.0).max(40.0),
        preview_h,
    ];
    let preview_r = (theme_style.panel_radius - 4.0).max(4.0);
    let stage_bg = if state.theme_dark {
        Color::hex(0x0c0f16)
    } else {
        Color::hex(0x161c28)
    };
    if theme_style.chamfer > 0.0 {
        canvas.chamfer_rect(preview_rect, 5.0, stage_bg);
    } else {
        canvas.rounded_rect(preview_rect, preview_r, stage_bg);
    }

    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            preview_rect,
            tex_id,
            preview_r,
            theme_style.chamfer.min(5.0),
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else if let Some((logo_tex, logo_img)) = state.hub_app_logo(&sess.app_id) {
        let logo_sz = (preview_h * 0.44).clamp(32.0, 56.0);
        let lr = [
            preview_rect[0] + (preview_rect[2] - logo_sz) * 0.5,
            preview_rect[1] + (preview_rect[3] - logo_sz) * 0.42,
            logo_sz,
            logo_sz,
        ];
        canvas.image_rgba(
            lr,
            logo_tex,
            8.0,
            0.0,
            Color::WHITE,
            Some((logo_img.width, logo_img.height, logo_img.rgba.as_slice())),
            false,
        );
    } else {
        let icon_sz = (preview_h * 0.36).clamp(24.0, 42.0);
        canvas.icon(
            [
                preview_rect[0],
                preview_rect[1],
                preview_rect[2],
                preview_rect[3] * 0.72,
            ],
            icon_sz,
            icons::ui::MONITOR,
            Color::rgba(220, 230, 248, 92),
        );
    }

    // Bottom dark gradient scrim over the 16:9 preview for crisp overlaid labels.
    let scrim_h = (preview_h * 0.48).clamp(36.0, 62.0);
    let scrim_rect = [
        preview_rect[0],
        preview_rect[1] + preview_rect[3] - scrim_h,
        preview_rect[2],
        scrim_h,
    ];
    canvas.grad_v(
        scrim_rect,
        preview_r.min(8.0),
        Color::rgba(8, 10, 16, 16),
        Color::rgba(8, 10, 16, 224),
    );

    // Top-left pulsing emerald LIVE indicator pill.
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let led_col = if is_starting {
        palette.warning
    } else {
        Color::hex(0x22e58b)
    };
    let live_lbl = if is_starting { "STARTING" } else { "LIVE" };
    let pill_w = badge_pill_width(canvas, live_lbl, 20.0) + 12.0;
    let pill_rect = [preview_rect[0] + 8.0, preview_rect[1] + 8.0, pill_w, 20.0];
    let pill_bg = Color::rgba(10, 14, 22, 224);
    canvas.rounded_rect(pill_rect, 10.0, pill_bg);
    canvas.outline(pill_rect, 10.0, 1.0, led_col.with_alpha(140));
    draw_live_led_dot(
        canvas,
        [pill_rect[0] + 10.0, pill_rect[1] + 10.0],
        led_col,
        state,
    );
    let _ = canvas.text_clipped_face(
        [pill_rect[0] + 18.0, pill_rect[1] + 2.0, pill_w - 22.0, 16.0],
        10.0,
        Face::MonoBold,
        Color::WHITE,
        TextAlign::Left,
        live_lbl,
    );

    // Vector-01 index callout top-right of preview frame.
    if theme_style.index_callouts {
        let idx_str = format!("{:02}", idx + 1);
        let idx_rect = [
            preview_rect[0] + preview_rect[2] - 32.0,
            preview_rect[1] + 8.0,
            24.0,
            18.0,
        ];
        canvas.chamfer_rect(idx_rect, 3.0, Color::rgba(10, 14, 22, 212));
        let _ = canvas.text_clipped_face(
            idx_rect,
            10.0,
            Face::MonoBold,
            palette.accent,
            TextAlign::Center,
            &idx_str,
        );
    }

    // Bottom scrim title + session ID.
    let name_w = (preview_rect[2] - 16.0).max(24.0);
    let fitted_name = fit_text_face(Face::Bold, &sess.app_name, name_w, 14.0);
    let _ = canvas.text_clipped_face(
        [
            preview_rect[0] + 8.0,
            preview_rect[1] + preview_rect[3] - 34.0,
            name_w,
            18.0,
        ],
        14.0,
        Face::Bold,
        Color::WHITE,
        TextAlign::Left,
        &fitted_name,
    );
    let fitted_id = fit_text_face(Face::Mono, &sess.session_id, name_w, 10.5);
    let _ = canvas.text_clipped_face(
        [
            preview_rect[0] + 8.0,
            preview_rect[1] + preview_rect[3] - 17.0,
            name_w,
            14.0,
        ],
        10.5,
        Face::Mono,
        Color::rgba(216, 226, 242, 232),
        TextAlign::Left,
        &fitted_id,
    );

    if theme_style.chamfer > 0.0 {
        canvas.chamfer_outline(preview_rect, 5.0, 1.0, palette.border_subtle);
    } else {
        canvas.outline(preview_rect, preview_r, 1.0, palette.border_subtle);
    }

    // Card footer with [Resume] primary button and [Stop] danger button.
    let foot_y = preview_rect[1] + preview_rect[3] + 8.0;
    let inner_w = (rect[2] - pad * 2.0).max(80.0);
    let btn_gap = 8.0_f32;
    let stop_w = (if metrics.touch { 88.0_f32 } else { 82.0_f32 }).min(inner_w * 0.42);
    let stop_x = rect[0] + rect[2] - pad - stop_w;

    if sess.can_reattach {
        let resume_w = (inner_w - stop_w - btn_gap).max(48.0);
        draw_hub_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [rect[0] + pad, foot_y, resume_w, btn_h],
                focused: focused_id == Some(attach_id.as_str()),
                active: false,
                primary: true,
                danger: false,
            },
        );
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
            rect: [stop_x, foot_y, stop_w, btn_h],
            focused: focused_id == Some(stop_id.as_str()),
            active: false,
            primary: false,
            danger: true,
        },
    );
}

/// Draws a compact horizontal 16:9 preview row for short landscape viewports.
#[expect(
    clippy::too_many_arguments,
    reason = "compact session row helper passes canvas, state, metrics, palette, session, index, rect, button height, and focus"
)]
pub(super) fn draw_session_compact_row(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    sess: &RunningSessionCard,
    _idx: usize,
    row_rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let theme_style = HubThemeStyle::for_shell(shell, state.theme_dark);
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    draw_hub_panel(
        canvas,
        shell,
        row_rect,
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

    let stop_w = if metrics.is_compact() { 76.0 } else { 88.0 };
    let attach_w = if metrics.is_compact() { 88.0 } else { 104.0 };
    let btn_y = row_rect[1] + (row_rect[3] - btn_h) * 0.5;
    let stop_x = row_rect[0] + row_rect[2] - 10.0 - stop_w;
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
                label: "Resume",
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

    // Mini 16:9 thumbnail on the left of the compact row.
    let thumb_h = (row_rect[3] - 14.0).max(28.0);
    let thumb_w = (thumb_h * 16.0 / 9.0).min(96.0);
    let thumb_rect = [
        row_rect[0] + 12.0,
        row_rect[1] + (row_rect[3] - thumb_h) * 0.5,
        thumb_w,
        thumb_h,
    ];
    let tr = theme_style.btn_radius.min(6.0);
    canvas.rounded_rect(thumb_rect, tr, Color::hex(0x0d111a));
    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            thumb_rect,
            tex_id,
            tr,
            theme_style.chamfer.min(4.0),
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else {
        canvas.icon(thumb_rect, 16.0, icons::ui::MONITOR, palette.success);
    }
    canvas.outline(thumb_rect, tr, 1.0, palette.border_subtle);
    draw_live_led_dot(
        canvas,
        [thumb_rect[0] + 8.0, thumb_rect[1] + 8.0],
        palette.success,
        state,
    );

    let text_x = thumb_rect[0] + thumb_rect[2] + 10.0;
    let avail_text_w = (text_right - text_x).max(36.0);
    let fitted_name = fit_text_face(Face::Bold, &sess.app_name, avail_text_w, 14.0);
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 10.0, avail_text_w, 20.0],
        14.0,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &fitted_name,
    );
    let fitted_id = fit_text_face(Face::Mono, &sess.session_id, avail_text_w, 11.0);
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 32.0, avail_text_w, 16.0],
        11.0,
        Face::Mono,
        palette.text_secondary,
        TextAlign::Left,
        &fitted_id,
    );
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
    use crate::contract::{ClientCapabilities, InputOwnership, ShellPolicy, UiCommand};
    use crate::input::{MouseButton, UiInput, ViewportPreset};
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
