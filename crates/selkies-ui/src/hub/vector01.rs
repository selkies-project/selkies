/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VECTOR-01 theme Session Hub renderer.
//!
//! Renders the native SealSkin Hub with VECTOR-01's precision tactical telemetry HUD visual
//! grammar: a 20px technical dot-grid backdrop with perimeter cyan/amber hairlines and corner
//! reticle ticks, a 45-degree chamfered command header with live monospace telemetry counters and
//! sharp chamfered desktop CSD window controls, chamfered technical application cards with
//! monospace index callouts (`01`, `02`, ...), bracketed uploaded app logo frames, and sharp
//! capability chips (`NVENC`, `DRI3`, `URL`), plus tactical 16:9 live monitor feed bays with
//! reticle corners, pulsing `LIVE` status LEDs, and chamfered `[ATTACH]` / `[STOP]` triggers.
//!
//! During GPU zoom transitions ([`crate::state::HubTransitionKind::ZoomIn`] and
//! [`crate::state::HubTransitionKind::ZoomOut`]), a cyan target-lock corner reticle expands or
//! contracts smoothly around [`crate::state::HubTransition::origin_rect`] while the tactical grid
//! fades cleanly. On CPU software canvases (`!canvas.is_gpu()`), every surface stays razor sharp
//! with crisp chamfered geometry and zero blur or glow passes.

use crate::contract::{ConnectionStatus, DisplayMode, Rect, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{
    HubTab, HubTransitionKind, RunningSessionCard, SealSkinAppCard, SealSkinAuthKind, UiState,
};
use crate::theme::{Color, ShellPalette};
use crate::widgets::{
    contrast_ink, fit_text, fit_text_face, palette_for_state, tinted_badge_colors,
};

use super::{
    CsdKind, HubThemeStyle, draw_live_led_dot, filter_sealskin_apps, lifted_surface, looks_like_url,
};

/// Standard 45-degree chamfer bevel cut for primary VECTOR-01 Hub panels.
const PANEL_CHAMFER: f32 = 7.0;

/// Compact 45-degree chamfer bevel cut for buttons, badges, and recessed frames.
const BTN_CHAMFER: f32 = 4.0;

/// Visual token set derived from [`ShellPalette`] for VECTOR-01's Session Hub.
#[derive(Clone, Copy)]
struct VectorHubTheme {
    dark: bool,
    palette: ShellPalette,
    well_bg: Color,
    surface_1: Color,
    surface_2: Color,
    surface_3: Color,
    cyan: Color,
    emerald: Color,
    amber: Color,
    crimson: Color,
}

impl VectorHubTheme {
    /// Builds the resolved dark or light VECTOR-01 Hub color tokens for `state`.
    fn for_state(state: &UiState) -> Self {
        let palette = palette_for_state(state);
        let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
        let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);
        let well_bg = if state.theme_dark {
            Color::hex(0x070a0f)
        } else {
            Color::hex(0x141b26)
        };
        Self {
            dark: state.theme_dark,
            palette,
            well_bg,
            surface_1,
            surface_2,
            surface_3,
            cyan: palette.accent,
            emerald: palette.success,
            amber: palette.warning,
            crimson: palette.danger,
        }
    }

    /// Returns a contrast-safe ink color over `bg`.
    fn safe_ink(&self, preferred: Color, bg: Color) -> Color {
        if preferred.contrast_ratio(bg) >= 4.5 {
            preferred
        } else {
            contrast_ink(bg, &self.palette)
        }
    }
}

/// Interactive chamfered HUD button descriptor for VECTOR-01 Hub surfaces.
struct VectorBtn<'a> {
    id: &'a str,
    role: ElementRole,
    label: &'a str,
    icon: Option<&'a str>,
    rect: [f32; 4],
    focused: bool,
    active: bool,
    primary: bool,
    danger: bool,
    hover_t: f32,
}

/// Returns VECTOR-01's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 6.0,
        btn_radius: 4.0,
        chamfer: PANEL_CHAMFER,
        specular_alpha: if theme_dark { 34 } else { 64 },
        shadow_alpha: if theme_dark { 132 } else { 44 },
        recessed_bevel: false,
        neon_stage: false,
    }
}

/// Renders VECTOR-01's 20px technical dot-grid backdrop, perimeter cyan/amber hairlines, corner
/// reticle ticks, and GPU-only restrained telemetry blooms.
pub(super) fn draw_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    enter_t: f32,
) {
    let vp = metrics.viewport_rect();
    let fade = enter_t.clamp(0.0, 1.0);
    let scale_a = |base: u8| -> u8 { (f32::from(base) * fade).round().clamp(0.0, 255.0) as u8 };

    // 20px technical dot grid across the full viewport.
    let dot_alpha = scale_a(if state.theme_dark { 26 } else { 18 });
    canvas.dot_grid(vp, 20.0, palette.accent.with_alpha(dot_alpha));

    // Subtle cyan/amber tactical perimeter frame hairlines and 4-corner reticle ticks.
    let inset = 6.0_f32;
    if vp[2] > inset * 2.0 + 40.0 && vp[3] > inset * 2.0 + 40.0 {
        let frame = [
            vp[0] + inset,
            vp[1] + inset,
            vp[2] - inset * 2.0,
            vp[3] - inset * 2.0,
        ];
        let cyan_line = palette
            .accent
            .with_alpha(scale_a(if state.theme_dark { 72 } else { 64 }));
        let amber_line =
            palette
                .warning
                .with_alpha(scale_a(if state.theme_dark { 58 } else { 52 }));
        let side_line = palette
            .border_subtle
            .with_alpha(scale_a(if state.theme_dark { 52 } else { 44 }));

        canvas.hairline_h(
            frame[0] + 18.0,
            frame[1],
            (frame[2] - 36.0).max(0.0),
            cyan_line,
        );
        canvas.hairline_h(
            frame[0] + 18.0,
            frame[1] + frame[3],
            (frame[2] - 36.0).max(0.0),
            amber_line,
        );
        canvas.hairline_v(
            frame[0],
            frame[1] + 18.0,
            (frame[3] - 36.0).max(0.0),
            side_line,
        );
        canvas.hairline_v(
            frame[0] + frame[2],
            frame[1] + 18.0,
            (frame[3] - 36.0).max(0.0),
            side_line,
        );
        draw_corner_reticles(
            canvas,
            frame,
            12.0,
            palette
                .accent
                .with_alpha(scale_a(if state.theme_dark { 154 } else { 132 })),
            palette
                .warning
                .with_alpha(scale_a(if state.theme_dark { 136 } else { 116 })),
        );
    }

    if !canvas.is_gpu() {
        return;
    }

    // Subtle GPU-only cyan top-left and amber bottom-right telemetry blooms.
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    let max_dim = vw.max(vh);
    let ac = scale_a(if state.theme_dark { 30 } else { 14 });
    let aw = scale_a(if state.theme_dark { 20 } else { 10 });
    canvas.radial_glow(
        [vw * 0.08, vh * 0.08],
        max_dim * 0.38,
        palette.accent.with_alpha(ac),
    );
    canvas.radial_glow(
        [vw * 0.92, vh * 0.92],
        max_dim * 0.34,
        palette.warning.with_alpha(aw),
    );
}

/// Renders the VECTOR-01 tactical telemetry HUD Session Hub into `canvas`.
pub(super) fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let theme = VectorHubTheme::for_state(state);
    let enter_t = if canvas.is_gpu() {
        let spring_t = state.hub_transition.current.clamp(0.0, 1.0);
        let zoom_opacity = state.hub.transition.hub_opacity();
        (spring_t * zoom_opacity).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let enter_slide_y = (1.0 - enter_t) * 12.0;

    canvas.clear(theme.palette.bg_canvas);
    draw_backdrop(canvas, state, metrics, &theme.palette, enter_t);

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() { 8.0 } else { 14.0 };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let mut cursor_y = safe[1] + if metrics.height <= 420 { 8.0 } else { 12.0 } + enter_slide_y;
    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 28.0 } else { 0.0 };
    let footer_gap = if show_footer { 8.0 } else { 0.0 };
    let bottom_limit =
        safe[1] + safe[3] - if metrics.height <= 420 { 8.0 } else { 12.0 } - footer_h - footer_gap;

    let btn_h = if metrics.touch { 48.0 } else { 34.0 };
    let gap = 6.0_f32;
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

    // 1. Chamfered VECTOR-01 Command Header (`hub_header`).
    let header_h = btn_h + 12.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    draw_command_header(
        canvas,
        state,
        metrics,
        &theme,
        header_rect,
        btn_h,
        gap,
        connected,
        show_csd,
        inline_shells,
        &allowed_shells,
        focused_id,
    );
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
            draw_vector_button(
                canvas,
                &theme,
                VectorBtn {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_code(sh),
                    icon: None,
                    rect: [sx, cursor_y, sw, strip_h],
                    focused: focused_id == Some(sh_id.as_str()),
                    active: sh == state.active_shell,
                    primary: false,
                    danger: false,
                    hover_t: card_lift(canvas, state, &sh_id),
                },
            );
        }
        canvas.end_region();
        cursor_y += strip_h + 10.0;
    }

    // 2. Tactical 4-Channel Navigation Strip (`hub_tabs`) with GPU sliding cyan indicator.
    let tab_h = btn_h;
    let tab_rect = [inner_x, cursor_y, inner_w, tab_h];
    draw_tactical_tabs(canvas, state, &theme, tab_rect, gap, focused_id);
    cursor_y += tab_h + 10.0;

    // 3. Active Hub Channel Viewport (`hub_content`).
    let content_h = (bottom_limit - cursor_y).max(60.0);
    let content_rect = [inner_x, cursor_y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "hub_content", content_rect);
    match state.hub.active_tab {
        HubTab::DirectHosts => {
            draw_direct_hosts(canvas, state, metrics, &theme, content_rect, focused_id);
        }
        HubTab::SealSkinApps => {
            draw_sealskin_apps(canvas, state, metrics, &theme, content_rect, focused_id);
        }
        HubTab::RunningSessions => {
            draw_running_sessions(canvas, state, metrics, &theme, content_rect, focused_id);
        }
        HubTab::PairConnect => {
            draw_pair_connect(canvas, state, metrics, &theme, content_rect, focused_id);
        }
    }
    canvas.end_region();

    // 4. Tactical PromptFont Telemetry Footer on roomy viewports.
    if show_footer {
        let footer_rect = [inner_x, bottom_limit + footer_gap, inner_w, footer_h];
        draw_tactical_footer(canvas, state, &theme, footer_rect);
    }

    // 5. GPU Zoom Target-Lock Reticle Choreography when ZoomIn/ZoomOut is active.
    if canvas.is_gpu() && state.hub.transition.is_active() {
        draw_zoom_target_lock(canvas, state, metrics, &theme);
    }
}

/// Renders the 45-degree chamfered command header with live SealSkin telemetry readout, inline
/// shell switcher chips, action triggers, and far-right sharp chamfered desktop CSD controls.
#[expect(
    clippy::too_many_arguments,
    reason = "command header helper receives canvas, state, metrics, theme, rect, layout flags, allowed shells, and focus"
)]
fn draw_command_header(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    btn_h: f32,
    gap: f32,
    connected: bool,
    show_csd: bool,
    inline_shells: bool,
    allowed_shells: &[UiShellId],
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "hub_header", rect);

    draw_chamfer_container(
        canvas,
        theme,
        rect,
        PANEL_CHAMFER,
        theme.surface_1,
        theme.palette.border_strong,
        1.0,
        Some(theme.cyan),
        true,
    );
    canvas.hairline_h(
        rect[0] + PANEL_CHAMFER + 2.0,
        rect[1] + 1.0,
        (rect[2] - (PANEL_CHAMFER + 2.0) * 2.0).max(0.0),
        theme.cyan.with_alpha(if theme.dark { 172 } else { 138 }),
    );
    canvas.hairline_h(
        rect[0] + PANEL_CHAMFER + 2.0,
        rect[1] + rect[3] - 1.5,
        (rect[2] - (PANEL_CHAMFER + 2.0) * 2.0).max(0.0),
        theme.palette.border_subtle,
    );

    let btn_y = rect[1] + 6.0;
    let mut right_edge = rect[0] + rect[2] - 8.0;

    // Far-right sharp chamfered desktop CSD controls (`hub:win_min`, `hub:win_max`, `hub:win_close`).
    if show_csd {
        let csd_w = if metrics.touch { 44.0 } else { 32.0 };
        let csd_gap = 4.0_f32;
        right_edge -= csd_w;
        draw_vector_csd_button(
            canvas,
            theme,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Close,
            focused_id == Some("hub:win_close"),
            card_lift(canvas, state, "hub:win_close"),
        );
        right_edge -= csd_gap + csd_w;
        draw_vector_csd_button(
            canvas,
            theme,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Maximize,
            focused_id == Some("hub:win_max"),
            card_lift(canvas, state, "hub:win_max"),
        );
        right_edge -= csd_gap + csd_w;
        draw_vector_csd_button(
            canvas,
            theme,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Minimize,
            focused_id == Some("hub:win_min"),
            card_lift(canvas, state, "hub:win_min"),
        );
        right_edge -= gap + 4.0;
        canvas.hairline_v(
            right_edge + 2.0,
            btn_y + 5.0,
            (btn_h - 10.0).max(4.0),
            theme.palette.border_strong,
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
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "hub:resume",
                role: ElementRole::Button,
                label: "RESUME",
                icon: Some(icons::ui::PLAY),
                rect: [right_edge, btn_y, resume_w, btn_h],
                focused: focused_id == Some("hub:resume"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "hub:resume"),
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
        ("LIGHT", icons::ui::SUN)
    } else {
        ("DARK", icons::ui::MOON)
    };
    draw_vector_button(
        canvas,
        theme,
        VectorBtn {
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
            hover_t: card_lift(canvas, state, "theme:toggle"),
        },
    );
    right_edge -= gap;

    let show_refresh = rect[2] >= 460.0 || !connected;
    if show_refresh {
        let refresh_w = if metrics.touch {
            if rect[2] >= 620.0 { 96.0 } else { 48.0 }
        } else if rect[2] >= 620.0 {
            88.0
        } else {
            36.0
        };
        if right_edge - refresh_w >= rect[0] + 120.0 {
            right_edge -= refresh_w;
            draw_vector_button(
                canvas,
                theme,
                VectorBtn {
                    id: "hub:refresh",
                    role: ElementRole::Button,
                    label: if refresh_w >= 80.0 { "SYNC" } else { "" },
                    icon: Some(icons::ui::REPEAT),
                    rect: [right_edge, btn_y, refresh_w, btn_h],
                    focused: focused_id == Some("hub:refresh"),
                    active: false,
                    primary: false,
                    danger: false,
                    hover_t: card_lift(canvas, state, "hub:refresh"),
                },
            );
            right_edge -= gap;
        }
    }

    // Left chamfered tactical brand medallion.
    let badge_sz = btn_h.min(30.0);
    let badge_x = rect[0] + 12.0;
    let badge_y = btn_y + (btn_h - badge_sz) * 0.5;
    let badge_rect = [badge_x, badge_y, badge_sz, badge_sz];
    let (bfg, bbg, bborder) = tinted_badge_colors(theme.cyan, theme.surface_1, &theme.palette);
    canvas.chamfer_rect(badge_rect, 4.5, bbg);
    canvas.chamfer_outline(badge_rect, 4.5, 1.0, bborder);
    draw_corner_reticles(canvas, badge_rect, 4.5, theme.cyan, theme.cyan);
    canvas.icon(badge_rect, 15.0, icons::ui::MONITOR, bfg);

    // Bold monospace VECTOR-01 Hub title.
    let title_x = badge_x + badge_sz + 10.0;
    let title_raw = "SELKIES // HUB";
    let title_w = if inline_shells {
        142.0_f32
    } else {
        (right_edge - title_x - 4.0).max(40.0)
    };
    let title_sz = if metrics.is_compact() { 13.0 } else { 15.0 };
    let fitted_title = fit_text_face(Face::MonoBold, title_raw, title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        Face::MonoBold,
        theme.palette.text_primary,
        TextAlign::Left,
        &fitted_title,
    );

    // Inline shell switcher chips on wide viewports.
    let mut left_end = title_x + title_w;
    if inline_shells {
        let shell_w = if rect[2] >= 1120.0 { 82.0 } else { 72.0 };
        let start_x = title_x + title_w + 10.0;
        let max_shell_x = right_edge - 48.0;
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = start_x + (idx as f32) * (shell_w + gap);
            if sx + shell_w > max_shell_x {
                break;
            }
            let sh_id = format!("shell:{}", sh.as_str());
            draw_vector_button(
                canvas,
                theme,
                VectorBtn {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_code(sh),
                    icon: None,
                    rect: [sx, btn_y, shell_w, btn_h],
                    focused: focused_id == Some(sh_id.as_str()),
                    active: sh == state.active_shell,
                    primary: false,
                    danger: false,
                    hover_t: card_lift(canvas, state, &sh_id),
                },
            );
            left_end = sx + shell_w;
        }
    }

    // Non-interactive monospace telemetry readout (`SEALSKIN LINK // ONLINE` + counters) placed
    // inside available header space while preserving empty drag space around header center.
    let readout_avail = right_edge - left_end - 24.0;
    if readout_avail >= 260.0 {
        let (ws_online, apps_n, live_n) = match state.hub.sealskin.as_ref() {
            Some(ws) => (ws.connected, ws.apps.len(), ws.running.len()),
            None => (false, 0, 0),
        };
        let status_str = if ws_online {
            format!("SEALSKIN LINK // ONLINE  APP:{apps_n:02}  LIVE:{live_n:02}")
        } else {
            format!(
                "SEALSKIN LINK // STANDBY  HOSTS:{:02}",
                state.hub.saved_hosts.len()
            )
        };
        let led_col = if ws_online {
            theme.emerald
        } else {
            theme.amber
        };
        let readout_w = readout_avail.min(350.0);
        // Anchor neatly to the right side of the free header band so `header[0] + header[2] * 0.55`
        // stays clear as a desktop drag region.
        let rx = (right_edge - readout_w - 8.0).max(left_end + 12.0);
        let ry = btn_y + (btn_h - 24.0) * 0.5;
        let readout_rect = [rx, ry, readout_w, 24.0];
        let well = theme.surface_2;
        canvas.chamfer_rect(readout_rect, 3.5, well);
        canvas.chamfer_outline(readout_rect, 3.5, 1.0, theme.palette.border_subtle);
        draw_live_led_dot(
            canvas,
            [readout_rect[0] + 10.0, readout_rect[1] + 12.0],
            led_col,
            state,
        );
        let text_w = (readout_w - 26.0).max(20.0);
        let fitted = fit_text_face(Face::MonoBold, &status_str, text_w, 10.0);
        let _ = canvas.text_clipped_face(
            [readout_rect[0] + 20.0, readout_rect[1] + 3.0, text_w, 18.0],
            10.0,
            Face::MonoBold,
            theme.safe_ink(if ws_online { theme.cyan } else { theme.amber }, well),
            TextAlign::Left,
            &fitted,
        );
    }

    canvas.end_region();
}

/// Renders the 4 chamfered VECTOR-01 channel tabs with a smooth GPU-animated sliding cyan
/// phosphor bar driven by `state.hub_tab_indicator`.
fn draw_tactical_tabs(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    gap: f32,
    focused_id: Option<&str>,
) {
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", rect);

    let running_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.running.len());
    let apps_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.apps.len());
    let tab_w = (rect[2] - gap * 3.0) / 4.0;

    let direct_lbl = if tab_w >= 132.0 {
        "01 DIRECT"
    } else {
        "DIRECT"
    };
    let apps_lbl = if apps_count > 0 && tab_w >= 142.0 {
        format!("02 APPS [{apps_count:02}]")
    } else if tab_w >= 120.0 {
        "02 APPS".to_owned()
    } else {
        "APPS".to_owned()
    };
    let sessions_lbl = if running_count > 0 && tab_w >= 152.0 {
        format!("03 FEEDS [{running_count:02}]")
    } else if tab_w >= 126.0 {
        "03 FEEDS".to_owned()
    } else {
        "FEEDS".to_owned()
    };
    let pair_lbl = if tab_w >= 124.0 { "04 PAIR" } else { "PAIR" };

    let tabs = [
        (
            HubTab::DirectHosts,
            "hub:tab:0",
            direct_lbl,
            icons::ui::MONITOR,
        ),
        (
            HubTab::SealSkinApps,
            "hub:tab:1",
            apps_lbl.as_str(),
            icons::ui::GRID,
        ),
        (
            HubTab::RunningSessions,
            "hub:tab:2",
            sessions_lbl.as_str(),
            icons::ui::PLAY,
        ),
        (HubTab::PairConnect, "hub:tab:3", pair_lbl, icons::ui::QR),
    ];

    for (idx, (tab_kind, tab_id, label, icon_glyph)) in tabs.into_iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tab_w + gap);
        let active = state.hub.active_tab == tab_kind;
        let show_icon = tab_w >= 102.0;
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: tab_id,
                role: ElementRole::Tab,
                label,
                icon: if show_icon { Some(icon_glyph) } else { None },
                rect: [tx, rect[1], tab_w, rect[3]],
                focused: focused_id == Some(tab_id),
                active,
                primary: false,
                danger: false,
                hover_t: card_lift(canvas, state, tab_id),
            },
        );
    }

    // Smooth GPU sliding cyan telemetry indicator bar along the bottom edge of the active tab.
    let tab_pos = if canvas.is_gpu() {
        state.hub_tab_indicator.current.clamp(0.0, 3.0)
    } else {
        state.hub.active_tab.index() as f32
    };
    let ind_tab_x = rect[0] + tab_pos * (tab_w + gap);
    let bar_w = (tab_w * 0.56).clamp(28.0, 112.0);
    let bar_x = ind_tab_x + (tab_w - bar_w) * 0.5;
    let bar_h = 2.5_f32;
    let bar_y = rect[1] + rect[3] - bar_h - 0.5;
    if canvas.is_gpu() {
        canvas.focus_glow(
            [bar_x, bar_y, bar_w, bar_h],
            1.0,
            6.0,
            theme.cyan.with_alpha(148),
        );
    }
    canvas.fill_rect([bar_x, bar_y, bar_w, bar_h], theme.cyan);

    canvas.end_region();
}

/// Renders saved direct Selkies endpoints as chamfered technical cards with index tags (`01`, `02`),
/// `WEBRTC`/`WS` transport chips, `TLS PINNED` status, and cyan hover elevation.
fn draw_direct_hosts(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };

    if state.hub.saved_hosts.is_empty() {
        draw_chamfer_container(
            canvas,
            theme,
            area,
            PANEL_CHAMFER,
            theme.surface_1,
            theme.palette.border_strong,
            1.0,
            Some(theme.amber),
            false,
        );
        draw_corner_reticles(
            canvas,
            inset_rect(area, 6.0),
            10.0,
            theme.amber.with_alpha(140),
            theme.cyan.with_alpha(120),
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [area[0] + pad_x, area[1] + 18.0, 20.0, 20.0],
            18.0,
            icons::ui::PLUG,
            theme.amber,
        );
        let title = fit_text_face(
            Face::MonoBold,
            "NO DIRECT ENDPOINTS REGISTERED",
            (inner_w - 28.0).max(0.0),
            14.0,
        );
        let _ = canvas.text_clipped_face(
            [
                area[0] + pad_x + 28.0,
                area[1] + 18.0,
                (inner_w - 28.0).max(0.0),
                22.0,
            ],
            14.0,
            Face::MonoBold,
            theme.palette.text_primary,
            TextAlign::Left,
            &title,
        );
        let msg = fit_text(
            "Pair a Selkies server to register direct WebRTC or WebSockets endpoints.",
            inner_w,
            12.5,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 46.0, inner_w, 20.0],
            12.5,
            Face::Regular,
            theme.palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "PAIR HOST",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 76.0, 160.0, btn_h],
                focused: focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "modal:pair"),
            },
        );
        return;
    }

    let mut grid_y = area[1];
    if area[3] >= 180.0 {
        let count_tag = format!("{:02} REGISTERED", state.hub.saved_hosts.len());
        draw_section_header(
            canvas,
            theme,
            [area[0], grid_y, area[2], 18.0],
            "SYS // DIRECT SELKIES ENDPOINTS",
            &count_tag,
            theme.cyan,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = 12.0_f32;
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 220.0 { 92.0 } else { 112.0 };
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
        let lift = card_lift(canvas, state, &action_id);
        let bg = card_surface_fill(theme, is_focused, lift);
        let ink = contrast_ink(bg, &theme.palette);
        let transport_tint = match host.transport {
            TransportKind::WebRtc => theme.emerald,
            TransportKind::WebSockets => theme.cyan,
        };

        draw_card_glow_and_shell(
            canvas,
            theme,
            rect,
            bg,
            is_focused,
            lift,
            if is_focused {
                theme.cyan
            } else {
                transport_tint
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
        let mut badge_right = x + col_w - pad_x;

        // Bold monospace index callout (`01`, `02`, ...).
        if col_w >= 250.0 {
            let idx_str = format!("{:02}", idx + 1);
            let idx_w = 26.0;
            badge_right -= idx_w;
            draw_index_tag(
                canvas,
                theme,
                [badge_right, top_y, idx_w, badge_h],
                &idx_str,
                is_focused || lift > 0.25,
            );
            badge_right -= 6.0;
        }

        if host.tls_fingerprint.is_some() && col_w >= 340.0 {
            let tls_w = chamfer_tag_width(canvas, "TLS PIN", badge_h);
            badge_right -= tls_w;
            draw_chamfer_tag(
                canvas,
                theme,
                [badge_right, top_y, tls_w, badge_h],
                "TLS PIN",
                theme.emerald,
                bg,
            );
            badge_right -= 6.0;
        }

        let transport_label = match host.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "WEBRTC",
        };
        let tr_w = chamfer_tag_width(canvas, transport_label, badge_h);
        badge_right -= tr_w;
        draw_chamfer_tag(
            canvas,
            theme,
            [badge_right, top_y, tr_w, badge_h],
            transport_label,
            transport_tint,
            bg,
        );

        // Bracketed host monitor icon frame.
        let icon_box = 28.0_f32;
        let icon_rect = [x + pad_x, top_y, icon_box, icon_box];
        let (ifg, ibg, iborder) = tinted_badge_colors(transport_tint, bg, &theme.palette);
        canvas.chamfer_rect(icon_rect, 4.0, ibg);
        canvas.chamfer_outline(icon_rect, 4.0, 1.0, iborder);
        draw_corner_reticles(canvas, icon_rect, 4.0, transport_tint, transport_tint);
        canvas.icon(icon_rect, 14.0, icons::ui::MONITOR, ifg);

        let title_x = x + pad_x + icon_box + 10.0;
        let title_w = (badge_right - title_x - 8.0).max(32.0);
        let fitted_title = fit_text_face(Face::Bold, &host.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 2.0, title_w, 22.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );

        // Monospace endpoint URL.
        let url_y = top_y + 34.0;
        let url_w = (col_w - pad_x * 2.0).max(0.0);
        let fitted_url = fit_text_face(Face::Mono, &host.url, url_w, 12.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x, url_y, url_w, 18.0],
            12.0,
            Face::Mono,
            theme.palette.text_secondary,
            TextAlign::Left,
            &fitted_url,
        );

        // Bottom tactical status hairline + TLS/direct indicator + [CONNECT] cue.
        let foot_y = y + card_h - 24.0;
        canvas.hairline_h(
            x + pad_x,
            foot_y - 5.0,
            (col_w - pad_x * 2.0).max(0.0),
            theme.palette.border_subtle,
        );
        let (foot_icon, foot_col, status_str) = if host.tls_fingerprint.is_some() {
            (icons::ui::SHIELD, theme.emerald, "TLS PINNED CERTIFICATE")
        } else {
            (icons::ui::PLUG, theme.palette.text_muted, "DIRECT ENDPOINT")
        };
        canvas.icon(
            [x + pad_x, foot_y + 1.0, 14.0, 14.0],
            13.0,
            foot_icon,
            foot_col,
        );

        let show_cta = col_w >= 260.0;
        let cta_w = if show_cta { 82.0 } else { 0.0 };
        let status_w = (col_w - pad_x * 2.0 - 20.0 - cta_w).max(20.0);
        let fitted_status = fit_text_face(Face::Mono, status_str, status_w, 10.5);
        let _ = canvas.text_clipped_face(
            [x + pad_x + 20.0, foot_y, status_w, 16.0],
            10.5,
            Face::Mono,
            theme.palette.text_muted,
            TextAlign::Left,
            &fitted_status,
        );

        if show_cta {
            let cta_x = x + col_w - pad_x - cta_w;
            let cta_col = if is_focused || lift > 0.25 {
                theme.safe_ink(theme.cyan, bg)
            } else {
                theme.palette.text_secondary
            };
            let _ = canvas.text_clipped_face(
                [cta_x, foot_y, cta_w - 14.0, 16.0],
                10.5,
                Face::MonoBold,
                cta_col,
                TextAlign::Right,
                "[CONNECT]",
            );
            canvas.icon(
                [x + col_w - pad_x - 12.0, foot_y + 1.0, 12.0, 14.0],
                12.0,
                icons::ui::CHEVRON_RIGHT,
                cta_col,
            );
        }
    }
}

/// Renders the SealSkin application catalog with a tactical chamfered search/URL filter bar,
/// live launch progress readout, bold monospace index tags (`01`, `02`, ...), bracketed uploaded
/// app logo frames, and sharp monospace capability tags (`NVENC`, `DRI3`, `URL`).
fn draw_sealskin_apps(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };

    let Some(ws) = state.hub.sealskin.as_ref() else {
        draw_chamfer_container(
            canvas,
            theme,
            area,
            PANEL_CHAMFER,
            theme.surface_1,
            theme.palette.border_strong,
            1.0,
            Some(theme.amber),
            false,
        );
        draw_corner_reticles(
            canvas,
            inset_rect(area, 6.0),
            10.0,
            theme.amber.with_alpha(140),
            theme.cyan.with_alpha(120),
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [area[0] + pad_x, area[1] + 18.0, 20.0, 20.0],
            18.0,
            icons::ui::GRID,
            theme.amber,
        );
        let title = fit_text_face(
            Face::MonoBold,
            "SEALSKIN LINK // UNLINKED",
            (inner_w - 28.0).max(0.0),
            14.0,
        );
        let _ = canvas.text_clipped_face(
            [
                area[0] + pad_x + 28.0,
                area[1] + 18.0,
                (inner_w - 28.0).max(0.0),
                22.0,
            ],
            14.0,
            Face::MonoBold,
            theme.palette.text_primary,
            TextAlign::Left,
            &title,
        );
        let msg = fit_text(
            "Open Pair to link an Application Key or Key-File E2EE v2 workspace.",
            inner_w,
            12.5,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 46.0, inner_w, 20.0],
            12.5,
            Face::Regular,
            theme.palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "hub:tab:3",
                role: ElementRole::Button,
                label: "OPEN PAIR",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 76.0, 160.0, btn_h],
                focused: focused_id == Some("hub:tab:3"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "hub:tab:3"),
            },
        );
        return;
    };

    let mut grid_y = area[1];

    // 1. Tactical Search / Quick-Launch URL Filter Input Bar (column-0 aligned for clean 4-way nav).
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
        let grid_gap = 12.0_f32;
        let preview_cols: usize = if area[2] >= 960.0 {
            3
        } else if area[2] >= 580.0 {
            2
        } else {
            1
        };
        let search_slot_w = if preview_cols >= 2 {
            let col0_w = (area[2] - grid_gap * ((preview_cols - 1) as f32)) / (preview_cols as f32);
            (col0_w - 4.0).clamp(200.0, 440.0).min(area[2])
        } else {
            area[2]
        };
        let input_w = (search_slot_w - clear_w - search_gap).max(80.0);
        let input_rect = [area[0], grid_y, input_w, search_h];
        let search_focused = focused_id == Some("hub:search");
        let input_bg = theme.surface_2;
        let input_ink = contrast_ink(input_bg, &theme.palette);

        if search_focused && canvas.is_gpu() {
            canvas.focus_glow(input_rect, BTN_CHAMFER, 8.0, theme.cyan.with_alpha(142));
        }
        draw_chamfer_container(
            canvas,
            theme,
            input_rect,
            BTN_CHAMFER,
            input_bg,
            if search_focused {
                theme.cyan
            } else if is_url_query {
                theme.emerald
            } else {
                theme.palette.border_strong
            },
            if search_focused { 2.0 } else { 1.0 },
            if is_url_query {
                Some(theme.emerald)
            } else if search_focused {
                Some(theme.cyan)
            } else {
                None
            },
            false,
        );
        canvas.tag_element(
            "hub:search",
            ElementRole::Input,
            if has_query {
                query
            } else {
                "Filter apps or paste URL"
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
                theme.emerald
            } else if search_focused {
                theme.cyan
            } else {
                theme.palette.text_muted
            },
        );

        let url_pill_w = if is_url_query && input_w >= 250.0 {
            chamfer_tag_width(canvas, "URL", 20.0)
        } else {
            0.0
        };
        if url_pill_w > 0.0 {
            draw_chamfer_tag(
                canvas,
                theme,
                [
                    input_rect[0] + input_w - 10.0 - url_pill_w,
                    input_rect[1] + (search_h - 20.0) * 0.5,
                    url_pill_w,
                    20.0,
                ],
                "URL",
                theme.emerald,
                input_bg,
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
            "FILTER APPS OR PASTE URL..."
        };
        let display_col = if has_query {
            input_ink
        } else {
            theme.palette.text_muted
        };
        let fitted = fit_text_face(Face::Mono, display_str, text_w, 12.0);
        let _ = canvas.text_clipped_face(
            [text_x, input_rect[1] + 4.0, text_w, search_h - 8.0],
            12.0,
            Face::Mono,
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
            draw_vector_button(
                canvas,
                theme,
                VectorBtn {
                    id: "hub:search_clear",
                    role: ElementRole::Button,
                    label: "",
                    icon: Some(icons::ui::CLOSE),
                    rect: clear_rect,
                    focused: focused_id == Some("hub:search_clear"),
                    active: false,
                    primary: false,
                    danger: false,
                    hover_t: card_lift(canvas, state, "hub:search_clear"),
                },
            );
        }

        // Right-aligned SealSkin link telemetry & auth chip on multi-column viewports.
        let meta_x = area[0] + search_slot_w + 12.0;
        let meta_w = (area[0] + area[2] - meta_x).max(0.0);
        if meta_w >= 120.0 {
            let auth_tag = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => "APP KEY",
                SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
            };
            let auth_w = chamfer_tag_width(canvas, auth_tag, 20.0);
            let auth_x = area[0] + area[2] - auth_w;
            draw_chamfer_tag(
                canvas,
                theme,
                [auth_x, grid_y + (search_h - 20.0) * 0.5, auth_w, 20.0],
                auth_tag,
                theme.cyan,
                theme.palette.bg_canvas,
            );
            let url_w = (auth_x - meta_x - 8.0).max(0.0);
            if url_w >= 64.0 {
                let fitted_ws = fit_text_face(Face::Mono, &ws.server_url, url_w, 11.0);
                let _ = canvas.text_clipped_face(
                    [meta_x, grid_y + 4.0, url_w, search_h - 8.0],
                    11.0,
                    Face::Mono,
                    theme.palette.text_muted,
                    TextAlign::Right,
                    &fitted_ws,
                );
            }
        }

        grid_y += search_h + 10.0;
    }

    // 2. Live container deployment telemetry banner.
    if let Some(launch) = ws.active_launch.as_ref()
        && area[1] + area[3] - grid_y >= 136.0
    {
        let banner_h = 50.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        draw_chamfer_container(
            canvas,
            theme,
            banner,
            5.0,
            theme.surface_2,
            theme.cyan,
            1.0,
            Some(theme.cyan),
            false,
        );
        canvas.icon(
            [area[0] + 12.0, grid_y + 9.0, 16.0, 16.0],
            14.0,
            icons::ui::PLAY,
            theme.cyan,
        );
        let pct_str = format!("{:02}%", launch.pct.min(100));
        let pct_w = 46.0_f32;
        let label = format!("DEPLOY // {}: {}", launch.app_name, launch.stage);
        let label_w = (area[2] - 40.0 - pct_w).max(0.0);
        let fitted = fit_text_face(Face::MonoBold, &label, label_w, 11.5);
        let _ = canvas.text_clipped_face(
            [area[0] + 34.0, grid_y + 7.0, label_w, 18.0],
            11.5,
            Face::MonoBold,
            theme.palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 12.0 - pct_w, grid_y + 7.0, pct_w, 18.0],
            11.5,
            Face::MonoBold,
            theme.safe_ink(theme.cyan, theme.surface_2),
            TextAlign::Right,
            &pct_str,
        );
        let track = [
            area[0] + 12.0,
            grid_y + 32.0,
            (area[2] - 24.0).max(10.0),
            8.0,
        ];
        draw_tactical_progress_bar(canvas, theme, track, launch.pct);
        grid_y += banner_h + 10.0;
    }

    let (filtered_apps, url_filtered) = filter_sealskin_apps(&ws.apps, &state.hub.search_query);

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 140.0 {
        let header_title = if url_filtered {
            "URL FILTER // COMPATIBLE APPLICATIONS"
        } else {
            "CATALOG // SEALSKIN APPLICATIONS"
        };
        let count_tag = format!("{:02} AVAILABLE", filtered_apps.len());
        draw_section_header(
            canvas,
            theme,
            [area[0], grid_y, area[2], 18.0],
            header_title,
            &count_tag,
            theme.cyan,
        );
        grid_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    if filtered_apps.is_empty() {
        let empty_rect = [area[0], grid_y, area[2], avail_h.clamp(60.0, 128.0)];
        draw_chamfer_container(
            canvas,
            theme,
            empty_rect,
            PANEL_CHAMFER,
            theme.surface_1,
            theme.palette.border_subtle,
            1.0,
            None,
            false,
        );
        let msg = if state.hub.search_query.trim().is_empty() {
            "NO APPLICATIONS PUBLISHED IN THIS SEALSKIN CATALOG."
        } else {
            "NO APPLICATIONS MATCH CURRENT FILTER."
        };
        let text_w = (empty_rect[2] - 32.0).max(20.0);
        let _ = canvas.text_clipped_face(
            [empty_rect[0] + 16.0, empty_rect[1] + 18.0, text_w, 20.0],
            12.0,
            Face::Mono,
            theme.palette.text_secondary,
            TextAlign::Left,
            &fit_text_face(Face::Mono, msg, text_w, 12.0),
        );
        return;
    }

    let gap = 12.0_f32;
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 580.0 {
        2
    } else {
        1
    };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 190.0 { 86.0 } else { 112.0 };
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
        let lift = card_lift(canvas, state, &action_id);
        let card_launch = ws
            .active_launch
            .as_ref()
            .filter(|l| l.app_name.eq_ignore_ascii_case(&app.name));
        let bg = card_surface_fill(theme, is_focused, lift);
        let ink = contrast_ink(bg, &theme.palette);
        let accent_bar_col = if app.running_count > 0 {
            theme.emerald
        } else if card_launch.is_some() || is_focused || lift > 0.25 {
            theme.cyan
        } else {
            theme.palette.border_strong
        };

        draw_card_glow_and_shell(canvas, theme, rect, bg, is_focused, lift, accent_bar_col);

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
        let logo_sz = if card_h >= 100.0 { 40.0 } else { 32.0 };
        let logo_rect = [x + pad_x, top_y, logo_sz, logo_sz];
        draw_bracketed_app_logo(
            canvas,
            state,
            theme,
            bg,
            app,
            logo_rect,
            is_focused || lift > 0.25,
        );

        // Top-right bold monospace index tag (`01`, `02`, ...) + live status chip.
        let badge_h = 20.0_f32;
        let mut right_cursor = x + col_w - pad_x;
        if col_w >= 210.0 {
            let idx_str = format!("{:02}", idx + 1);
            let idx_w = 26.0;
            right_cursor -= idx_w;
            draw_index_tag(
                canvas,
                theme,
                [right_cursor, top_y, idx_w, badge_h],
                &idx_str,
                is_focused || lift > 0.25,
            );
            right_cursor -= 6.0;
        }
        if col_w >= 240.0 {
            let status_lbl = if app.running_count > 0 {
                format!("{} LIVE", app.running_count)
            } else {
                "READY".to_owned()
            };
            let sw = chamfer_tag_width(canvas, &status_lbl, badge_h);
            right_cursor -= sw;
            if app.running_count > 0 {
                draw_chamfer_tag(
                    canvas,
                    theme,
                    [right_cursor, top_y, sw, badge_h],
                    &status_lbl,
                    theme.emerald,
                    bg,
                );
            } else {
                draw_muted_chamfer_tag(
                    canvas,
                    theme,
                    [right_cursor, top_y, sw, badge_h],
                    &status_lbl,
                );
            }
            right_cursor -= 6.0;
        }

        // App name + uppercase monospace category beside bracketed logo frame.
        let title_x = x + pad_x + logo_sz + 10.0;
        let title_w = (right_cursor - title_x).max(24.0);
        let fitted_name = fit_text_face(Face::Bold, &app.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 1.0, title_w, 20.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_name,
        );
        let cat_upper = app.category.to_ascii_uppercase();
        let cat_w = (x + col_w - pad_x - title_x).max(24.0);
        let fitted_cat = fit_text_face(Face::Mono, &cat_upper, cat_w, 10.5);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 22.0, cat_w, 16.0],
            10.5,
            Face::Mono,
            theme.palette.text_secondary,
            TextAlign::Left,
            &fitted_cat,
        );

        // Bottom row: inline launch bar OR sharp monospace capability chips (`NVENC`, `DRI3`, `URL`).
        if let Some(launch) = card_launch {
            let prog_y = y + card_h - 18.0;
            let track = [x + pad_x, prog_y, (col_w - pad_x * 2.0).max(20.0), 7.0];
            draw_tactical_progress_bar(canvas, theme, track, launch.pct);
        } else {
            let chip_y = y + card_h - 27.0;
            let chip_h = 18.0_f32;
            canvas.hairline_h(
                x + pad_x,
                chip_y - 5.0,
                (col_w - pad_x * 2.0).max(0.0),
                theme.palette.border_subtle,
            );
            let mut chip_x = x + pad_x;
            let show_launch_txt = col_w >= 260.0;
            let launch_cue_w = if show_launch_txt { 74.0 } else { 20.0 };
            let chip_limit = x + col_w - pad_x - launch_cue_w;

            let caps_list: [(&str, Color, bool); 3] = [
                ("NVENC", theme.emerald, app.nvidia_support),
                ("DRI3", theme.cyan, app.dri3_support),
                ("URL", theme.amber, app.url_support),
            ];
            for (label, tint, enabled) in caps_list {
                if !enabled {
                    continue;
                }
                let cw = chamfer_tag_width(canvas, label, chip_h);
                if chip_x + cw > chip_limit {
                    break;
                }
                draw_chamfer_tag(canvas, theme, [chip_x, chip_y, cw, chip_h], label, tint, bg);
                chip_x += cw + 5.0;
            }

            let cue_col = if is_focused || lift > 0.25 {
                theme.safe_ink(theme.cyan, bg)
            } else {
                theme.palette.text_secondary
            };
            if show_launch_txt {
                let _ = canvas.text_clipped_face(
                    [
                        x + col_w - pad_x - launch_cue_w,
                        chip_y + 1.0,
                        launch_cue_w - 16.0,
                        16.0,
                    ],
                    10.0,
                    Face::MonoBold,
                    cue_col,
                    TextAlign::Right,
                    "[LAUNCH]",
                );
            }
            canvas.icon(
                [x + col_w - pad_x - 14.0, chip_y + 2.0, 14.0, 14.0],
                12.5,
                icons::ui::PLAY,
                cue_col,
            );
        }
    }
}

/// Renders an uploaded RGBA8 app logo (`state.hub_app_logo`) or themed Phosphor fallback inside
/// a recessed chamfered frame accented with 4-corner tactical brackets.
fn draw_bracketed_app_logo(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &VectorHubTheme,
    card_bg: Color,
    app: &SealSkinAppCard,
    rect: [f32; 4],
    highlighted: bool,
) {
    let bracket_col = if highlighted {
        theme.cyan
    } else if app.running_count > 0 {
        theme.emerald
    } else {
        theme.palette.border_strong
    };

    if let Some((tex_id, img)) = state.hub_app_logo(&app.id) {
        canvas.chamfer_rect(rect, 4.0, theme.well_bg);
        let inset_logo = inset_rect(rect, 2.0);
        canvas.image_rgba(
            inset_logo,
            tex_id,
            2.0,
            3.0,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            false,
        );
        canvas.chamfer_outline(rect, 4.0, 1.0, theme.palette.border_subtle);
        draw_corner_reticles(canvas, rect, 6.0, bracket_col, bracket_col);
        return;
    }

    let app_tint = if app.running_count > 0 {
        theme.emerald
    } else if app.url_support {
        theme.amber
    } else {
        theme.cyan
    };
    let (ifg, ibg, iborder) = tinted_badge_colors(app_tint, card_bg, &theme.palette);
    canvas.chamfer_rect(rect, 4.0, ibg);
    canvas.chamfer_outline(rect, 4.0, 1.0, iborder);
    draw_corner_reticles(canvas, rect, 5.5, bracket_col, bracket_col);
    let glyph = if app.category.eq_ignore_ascii_case("browser") || app.url_support {
        icons::ui::MONITOR
    } else if app.category.eq_ignore_ascii_case("gaming") {
        icons::ui::GAMEPAD
    } else if app.category.eq_ignore_ascii_case("development") {
        icons::ui::TERMINAL
    } else {
        icons::ui::GRID
    };
    canvas.icon(rect, (rect[3] * 0.50).clamp(14.0, 20.0), glyph, ifg);
}

/// Renders active SealSkin sessions as tactical 16:9 live monitor feed bays with reticle corner
/// ticks, pulsing `LIVE` telemetry indicators, and sharp chamfered `[ATTACH]` / `[STOP]` triggers.
fn draw_running_sessions(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let btn_h = if metrics.touch { 48.0 } else { 34.0 };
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

    // Active background stream telemetry banner when connected and height permits.
    let banner_h = btn_h + 18.0;
    if connected && area[3] >= banner_h + 150.0 {
        let banner_rect = [area[0], cursor_y, area[2], banner_h];
        let banner_bg = theme.palette.accent_soft.blend_over(theme.surface_1);
        draw_chamfer_container(
            canvas,
            theme,
            banner_rect,
            PANEL_CHAMFER,
            banner_bg,
            theme.emerald,
            1.5,
            Some(theme.emerald),
            true,
        );

        let resume_w = if metrics.is_compact() { 116.0 } else { 154.0 };
        let resume_x = banner_rect[0] + banner_rect[2] - 10.0 - resume_w;
        let resume_y = banner_rect[1] + (banner_h - btn_h) * 0.5;
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "hub:resume_session",
                role: ElementRole::Button,
                label: if metrics.is_compact() {
                    "RESUME"
                } else {
                    "RESUME FEED"
                },
                icon: Some(icons::ui::PLAY),
                rect: [resume_x, resume_y, resume_w, btn_h],
                focused: focused_id == Some("hub:resume_session"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "hub:resume_session"),
            },
        );

        draw_live_led_dot(
            canvas,
            [banner_rect[0] + 22.0, banner_rect[1] + banner_h * 0.5],
            theme.emerald,
            state,
        );

        let text_x = banner_rect[0] + 36.0;
        let text_w = (resume_x - text_x - 10.0).max(32.0);
        let title_ink = contrast_ink(banner_bg, &theme.palette);
        let headline = fit_text_face(
            Face::MonoBold,
            "ACTIVE STREAM // LIVE IN BACKGROUND",
            text_w,
            12.5,
        );
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 9.0, text_w, 18.0],
            12.5,
            Face::MonoBold,
            title_ink,
            TextAlign::Left,
            &headline,
        );
        let sub = fit_text(
            "Session telemetry link remains active while you manage bays or launch apps.",
            text_w,
            11.0,
        );
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 28.0, text_w, 16.0],
            11.0,
            Face::Regular,
            theme.palette.text_secondary,
            TextAlign::Left,
            &sub,
        );
        cursor_y += banner_h + 10.0;
    }

    if running.is_empty() {
        let empty_h = (area[1] + area[3] - cursor_y).max(60.0);
        let empty_rect = [area[0], cursor_y, area[2], empty_h];
        draw_chamfer_container(
            canvas,
            theme,
            empty_rect,
            PANEL_CHAMFER,
            theme.surface_1,
            theme.palette.border_subtle,
            1.0,
            None,
            false,
        );
        draw_corner_reticles(
            canvas,
            inset_rect(empty_rect, 6.0),
            10.0,
            theme.palette.border_strong,
            theme.palette.border_strong,
        );
        let pad_x = 18.0_f32;
        let inner_w = (empty_rect[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [empty_rect[0] + pad_x, empty_rect[1] + 18.0, 18.0, 18.0],
            16.0,
            icons::ui::MONITOR,
            theme.palette.text_muted,
        );
        let msg = fit_text_face(
            Face::Mono,
            "NO ACTIVE MONITOR FEEDS // STANDBY",
            (inner_w - 26.0).max(0.0),
            12.5,
        );
        let _ = canvas.text_clipped_face(
            [
                empty_rect[0] + pad_x + 26.0,
                empty_rect[1] + 17.0,
                (inner_w - 26.0).max(0.0),
                22.0,
            ],
            12.5,
            Face::Mono,
            theme.palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let remaining_h = (area[1] + area[3] - cursor_y).max(0.0);
    if remaining_h >= 160.0 {
        let count_tag = format!("{:02} LIVE BAYS", running.len());
        draw_section_header(
            canvas,
            theme,
            [area[0], cursor_y, area[2], 18.0],
            "MONITOR BAYS // LIVE SESSION FEEDS",
            &count_tag,
            theme.emerald,
        );
        cursor_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - cursor_y).max(0.0);
    let gap = 12.0_f32;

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
        let ideal_preview_h = ((col_w - 16.0) * 9.0 / 16.0).clamp(96.0, 186.0);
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
            draw_monitor_feed_bay(
                canvas,
                state,
                metrics,
                theme,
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
            draw_compact_monitor_row(
                canvas,
                state,
                metrics,
                theme,
                sess,
                idx,
                [area[0], y, area[2], row_h],
                btn_h,
                focused_id,
            );
        }
    }
}

/// Renders one tactical 16:9 live monitor feed bay with reticle corner ticks, pulsing `LIVE`
/// telemetry indicator, bay channel index (`CH-01`), live preview frame (`hub_session_preview`),
/// and sharp chamfered `[ATTACH]` / `[STOP]` buttons.
#[expect(
    clippy::too_many_arguments,
    reason = "monitor feed bay renderer passes canvas, state, metrics, theme, session, index, rect, preview height, button height, and focus"
)]
fn draw_monitor_feed_bay(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    sess: &RunningSessionCard,
    idx: usize,
    rect: [f32; 4],
    preview_h: f32,
    btn_h: f32,
    focused_id: Option<&str>,
) {
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let card_focused =
        focused_id == Some(attach_id.as_str()) || focused_id == Some(stop_id.as_str());
    let lift = card_lift(canvas, state, &attach_id).max(card_lift(canvas, state, &stop_id));

    if canvas.is_gpu() && (card_focused || lift > 0.05) {
        let glow_a = if card_focused {
            148
        } else {
            (96.0 * lift).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(
            rect,
            PANEL_CHAMFER,
            10.0 + lift * 4.0,
            theme.cyan.with_alpha(glow_a),
        );
    }

    draw_chamfer_container(
        canvas,
        theme,
        rect,
        PANEL_CHAMFER,
        theme.surface_1,
        if card_focused {
            theme.cyan
        } else if lift > 0.25 {
            theme.palette.border_strong
        } else {
            theme.palette.border_subtle
        },
        if card_focused { 1.5 } else { 1.0 },
        Some(theme.emerald),
        true,
    );

    // 16:9 Live Monitor Feed Viewport.
    let pad = 8.0_f32;
    let preview_rect = [
        rect[0] + pad,
        rect[1] + pad,
        (rect[2] - pad * 2.0).max(40.0),
        preview_h,
    ];
    canvas.chamfer_rect(preview_rect, 4.5, theme.well_bg);

    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            preview_rect,
            tex_id,
            3.0,
            4.5,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else {
        // Subtle technical reticle grid inside empty monitor well before first frame arrives.
        canvas.dot_grid(preview_rect, 16.0, theme.cyan.with_alpha(20));
        if let Some((logo_tex, logo_img)) = state.hub_app_logo(&sess.app_id) {
            let logo_sz = (preview_h * 0.42).clamp(32.0, 54.0);
            let lr = [
                preview_rect[0] + (preview_rect[2] - logo_sz) * 0.5,
                preview_rect[1] + (preview_rect[3] - logo_sz) * 0.40,
                logo_sz,
                logo_sz,
            ];
            canvas.image_rgba(
                lr,
                logo_tex,
                4.0,
                3.0,
                Color::WHITE,
                Some((logo_img.width, logo_img.height, logo_img.rgba.as_slice())),
                false,
            );
        } else {
            let icon_sz = (preview_h * 0.34).clamp(24.0, 40.0);
            canvas.icon(
                [
                    preview_rect[0],
                    preview_rect[1],
                    preview_rect[2],
                    preview_rect[3] * 0.72,
                ],
                icon_sz,
                icons::ui::MONITOR,
                theme.cyan.with_alpha(92),
            );
        }
    }

    // Bottom dark telemetry scrim over the 16:9 feed for high-contrast app name & session ID.
    let scrim_h = (preview_h * 0.46).clamp(36.0, 60.0);
    let scrim_rect = [
        preview_rect[0],
        preview_rect[1] + preview_rect[3] - scrim_h,
        preview_rect[2],
        scrim_h,
    ];
    canvas.grad_v(
        scrim_rect,
        2.0,
        Color::rgba(7, 10, 15, 20),
        Color::rgba(7, 10, 15, 228),
    );

    // Top-left pulsing LIVE telemetry indicator tag.
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let led_col = if is_starting {
        theme.amber
    } else {
        Color::hex(0x22e58b)
    };
    let live_lbl = if is_starting { "INIT" } else { "LIVE" };
    let pill_w = chamfer_tag_width(canvas, live_lbl, 20.0) + 14.0;
    let pill_rect = [preview_rect[0] + 8.0, preview_rect[1] + 8.0, pill_w, 20.0];
    canvas.chamfer_rect(pill_rect, 3.0, Color::rgba(8, 12, 18, 228));
    canvas.chamfer_outline(pill_rect, 3.0, 1.0, led_col.with_alpha(164));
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

    // Top-right channel index callout (`CH-01`, `CH-02`, ...).
    let ch_lbl = format!("CH-{:02}", idx + 1);
    let ch_w = chamfer_tag_width(canvas, &ch_lbl, 20.0);
    let ch_rect = [
        preview_rect[0] + preview_rect[2] - ch_w - 8.0,
        preview_rect[1] + 8.0,
        ch_w,
        20.0,
    ];
    canvas.chamfer_rect(ch_rect, 3.0, Color::rgba(8, 12, 18, 220));
    canvas.chamfer_outline(ch_rect, 3.0, 1.0, theme.cyan.with_alpha(140));
    let _ = canvas.text_clipped_face(
        ch_rect,
        10.0,
        Face::MonoBold,
        Color::hex(0x00e5ff),
        TextAlign::Center,
        &ch_lbl,
    );

    // Bottom scrim title + monospace session ID.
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
        Color::rgba(208, 226, 244, 232),
        TextAlign::Left,
        &fitted_id,
    );

    // Crisp 4-corner reticle brackets and midpoint ticks framing the 16:9 monitor bay.
    canvas.chamfer_outline(preview_rect, 4.5, 1.0, theme.palette.border_strong);
    let ret_col = if card_focused || lift > 0.25 {
        theme.cyan
    } else {
        theme.cyan.with_alpha(150)
    };
    draw_corner_reticles(canvas, inset_rect(preview_rect, 2.0), 9.0, ret_col, ret_col);
    let mid_x = preview_rect[0] + preview_rect[2] * 0.5;
    canvas.hairline_v(mid_x, preview_rect[1] + 2.0, 5.0, ret_col);
    canvas.hairline_v(mid_x, preview_rect[1] + preview_rect[3] - 7.0, 5.0, ret_col);

    // Bay footer with sharp chamfered `[ATTACH]` and `[STOP]` triggers.
    let foot_y = preview_rect[1] + preview_rect[3] + 8.0;
    let inner_w = (rect[2] - pad * 2.0).max(80.0);
    let btn_gap = 8.0_f32;
    let stop_w = (if metrics.touch { 92.0_f32 } else { 86.0_f32 }).min(inner_w * 0.42);
    let stop_x = rect[0] + rect[2] - pad - stop_w;

    if sess.can_reattach {
        let attach_w = (inner_w - stop_w - btn_gap).max(48.0);
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: &attach_id,
                role: ElementRole::Button,
                label: "ATTACH",
                icon: Some(icons::ui::PLAY),
                rect: [rect[0] + pad, foot_y, attach_w, btn_h],
                focused: focused_id == Some(attach_id.as_str()),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, &attach_id),
            },
        );
    }

    draw_vector_button(
        canvas,
        theme,
        VectorBtn {
            id: &stop_id,
            role: ElementRole::Button,
            label: "STOP",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, foot_y, stop_w, btn_h],
            focused: focused_id == Some(stop_id.as_str()),
            active: false,
            primary: false,
            danger: true,
            hover_t: card_lift(canvas, state, &stop_id),
        },
    );
}

/// Renders a compact horizontal 16:9 tactical feed row for short landscape viewports.
#[expect(
    clippy::too_many_arguments,
    reason = "compact monitor row helper passes canvas, state, metrics, theme, session, index, rect, button height, and focus"
)]
fn draw_compact_monitor_row(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    sess: &RunningSessionCard,
    idx: usize,
    row_rect: [f32; 4],
    btn_h: f32,
    focused_id: Option<&str>,
) {
    draw_chamfer_container(
        canvas,
        theme,
        row_rect,
        PANEL_CHAMFER,
        theme.surface_1,
        theme.palette.border_strong,
        1.0,
        Some(theme.emerald),
        false,
    );

    let stop_w = if metrics.is_compact() { 78.0 } else { 88.0 };
    let attach_w = if metrics.is_compact() { 92.0 } else { 104.0 };
    let btn_y = row_rect[1] + (row_rect[3] - btn_h) * 0.5;
    let stop_x = row_rect[0] + row_rect[2] - 10.0 - stop_w;
    let stop_id = format!("hub:stop:{}", sess.session_id);

    let mut text_right = stop_x - 8.0;
    if sess.can_reattach {
        let attach_x = stop_x - 8.0 - attach_w;
        let attach_id = format!("hub:reattach:{}", sess.session_id);
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: &attach_id,
                role: ElementRole::Button,
                label: "ATTACH",
                icon: Some(icons::ui::PLAY),
                rect: [attach_x, btn_y, attach_w, btn_h],
                focused: focused_id == Some(attach_id.as_str()),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, &attach_id),
            },
        );
        text_right = attach_x - 8.0;
    }

    draw_vector_button(
        canvas,
        theme,
        VectorBtn {
            id: &stop_id,
            role: ElementRole::Button,
            label: "STOP",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, btn_y, stop_w, btn_h],
            focused: focused_id == Some(stop_id.as_str()),
            active: false,
            primary: false,
            danger: true,
            hover_t: card_lift(canvas, state, &stop_id),
        },
    );

    // Mini 16:9 tactical feed thumbnail with reticle corners on the left.
    let thumb_h = (row_rect[3] - 14.0).max(28.0);
    let thumb_w = (thumb_h * 16.0 / 9.0).min(96.0);
    let thumb_rect = [
        row_rect[0] + 12.0,
        row_rect[1] + (row_rect[3] - thumb_h) * 0.5,
        thumb_w,
        thumb_h,
    ];
    canvas.chamfer_rect(thumb_rect, 3.5, theme.well_bg);
    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            thumb_rect,
            tex_id,
            2.0,
            3.5,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else {
        canvas.icon(thumb_rect, 15.0, icons::ui::MONITOR, theme.emerald);
    }
    canvas.chamfer_outline(thumb_rect, 3.5, 1.0, theme.palette.border_strong);
    draw_corner_reticles(canvas, thumb_rect, 5.0, theme.cyan, theme.cyan);
    draw_live_led_dot(
        canvas,
        [thumb_rect[0] + 8.0, thumb_rect[1] + 8.0],
        theme.emerald,
        state,
    );

    let text_x = thumb_rect[0] + thumb_rect[2] + 10.0;
    let avail_text_w = (text_right - text_x).max(36.0);
    let title_str = format!("{:02} // {}", idx + 1, sess.app_name);
    let fitted_name = fit_text_face(Face::MonoBold, &title_str, avail_text_w, 13.0);
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 10.0, avail_text_w, 20.0],
        13.0,
        Face::MonoBold,
        theme.palette.text_primary,
        TextAlign::Left,
        &fitted_name,
    );
    let fitted_id = fit_text_face(Face::Mono, &sess.session_id, avail_text_w, 10.5);
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 32.0, avail_text_w, 16.0],
        10.5,
        Face::Mono,
        theme.palette.text_secondary,
        TextAlign::Left,
        &fitted_id,
    );
}

/// Renders the SealSkin Application Key, Key-File E2EE v2, and TOFU TLS pairing modules in
/// VECTOR-01's twin-bay chamfered HUD layout.
fn draw_pair_connect(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
    area: [f32; 4],
    focused_id: Option<&str>,
) {
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 12.0_f32;

    let (left_rect, right_rect) = if area[2] >= 600.0 {
        let half_w = (area[2] - gap) * 0.5;
        let card_h = area[3].min(224.0);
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

    // Module 01: SealSkin Workspace Link & Key-File E2EE v2.
    draw_chamfer_container(
        canvas,
        theme,
        left_rect,
        PANEL_CHAMFER,
        theme.surface_1,
        theme.palette.border_strong,
        1.0,
        Some(theme.cyan),
        true,
    );
    let (ws_url, auth_badge, auth_tint, conn_label, conn_col) = match state.hub.sealskin.as_ref() {
        Some(ws) => {
            let (badge, tint) = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => ("APP KEY", theme.cyan),
                SealSkinAuthKind::KeyFileE2eeV2 => ("E2EE V2", theme.emerald),
            };
            let (status, scol) = if ws.connected {
                ("SEALSKIN LINK // ONLINE", theme.emerald)
            } else {
                ("SEALSKIN LINK // STANDBY", theme.amber)
            };
            (ws.server_url.as_str(), badge, tint, status, scol)
        }
        None => (
            "NO SEALSKIN SERVER CONFIGURED",
            "UNLINKED",
            theme.amber,
            "READY FOR APP KEY OR E2EE V2",
            theme.palette.text_muted,
        ),
    };

    let pad_x = 14.0_f32;
    let lw = (left_rect[2] - pad_x * 2.0).max(0.0);
    let badge_h = 20.0_f32;
    let auth_w = if lw >= 210.0 {
        chamfer_tag_width(canvas, auth_badge, badge_h)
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
        13.5,
        Face::MonoBold,
        theme.palette.text_primary,
        TextAlign::Left,
        &fit_text_face(Face::MonoBold, "01 // SEALSKIN LINK", ltitle_w, 13.5),
    );
    if auth_w > 0.0 {
        draw_chamfer_tag(
            canvas,
            theme,
            [
                left_rect[0] + left_rect[2] - pad_x - auth_w,
                left_rect[1] + 12.0,
                auth_w,
                badge_h,
            ],
            auth_badge,
            auth_tint,
            theme.surface_1,
        );
    }

    let _ = canvas.text_clipped_face(
        [left_rect[0] + pad_x, left_rect[1] + 40.0, lw, 18.0],
        12.0,
        Face::Mono,
        theme.palette.text_secondary,
        TextAlign::Left,
        &fit_text_face(Face::Mono, ws_url, lw, 12.0),
    );
    let qr_btn_y = left_rect[1] + left_rect[3] - btn_h - 12.0;
    if qr_btn_y >= left_rect[1] + 82.0 {
        draw_live_led_dot(
            canvas,
            [left_rect[0] + pad_x + 6.0, left_rect[1] + 69.0],
            conn_col,
            state,
        );
        let status_w = (lw - 20.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [
                left_rect[0] + pad_x + 20.0,
                left_rect[1] + 61.0,
                status_w,
                16.0,
            ],
            10.5,
            Face::Mono,
            theme.palette.text_muted,
            TextAlign::Left,
            &fit_text_face(Face::Mono, conn_label, status_w, 10.5),
        );
    }
    if lw >= 296.0 {
        let pair_gap = 8.0_f32;
        let pair_w = ((lw - pair_gap) * 0.5).min(176.0);
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "hub:pair",
                role: ElementRole::Button,
                label: "CONNECT",
                icon: Some(icons::ui::PLUG),
                rect: [left_rect[0] + pad_x, qr_btn_y, pair_w, btn_h],
                focused: focused_id == Some("hub:pair"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "hub:pair"),
            },
        );
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "PAIR QR",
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
                hover_t: card_lift(canvas, state, "modal:pair"),
            },
        );
    } else {
        let qr_btn_w = lw.clamp(136.0, 196.0);
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "PAIR QR",
                icon: Some(icons::ui::QR),
                rect: [left_rect[0] + pad_x, qr_btn_y, qr_btn_w, btn_h],
                focused: focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
                hover_t: card_lift(canvas, state, "modal:pair"),
            },
        );
    }

    // Module 02: TOFU TLS Pinning & Transport Diagnostics.
    if right_rect[1] + right_rect[3] <= area[1] + area[3] + 0.5 {
        draw_chamfer_container(
            canvas,
            theme,
            right_rect,
            PANEL_CHAMFER,
            theme.surface_1,
            theme.palette.border_strong,
            1.0,
            Some(theme.emerald),
            true,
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
            chamfer_tag_width(canvas, tls_badge, badge_h)
        } else {
            0.0
        };

        canvas.icon(
            [right_rect[0] + pad_x, right_rect[1] + 13.0, 18.0, 18.0],
            16.0,
            icons::ui::SHIELD,
            theme.emerald,
        );
        let rtitle_w = (rw - 26.0 - if tls_w > 0.0 { tls_w + 8.0 } else { 0.0 }).max(32.0);
        let _ = canvas.text_clipped_face(
            [
                right_rect[0] + pad_x + 24.0,
                right_rect[1] + 12.0,
                rtitle_w,
                22.0,
            ],
            13.5,
            Face::MonoBold,
            theme.palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::MonoBold, "02 // TOFU TLS & DIAG", rtitle_w, 13.5),
        );
        if tls_w > 0.0 {
            draw_chamfer_tag(
                canvas,
                theme,
                [
                    right_rect[0] + right_rect[2] - pad_x - tls_w,
                    right_rect[1] + 12.0,
                    tls_w,
                    badge_h,
                ],
                tls_badge,
                theme.emerald,
                theme.surface_1,
            );
        }

        let _ = canvas.text_clipped_face(
            [right_rect[0] + pad_x, right_rect[1] + 40.0, rw, 18.0],
            12.0,
            Face::Regular,
            theme.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Verify pinned SHA-256 TLS fingerprints and inspect transport telemetry.",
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
                .unwrap_or("NO PINNED CERTIFICATE REGISTERED");
            let _ = canvas.text_clipped_face(
                [right_rect[0] + pad_x, right_rect[1] + 62.0, rw, 16.0],
                10.5,
                Face::Mono,
                theme.palette.text_muted,
                TextAlign::Left,
                &fit_text_face(Face::Mono, fp_preview, rw, 10.5),
            );
        }
        let diag_btn_w = rw.clamp(140.0, 196.0);
        draw_vector_button(
            canvas,
            theme,
            VectorBtn {
                id: "modal:diagnostics",
                role: ElementRole::Button,
                label: "DIAGNOSTICS",
                icon: Some(icons::ui::TERMINAL),
                rect: [right_rect[0] + pad_x, diag_btn_y, diag_btn_w, btn_h],
                focused: focused_id == Some("modal:diagnostics"),
                active: false,
                primary: false,
                danger: false,
                hover_t: card_lift(canvas, state, "modal:diagnostics"),
            },
        );
    }
}

/// Renders the chamfered VECTOR-01 PromptFont telemetry legend footer on roomy viewports.
fn draw_tactical_footer(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &VectorHubTheme,
    rect: [f32; 4],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_footer", rect);
    draw_chamfer_container(
        canvas,
        theme,
        rect,
        BTN_CHAMFER,
        theme.surface_1,
        theme.palette.border_subtle,
        1.0,
        Some(theme.cyan),
        false,
    );

    let items = [
        (icons::prompt::DPAD, "NAV"),
        (icons::prompt::A, "SELECT"),
        (icons::prompt::LB, "PREV CH"),
        (icons::prompt::RB, "NEXT CH"),
        (icons::prompt::B, "BACK"),
    ];
    let mut x = rect[0] + 12.0;
    let right_limit = rect[0] + rect[2] - 12.0;
    for (glyph, label) in items {
        let label_w = canvas.measure_text_face(Face::Mono, 10.5, label).0.ceil() + 4.0;
        let item_w = 18.0 + 4.0 + label_w;
        if x + item_w > right_limit {
            break;
        }
        canvas.prompt_glyph(
            [x, rect[1] + (rect[3] - 16.0) * 0.5, 16.0, 16.0],
            14.0,
            glyph,
            theme.cyan,
        );
        let _ = canvas.text_clipped_face(
            [x + 20.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
            10.5,
            Face::Mono,
            theme.palette.text_muted,
            TextAlign::Left,
            label,
        );
        x += item_w + 14.0;
    }

    let ch_tag = match state.hub.active_tab {
        HubTab::DirectHosts => "VEC-01 HUD // CH-01 DIRECT",
        HubTab::SealSkinApps => "VEC-01 HUD // CH-02 CATALOG",
        HubTab::RunningSessions => "VEC-01 HUD // CH-03 FEEDS",
        HubTab::PairConnect => "VEC-01 HUD // CH-04 LINK",
    };
    let tag_w = canvas.measure_text_face(Face::MonoBold, 10.0, ch_tag).0 + 8.0;
    if right_limit - x >= tag_w + 12.0 {
        let _ = canvas.text_clipped_face(
            [right_limit - tag_w, rect[1] + 2.0, tag_w, rect[3] - 4.0],
            10.0,
            Face::MonoBold,
            theme.palette.text_muted,
            TextAlign::Right,
            ch_tag,
        );
    }

    canvas.end_region();
}

/// Renders VECTOR-01's GPU target-lock corner reticle expanding (`ZoomIn`) or contracting
/// (`ZoomOut`) around `state.hub.transition.origin_rect`.
fn draw_zoom_target_lock(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    theme: &VectorHubTheme,
) {
    let vp_rect = Rect::new(0, 0, metrics.width as i32, metrics.height as i32);
    let Some(active_rect) = state.hub.transition.active_video_rect(vp_rect) else {
        return;
    };
    let rect = [
        active_rect.x as f32,
        active_rect.y as f32,
        active_rect.w as f32,
        active_rect.h as f32,
    ];
    if rect[2] < 12.0 || rect[3] < 12.0 {
        return;
    }

    let t = state.hub.transition.eased_progress().clamp(0.0, 1.0);
    // Intensity peaks mid-transition so the target lock snaps in cleanly and dissolves smoothly.
    let envelope = (1.0 - (t * 2.0 - 1.0).abs()).clamp(0.25, 1.0);
    let alpha = |base: u8| -> u8 { (f32::from(base) * envelope).round().clamp(0.0, 255.0) as u8 };

    let lock_col = theme.cyan.with_alpha(alpha(236));
    let glow_col = theme.cyan.with_alpha(alpha(144));
    let cut = (rect[2].min(rect[3]) * 0.04).clamp(4.0, 12.0);
    let arm = (rect[2].min(rect[3]) * 0.14).clamp(10.0, 34.0);

    canvas.focus_glow(rect, cut, 12.0, glow_col);
    canvas.chamfer_outline(rect, cut, 1.5, lock_col);

    // Bold 2px cyan corner target-lock brackets (outer + 1px inner double pass).
    draw_corner_reticles(canvas, rect, arm, lock_col, lock_col);
    draw_corner_reticles(
        canvas,
        inset_rect(rect, 1.0),
        (arm - 2.0).max(6.0),
        lock_col,
        lock_col,
    );

    // Midpoint tactical crosshair ticks on all four edges.
    let mid_x = rect[0] + rect[2] * 0.5;
    let mid_y = rect[1] + rect[3] * 0.5;
    let tick = (arm * 0.45).clamp(5.0, 14.0);
    canvas.hairline_v(mid_x, rect[1], tick, lock_col);
    canvas.hairline_v(mid_x, rect[1] + rect[3] - tick, tick, lock_col);
    canvas.hairline_h(rect[0], mid_y, tick, lock_col);
    canvas.hairline_h(rect[0] + rect[2] - tick, mid_y, tick, lock_col);

    // Monospace lock telemetry label inside the reticle when there is ample space.
    if rect[2] >= 180.0 && rect[3] >= 52.0 {
        let mode_lbl = match state.hub.transition.kind {
            HubTransitionKind::ZoomIn => "LOCK // ZOOM IN",
            HubTransitionKind::ZoomOut => "LOCK // ZOOM OUT",
            HubTransitionKind::Idle => return,
        };
        let pct = (t * 100.0).round().clamp(0.0, 100.0) as u8;
        let tag = format!("{mode_lbl} {pct:02}%");
        let tag_w = (rect[2] - 24.0).min(190.0);
        let tag_rect = [rect[0] + 12.0, rect[1] + 10.0, tag_w, 20.0];
        canvas.chamfer_rect(tag_rect, 3.0, Color::rgba(7, 10, 15, alpha(210)));
        canvas.chamfer_outline(tag_rect, 3.0, 1.0, lock_col);
        let fitted = fit_text_face(Face::MonoBold, &tag, (tag_w - 10.0).max(16.0), 10.0);
        let _ = canvas.text_clipped_face(
            [
                tag_rect[0] + 5.0,
                tag_rect[1] + 2.0,
                (tag_w - 10.0).max(16.0),
                16.0,
            ],
            10.0,
            Face::MonoBold,
            Color::hex(0x00e5ff).with_alpha(alpha(255)),
            TextAlign::Left,
            &fitted,
        );
    }
}

/// Draws a sharp chamfered VECTOR-01 HUD desktop CSD button (`hub:win_min`, `hub:win_max`,
/// `hub:win_close`).
fn draw_vector_csd_button(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    kind: CsdKind,
    focused: bool,
    hover_t: f32,
) {
    let (id, label, is_close) = match kind {
        CsdKind::Minimize => ("hub:win_min", "Minimize Window", false),
        CsdKind::Maximize => ("hub:win_max", "Maximize Window", false),
        CsdKind::Close => ("hub:win_close", "Close Window", true),
    };
    let fill = if is_close && focused {
        theme.crimson
    } else if is_close {
        theme
            .crimson
            .with_alpha(if hover_t > 0.1 { 72 } else { 36 })
            .blend_over(theme.surface_2)
    } else if focused {
        theme.palette.accent_soft.blend_over(theme.surface_2)
    } else if hover_t > 0.05 {
        theme.surface_2.lerp(
            theme.palette.accent_soft.blend_over(theme.surface_2),
            hover_t * 0.65,
        )
    } else {
        theme.surface_2
    };
    let ink = contrast_ink(fill, &theme.palette);
    let border = if focused {
        if is_close { theme.crimson } else { theme.cyan }
    } else if is_close {
        theme.crimson.with_alpha(148)
    } else if hover_t > 0.2 {
        theme.cyan.with_alpha(150)
    } else {
        theme.palette.border_strong
    };

    if canvas.is_gpu() && (focused || hover_t > 0.08) {
        let glow_col = if is_close { theme.crimson } else { theme.cyan };
        let glow_a = if focused {
            152
        } else {
            (92.0 * hover_t).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(rect, BTN_CHAMFER, 7.0, glow_col.with_alpha(glow_a));
    }

    draw_chamfer_container(
        canvas,
        theme,
        rect,
        BTN_CHAMFER,
        fill,
        border,
        if focused { 2.0 } else { 1.0 },
        None,
        false,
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
            canvas.fill_rect([bx, by, bar_w, 2.0], ink);
        }
        CsdKind::Maximize => {
            canvas.icon(rect, 13.0, icons::ui::FULLSCREEN, ink);
        }
        CsdKind::Close => {
            let icon_col = if !focused && theme.crimson.contrast_ratio(fill) >= 4.5 {
                theme.crimson
            } else {
                ink
            };
            canvas.icon(rect, 13.0, icons::ui::CLOSE, icon_col);
        }
    }
}

/// Draws a sharp 45-degree chamfered VECTOR-01 HUD button with monospace typography, cyan hover
/// highlight, focus glow, and WCAG-verified ink contrast.
fn draw_vector_button(canvas: &mut Canvas, theme: &VectorHubTheme, spec: VectorBtn<'_>) {
    let base = theme.surface_2;
    let fill = if spec.primary {
        theme.cyan
    } else if spec.active {
        theme.palette.accent_soft.blend_over(base)
    } else if spec.danger {
        theme
            .crimson
            .with_alpha(if spec.hover_t > 0.1 { 64 } else { 32 })
            .blend_over(base)
    } else if spec.hover_t > 0.05 {
        base.lerp(
            theme.palette.accent_soft.blend_over(base),
            spec.hover_t * 0.55,
        )
    } else {
        base
    };
    let ink = contrast_ink(fill, &theme.palette);
    let border = if spec.focused {
        if spec.danger {
            theme.crimson
        } else {
            theme.cyan
        }
    } else if spec.active || spec.primary {
        theme.cyan
    } else if spec.danger {
        theme.crimson.with_alpha(148)
    } else if spec.hover_t > 0.2 {
        theme.cyan.with_alpha(156)
    } else {
        theme.palette.border_subtle
    };

    if canvas.is_gpu() && (spec.focused || spec.hover_t > 0.08) {
        let glow_col = if spec.danger {
            theme.crimson
        } else {
            theme.cyan
        };
        let glow_a = if spec.focused {
            156
        } else {
            (92.0 * spec.hover_t).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(spec.rect, BTN_CHAMFER, 8.0, glow_col.with_alpha(glow_a));
    }

    draw_chamfer_container(
        canvas,
        theme,
        spec.rect,
        BTN_CHAMFER,
        fill,
        border,
        if spec.focused { 2.0 } else { 1.0 },
        if spec.active && !spec.primary {
            Some(theme.cyan)
        } else {
            None
        },
        spec.primary,
    );

    if spec.primary {
        let inset = BTN_CHAMFER + 1.0;
        let top_w = (spec.rect[2] - inset * 2.0).max(0.0);
        if top_w > 2.0 {
            canvas.hairline_h(
                spec.rect[0] + inset,
                spec.rect[1] + 1.0,
                top_w,
                Color::rgba(255, 255, 255, 92),
            );
        }
    }

    let font_size: f32 = if spec.rect[3] >= 44.0 { 12.5 } else { 11.5 };
    let face = if spec.primary || spec.active || spec.focused {
        Face::MonoBold
    } else {
        Face::Mono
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
        let icon_col = if spec.danger && !spec.primary && theme.crimson.contrast_ratio(fill) >= 3.0
        {
            theme.crimson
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
            icon_col,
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

/// Draws a chamfered card container with GPU drop shadow (omitted on CPU), cyan hover highlight,
/// focus glow, top telemetry hairline, and optional corner accent ticks on hover/focus.
fn draw_card_glow_and_shell(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    bg: Color,
    is_focused: bool,
    lift: f32,
    accent_bar: Color,
) {
    if canvas.is_gpu() && (is_focused || lift > 0.05) {
        let halo_a = if is_focused {
            156
        } else {
            (116.0 * lift).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(
            rect,
            PANEL_CHAMFER,
            10.0 + lift * 4.0,
            theme.cyan.with_alpha(halo_a),
        );
    }

    let border = if is_focused {
        theme.cyan
    } else if lift > 0.05 {
        theme.palette.border_subtle.lerp(theme.cyan, lift * 0.85)
    } else {
        theme.palette.border_subtle
    };

    draw_chamfer_container(
        canvas,
        theme,
        rect,
        PANEL_CHAMFER,
        bg,
        border,
        if is_focused { 2.0 } else { 1.0 },
        Some(accent_bar),
        true,
    );

    if is_focused || lift > 0.2 {
        let top_a = if is_focused {
            210
        } else {
            (170.0 * lift).round().clamp(0.0, 255.0) as u8
        };
        canvas.hairline_h(
            rect[0] + PANEL_CHAMFER + 2.0,
            rect[1] + 1.0,
            (rect[2] - (PANEL_CHAMFER + 2.0) * 2.0).max(0.0),
            theme.cyan.with_alpha(top_a),
        );
    }
}

/// Draws a 45-degree chamfered container with optional GPU shadow, left accent rail, and crisp
/// outline (zero blur passes on CPU).
#[expect(
    clippy::too_many_arguments,
    reason = "chamfer container helper accepts canvas, theme, rect, cut, fill, border, width, accent bar, and shadow flag"
)]
fn draw_chamfer_container(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    cut: f32,
    fill: Color,
    border: Color,
    border_width: f32,
    accent_bar: Option<Color>,
    with_shadow: bool,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    if with_shadow && canvas.is_gpu() {
        let shadow_a = if theme.dark { 132 } else { 44 };
        canvas.shadow(rect, cut, 14.0, 5.0, Color::rgba(0, 0, 0, shadow_a));
    }
    canvas.chamfer_rect(rect, cut, fill);
    if let Some(bar_col) = accent_bar
        && bar_col.a > 0
        && rect[3] >= 18.0
    {
        let pad_y = (cut * 0.7).clamp(2.5, rect[3] * 0.3);
        let bar_h = (rect[3] - pad_y * 2.0).max(2.0);
        canvas.fill_rect([rect[0] + 1.0, rect[1] + pad_y, 3.0, bar_h], bar_col);
    }
    if border.a > 0 {
        canvas.chamfer_outline(rect, cut, border_width, border);
    }
}

/// Draws a bold monospace section header line with left title, center rule, and right counter tag.
fn draw_section_header(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    title: &str,
    right_tag: &str,
    tag_col: Color,
) {
    let sz = 10.5_f32;
    let right_w = canvas
        .measure_text_face(Face::MonoBold, sz, right_tag)
        .0
        .min(rect[2] * 0.42);
    let title_max = (rect[2] - right_w - 12.0).max(0.0);
    let fitted_title = fit_text_face(Face::MonoBold, title, title_max, sz);
    let title_w = canvas
        .measure_text_face(Face::MonoBold, sz, &fitted_title)
        .0
        .min(title_max);
    let _ = canvas.text_clipped_face(
        [rect[0], rect[1], title_max, rect[3]],
        sz,
        Face::MonoBold,
        theme.palette.text_muted,
        TextAlign::Left,
        &fitted_title,
    );
    let fitted_tag = fit_text_face(Face::MonoBold, right_tag, right_w, sz);
    let _ = canvas.text_clipped_face(
        [rect[0] + rect[2] - right_w, rect[1], right_w, rect[3]],
        sz,
        Face::MonoBold,
        theme.safe_ink(tag_col, theme.palette.bg_canvas),
        TextAlign::Right,
        &fitted_tag,
    );
    let rule_x = rect[0] + title_w + 10.0;
    let rule_w = (rect[0] + rect[2] - right_w - 10.0 - rule_x).max(0.0);
    if rule_w >= 16.0 {
        canvas.hairline_h(
            rule_x,
            rect[1] + rect[3] * 0.5,
            rule_w,
            theme.palette.border_subtle,
        );
    }
}

/// Draws a sharp chamfered monospace capability or status tag (`NVENC`, `DRI3`, `URL`, `E2EE V2`).
fn draw_chamfer_tag(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    label: &str,
    tint: Color,
    parent_bg: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let (fg, bg, border) = tinted_badge_colors(tint, parent_bg, &theme.palette);
    canvas.chamfer_rect(rect, 3.0, bg);
    canvas.chamfer_outline(rect, 3.0, 1.0, border);
    let pad_x = 5.0_f32;
    let inner_w = (rect[2] - pad_x * 2.0).max(0.0);
    let sz = (rect[3] * 0.54).clamp(9.0, 10.5).min(rect[3]);
    let fitted = fit_text_face(Face::MonoBold, label, inner_w, sz);
    let _ = canvas.text_clipped_face(
        [rect[0] + pad_x, rect[1], inner_w, rect[3]],
        sz,
        Face::MonoBold,
        fg,
        TextAlign::Center,
        &fitted,
    );
}

/// Draws a muted neutral chamfered status tag (`READY`).
fn draw_muted_chamfer_tag(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    label: &str,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    canvas.chamfer_rect(rect, 3.0, theme.surface_3);
    canvas.chamfer_outline(rect, 3.0, 1.0, theme.palette.border_subtle);
    let pad_x = 5.0_f32;
    let inner_w = (rect[2] - pad_x * 2.0).max(0.0);
    let sz = (rect[3] * 0.54).clamp(9.0, 10.5).min(rect[3]);
    let fitted = fit_text_face(Face::MonoBold, label, inner_w, sz);
    let _ = canvas.text_clipped_face(
        [rect[0] + pad_x, rect[1], inner_w, rect[3]],
        sz,
        Face::MonoBold,
        theme.palette.text_secondary,
        TextAlign::Center,
        &fitted,
    );
}

/// Draws a bold monospace index callout box (`01`, `02`, ...) with cyan emphasis when active.
fn draw_index_tag(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    rect: [f32; 4],
    index_str: &str,
    highlighted: bool,
) {
    let bg = if highlighted {
        theme.palette.accent_soft.blend_over(theme.surface_2)
    } else {
        theme.surface_2
    };
    let border = if highlighted {
        theme.cyan
    } else {
        theme.palette.border_subtle
    };
    let fg = if highlighted {
        theme.safe_ink(theme.cyan, bg)
    } else {
        theme.palette.text_muted
    };
    canvas.chamfer_rect(rect, 3.0, bg);
    canvas.chamfer_outline(rect, 3.0, 1.0, border);
    let _ = canvas.text_clipped_face(rect, 10.5, Face::MonoBold, fg, TextAlign::Center, index_str);
}

/// Draws a VECTOR-01 segmented/chamfered launch progress bar inside `track`.
fn draw_tactical_progress_bar(
    canvas: &mut Canvas,
    theme: &VectorHubTheme,
    track: [f32; 4],
    pct: u8,
) {
    canvas.chamfer_rect(track, 2.0, theme.surface_3);
    let frac = f32::from(pct.min(100)) / 100.0;
    let fill_w = (track[2] * frac).max(6.0).min(track[2]);
    let fill_rect = [track[0], track[1], fill_w, track[3]];
    if canvas.is_gpu() {
        canvas.focus_glow(fill_rect, 2.0, 5.0, theme.cyan.with_alpha(110));
        canvas.grad_h(fill_rect, 2.0, theme.emerald, theme.cyan);
    } else {
        canvas.chamfer_rect(fill_rect, 2.0, theme.cyan);
    }
    canvas.chamfer_outline(track, 2.0, 1.0, theme.palette.border_subtle);
}

/// Draws crisp L-shaped corner reticle ticks at all four corners of `rect`.
fn draw_corner_reticles(
    canvas: &mut Canvas,
    rect: [f32; 4],
    arm: f32,
    top_col: Color,
    bot_col: Color,
) {
    if rect[2] < 6.0 || rect[3] < 6.0 || arm <= 1.0 {
        return;
    }
    let a = arm.min(rect[2] * 0.35).min(rect[3] * 0.35);
    let x0 = rect[0];
    let y0 = rect[1];
    let x1 = rect[0] + rect[2];
    let y1 = rect[1] + rect[3];

    // Top-left.
    canvas.hairline_h(x0, y0, a, top_col);
    canvas.hairline_v(x0, y0, a, top_col);
    // Top-right.
    canvas.hairline_h(x1 - a, y0, a, top_col);
    canvas.hairline_v(x1, y0, a, top_col);
    // Bottom-left.
    canvas.hairline_h(x0, y1, a, bot_col);
    canvas.hairline_v(x0, y1 - a, a, bot_col);
    // Bottom-right.
    canvas.hairline_h(x1 - a, y1, a, bot_col);
    canvas.hairline_v(x1, y1 - a, a, bot_col);
}

/// Computes the exact width needed to render a chamfered monospace tag without clipping.
fn chamfer_tag_width(canvas: &Canvas, label: &str, height: f32) -> f32 {
    let sz = (height * 0.54).clamp(9.0, 10.5).min(height);
    let tw = canvas.measure_text_face(Face::MonoBold, sz, label).0.ceil();
    (tw + 14.0).max(28.0)
}

/// Returns the smooth GPU card hover elevation (`0.0..=1.0`) for `card_id`, or `0.0` on CPU.
fn card_lift(canvas: &Canvas, state: &UiState, card_id: &str) -> f32 {
    if canvas.is_gpu() {
        state.hub_card_elevation_value(card_id).clamp(0.0, 1.0)
    } else if state.hovered_id.as_deref() == Some(card_id) {
        1.0
    } else {
        0.0
    }
}

/// Computes the composited card background color with crisp cyan hover/focus highlight.
fn card_surface_fill(theme: &VectorHubTheme, is_focused: bool, lift: f32) -> Color {
    let focused_bg = theme.palette.accent_soft.blend_over(theme.surface_1);
    if is_focused {
        focused_bg
    } else if lift > 0.05 {
        lifted_surface(theme.surface_1, &theme.palette, theme.dark).lerp(focused_bg, lift * 0.45)
    } else {
        theme.surface_1
    }
}

/// Returns a rectangle inset uniformly on all four sides by `margin`.
fn inset_rect(rect: [f32; 4], margin: f32) -> [f32; 4] {
    [
        rect[0] + margin,
        rect[1] + margin,
        (rect[2] - margin * 2.0).max(0.0),
        (rect[3] - margin * 2.0).max(0.0),
    ]
}

/// Short uppercase tactical code for each [`UiShellId`] inside the VECTOR-01 Hub switcher.
const fn shell_code(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "TACTILE",
        UiShellId::Aura => "AURA",
        UiShellId::Vector01 => "VEC-01",
        UiShellId::Pulse => "PULSE",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::batch::{UiCmd, UiTextureFormat, UiTextureUpload};
    use crate::contract::{ClientCapabilities, InputOwnership};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
    use crate::state::{
        LaunchProgress, RunningSessionCard, SavedHost, SealSkinAppCard, SealSkinWorkspace,
    };

    fn vector01_hub_state(tab: HubTab, dark: bool) -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Vector01;
        state.snapshot.active_shell = UiShellId::Vector01;
        state.theme_dark = dark;
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::Hub;
        state.hub.active_tab = tab;
        state.hub_transition.snap(1.0);
        state.hub_tab_indicator.snap(tab.index() as f32);
        state.hub.saved_hosts = vec![
            SavedHost {
                id: "workstation".to_owned(),
                name: "Linux Workstation".to_owned(),
                url: "https://workstation.lan:8080".to_owned(),
                transport: TransportKind::WebRtc,
                tls_fingerprint: Some("sha256:abcd1234ef56".to_owned()),
                last_connected_ms: Some(1_700_000_000_000),
            },
            SavedHost {
                id: "render-node".to_owned(),
                name: "Render Node".to_owned(),
                url: "https://render.lan:8443".to_owned(),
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
                    id: "blender".to_owned(),
                    name: "Blender".to_owned(),
                    category: "Studio".to_owned(),
                    running_count: 0,
                    logo_path: None,
                    nvidia_support: true,
                    url_support: false,
                    dri3_support: true,
                },
            ],
            running: vec![RunningSessionCard {
                session_id: "sess-vec-01".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            }],
            active_launch: Some(LaunchProgress {
                launch_id: "launch-blender".to_owned(),
                app_name: "Blender".to_owned(),
                stage: "Allocating NVENC".to_owned(),
                pct: 64,
                error: None,
            }),
        });
        state
    }

    #[test]
    fn vector01_hub_renders_cleanly_on_gpu_and_cpu_with_logos_previews_and_zoom_reticle() {
        let logo_rgba = [0_u8, 229, 255, 255].repeat(16 * 16);
        let preview_rgba = [34_u8, 229, 139, 255].repeat(32 * 18);

        // 1. Verify all 4 tabs x Dark/Light x all viewports have zero lints and 100% 4-way nav.
        for dark in [true, false] {
            for tab in [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ] {
                let mut state = vector01_hub_state(tab, dark);
                let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba.clone());
                let preview_tex =
                    state.set_hub_session_preview("sess-vec-01", 32, 18, preview_rgba.clone());

                for preset in ViewportPreset::ALL {
                    let mut metrics = preset.metrics();
                    metrics.dark_mode = dark;

                    // Inspect pass: zero layout lints.
                    let mut inspect_canvas = Canvas::new_inspect(metrics);
                    draw(&mut inspect_canvas, &state, &metrics, Some("hub:tab:0"));
                    let tree = inspect_canvas.into_inspect_tree();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "vector01 hub dark={dark} tab={tab:?} preset={preset:?} lints={lints:?}"
                    );

                    // 100% 4-way gamepad reachability.
                    let mut rt = SelkiesUi::new(state.clone(), metrics);
                    let nav = rt.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "vector01 hub dark={dark} tab={tab:?} preset={preset:?} unreachable={nav:?}"
                    );
                    assert!(nav.mouse_only.is_empty());
                    assert!(nav.dead_ends.is_empty());
                    assert_eq!(nav.direction_mismatches, 0);

                    // GPU frame emits real textures for uploaded app logo / session preview.
                    let gpu_frame = rt.draw_gpu();
                    assert!(!gpu_frame.is_empty());
                    if tab == HubTab::SealSkinApps {
                        assert!(
                            gpu_frame.commands.iter().any(
                                |c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == logo_tex)
                            ),
                            "expected uploaded logo image on Apps tab ({preset:?})"
                        );
                    }
                    if tab == HubTab::RunningSessions {
                        assert!(
                            gpu_frame
                                .commands
                                .iter()
                                .any(|c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == preview_tex)),
                            "expected uploaded preview image on Running Sessions tab ({preset:?})"
                        );
                    }
                }
            }
        }

        // 2. Verify mid-ZoomIn and mid-ZoomOut GPU target-lock choreography + CPU fallback pixels.
        let mut state = vector01_hub_state(HubTab::RunningSessions, true);
        let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba);
        let preview_tex = state.set_hub_session_preview("sess-vec-01", 32, 18, preview_rgba);
        let metrics = ViewportPreset::Desktop1080p.metrics();

        let mut rt = SelkiesUi::new(state, metrics);
        let initial_gpu = rt.draw_gpu();
        assert!(initial_gpu.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full {
                id,
                format: UiTextureFormat::Rgba8,
                ..
            } if *id == logo_tex
        )));
        assert!(initial_gpu.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full {
                id,
                format: UiTextureFormat::Rgba8,
                ..
            } if *id == preview_tex
        )));

        // Mid-ZoomIn on GPU emits target-lock reticle geometry and zero layout lints.
        let origin = Rect::new(40, 220, 420, 240);
        rt.state.hub.transition.start_zoom_in(origin, "sess-vec-01");
        let _ = rt.tick(150, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomIn);
        let zoom_in_gpu = rt.draw_gpu();
        assert!(
            zoom_in_gpu.commands.len() > initial_gpu.commands.len(),
            "mid-ZoomIn GPU frame should emit target-lock reticle commands"
        );
        let zoom_in_tree = rt.inspect();
        assert!(
            zoom_in_tree.lints().is_empty(),
            "mid-ZoomIn inspect lints: {:?}",
            zoom_in_tree.lints()
        );

        // Mid-ZoomOut on GPU emits target-lock reticle geometry and zero layout lints.
        rt.state
            .hub
            .transition
            .start_zoom_out(origin, "sess-vec-01");
        let _ = rt.tick(150, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomOut);
        let zoom_out_gpu = rt.draw_gpu();
        assert!(
            zoom_out_gpu.commands.len() > initial_gpu.commands.len(),
            "mid-ZoomOut GPU frame should emit target-lock reticle commands"
        );
        let zoom_out_tree = rt.inspect();
        assert!(
            zoom_out_tree.lints().is_empty(),
            "mid-ZoomOut inspect lints: {:?}",
            zoom_out_tree.lints()
        );

        // CPU fallback snaps transition and blits uploaded preview pixels with zero blur passes.
        let _ = rt.tick(16, false);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::Idle);
        let cpu = rt.draw_cpu();
        let has_preview_emerald = cpu
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[1] > 180 && px[0] < 80 && px[3] == 255);
        assert!(
            has_preview_emerald,
            "CPU fallback must blit real session preview pixels"
        );

        // 3. Verify windowed desktop CSD buttons, empty states, and URL search filter with zero lints.
        let tree = rt.inspect();
        assert!(tree.find_id("hub:win_min").is_some());
        assert!(tree.find_id("hub:win_max").is_some());
        assert!(tree.find_id("hub:win_close").is_some());
        assert!(tree.find_id("hub:reattach:sess-vec-01").is_some());
        assert!(tree.find_id("hub:stop:sess-vec-01").is_some());

        // Active URL search query exercises `hub:search_clear` and URL-mode filtering.
        rt.state.hub.active_tab = HubTab::SealSkinApps;
        rt.state.hub.search_query = "https://selkies.io".to_owned();
        let filtered_tree = rt.inspect();
        assert!(filtered_tree.lints().is_empty());
        assert!(filtered_tree.find_id("hub:search_clear").is_some());
        assert!(filtered_tree.find_id("hub:launch:firefox").is_some());
        assert!(filtered_tree.find_id("hub:launch:blender").is_none());

        // Empty hosts and unlinked SealSkin workspace render cleanly with zero lints.
        let mut empty_state = vector01_hub_state(HubTab::DirectHosts, true);
        empty_state.hub.saved_hosts.clear();
        empty_state.hub.sealskin = None;
        for tab in [
            HubTab::DirectHosts,
            HubTab::SealSkinApps,
            HubTab::RunningSessions,
            HubTab::PairConnect,
        ] {
            empty_state.hub.active_tab = tab;
            let mut canvas = Canvas::new_inspect(metrics);
            draw(&mut canvas, &empty_state, &metrics, None);
            let lints = canvas.into_inspect_tree().lints();
            assert!(
                lints.is_empty(),
                "vector01 empty state tab={tab:?} lints={lints:?}"
            );
        }
    }
}
