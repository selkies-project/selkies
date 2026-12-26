/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! TACTILE theme Session Hub renderer.
//!
//! Renders the native SealSkin Session Hub with TACTILE's machined hardware console aesthetic:
//! a brushed anodized console header rail with a vertical emerald/amber LED status strip and
//! integrated desktop CSD buttons, recessed hardware rocker-switch tabs with top LED slits and
//! a GPU-animated sliding indicator, machined direct host rack bays, recessed application launch
//! bays with uploaded app logo medallions and individual hardware capability switches (`NVENC`,
//! `DRI3`, `URL`), monitor-bezel 16:9 live running session preview cards, and GPU zoom-transition
//! focus-bracket choreography anchored to the launching hardware bay.
//!
//! On CPU software and headless inspection canvases (`!canvas.is_gpu()`), every surface drops
//! blur, bloom, and shadow passes and renders crisp flat antialiased geometry with deterministic
//! safe-area bounds.

use crate::contract::{ConnectionStatus, DisplayMode, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{
    HubTab, HubTransitionKind, RunningSessionCard, SealSkinAppCard, SealSkinAuthKind, UiState,
};
use crate::theme::{Color, ShellPalette};
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, palette_for_state, tinted_badge_colors,
};

use super::{
    CsdKind, HubButtonSpec, HubPanelStyle, HubThemeStyle, draw_app_logo_or_badge,
    draw_brand_medallion, draw_csd_button, draw_hub_button, draw_hub_panel,
    draw_launch_progress_bar, draw_live_led_dot, draw_pair_connect, draw_prompt_footer,
    filter_sealskin_apps, lifted_surface, looks_like_url,
};

/// Extended TACTILE Warm Obsidian / Warm Porcelain console tokens layered over [`ShellPalette`].
#[derive(Clone, Copy)]
struct TactileConsoleTokens {
    dark: bool,
    trough: Color,
    bay_top: Color,
    bay_bot: Color,
    bezel_well: Color,
    bevel_hi: Color,
    bevel_lo: Color,
    led_emerald: Color,
    led_amber: Color,
    accent_hi: Color,
    sky: Color,
    rivet: Color,
}

impl TactileConsoleTokens {
    /// Derives machined obsidian or porcelain surface tokens matching `shells::tactile`.
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                trough: Color::hex(0x141013),
                bay_top: Color::hex(0x262024),
                bay_bot: Color::hex(0x1d181b),
                bezel_well: Color::hex(0x0d0a0c),
                bevel_hi: Color::rgba(255, 255, 255, 44),
                bevel_lo: Color::rgba(0, 0, 0, 128),
                led_emerald: Color::hex(0x38d39f),
                led_amber: Color::hex(0xf5a642),
                accent_hi: Color::hex(0xe83b77),
                sky: Color::hex(0x5eb8ff),
                rivet: Color::rgba(244, 232, 236, 54),
            }
        } else {
            Self {
                dark: false,
                trough: Color::hex(0xe2d8ce),
                bay_top: Color::hex(0xffffff),
                bay_bot: Color::hex(0xf5efe9),
                bezel_well: Color::hex(0x181316),
                bevel_hi: Color::rgba(255, 255, 255, 172),
                bevel_lo: Color::rgba(42, 33, 37, 48),
                led_emerald: Color::hex(0x0d7452),
                led_amber: Color::hex(0x945005),
                accent_hi: Color::hex(0xd42c67),
                sky: Color::hex(0x125ea8),
                rivet: Color::rgba(42, 33, 37, 56),
            }
        }
    }
}

/// Shared TACTILE per-frame Hub rendering context passed across section helpers.
struct TactileHubCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    tokens: TactileConsoleTokens,
    style: HubThemeStyle,
    focused_id: Option<&'a str>,
    enter_t: f32,
}

impl TactileHubCtx<'_> {
    /// Scales `alpha` by the active Hub entrance/zoom opacity factor on GPU.
    fn fade_alpha(&self, alpha: u8) -> u8 {
        (f32::from(alpha) * self.enter_t).round().clamp(0.0, 255.0) as u8
    }

    /// Returns the smooth GPU card hover/focus lift (`0.0..=1.0`), or `0.0` on CPU/Inspect.
    fn card_lift(&self, canvas: &Canvas, card_id: &str) -> f32 {
        if canvas.is_gpu() {
            self.state.hub_card_elevation_value(card_id)
        } else {
            0.0
        }
    }
}

/// Returns TACTILE's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 10.0,
        btn_radius: 8.0,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 52 } else { 112 },
        shadow_alpha: if theme_dark { 148 } else { 54 },
        recessed_bevel: true,
        neon_stage: false,
    }
}

/// Renders TACTILE's warm machined console edge sheen and subtle anodized rack texture on GPU.
pub(super) fn draw_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    enter_t: f32,
) {
    if !canvas.is_gpu() {
        return;
    }
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    let max_dim = vw.max(vh);
    let scale_a = |base: u8| -> u8 { (f32::from(base) * enter_t).round().clamp(0.0, 255.0) as u8 };

    let a1 = scale_a(if state.theme_dark { 30 } else { 18 });
    let a2 = scale_a(if state.theme_dark { 24 } else { 14 });
    let a3 = scale_a(if state.theme_dark { 16 } else { 10 });
    canvas.radial_glow(
        [vw * 0.18, vh * 0.06],
        max_dim * 0.46,
        palette.accent.with_alpha(a1),
    );
    canvas.radial_glow(
        [vw * 0.84, vh * 0.90],
        max_dim * 0.44,
        palette.warning.with_alpha(a2),
    );
    canvas.radial_glow(
        [vw * 0.06, vh * 0.50],
        max_dim * 0.28,
        palette.success.with_alpha(a3),
    );

    let grid_col = if state.theme_dark {
        Color::rgba(244, 232, 236, scale_a(14))
    } else {
        Color::rgba(42, 33, 37, scale_a(14))
    };
    canvas.dot_grid([0.0, 0.0, vw, vh], 24.0, grid_col);
}

/// Renders the TACTILE machined hardware console Session Hub into `canvas`.
pub(super) fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let palette = palette_for_state(state);
    let tokens = TactileConsoleTokens::for_mode(state.theme_dark);
    let style = theme_style(state.theme_dark);
    let enter_t = if canvas.is_gpu() {
        let spring_t = state.hub_transition.current.clamp(0.0, 1.0);
        let zoom_opacity = state.hub.transition.hub_opacity();
        (spring_t * zoom_opacity).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let enter_slide_y = if canvas.is_gpu() {
        (1.0 - enter_t) * 12.0
    } else {
        0.0
    };

    let ctx = TactileHubCtx {
        state,
        metrics,
        palette: &palette,
        tokens,
        style,
        focused_id,
        enter_t,
    };

    canvas.clear(palette.bg_canvas);
    draw_backdrop(canvas, state, metrics, &palette, enter_t);

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() { 8.0 } else { 14.0 };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let edge_v = if metrics.height <= 420 { 8.0 } else { 12.0 };
    let mut cursor_y = safe[1] + edge_v + enter_slide_y;
    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 28.0 } else { 0.0 };
    let footer_gap = if show_footer { 8.0 } else { 0.0 };
    let bottom_limit = safe[1] + safe[3] - edge_v - footer_h - footer_gap;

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

    // Measure exact right cluster width so inline shell switches only appear when all chips fit
    // cleanly while preserving generous center window-drag space on desktop.
    let right_cluster_w = compute_header_right_width(metrics, inner_w, connected, show_csd, gap);
    let inline_shell_w = if inner_w >= 1140.0 { 82.0 } else { 72.0 };
    let shells_total_w = if allowed_shells.is_empty() {
        0.0
    } else {
        (allowed_shells.len() as f32) * inline_shell_w
            + ((allowed_shells.len().saturating_sub(1)) as f32) * gap
    };
    let inline_shells = can_switch_shell
        && !allowed_shells.is_empty()
        && (214.0 + shells_total_w + 56.0 + right_cluster_w <= inner_w);

    // 1. Brushed Anodized Console Header Rail.
    let header_h = btn_h + 12.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    draw_console_header(
        canvas,
        &ctx,
        header_rect,
        btn_h,
        connected,
        show_csd,
        inline_shells,
        inline_shell_w,
        &allowed_shells,
    );
    cursor_y += header_h + if metrics.height <= 420 { 8.0 } else { 10.0 };

    // Optional dedicated recessed shell switch strip on compact/narrow viewports.
    if can_switch_shell && !inline_shells && !allowed_shells.is_empty() {
        let strip_h = btn_h;
        let strip_rect = [inner_x, cursor_y, inner_w, strip_h];
        draw_shell_switch_strip(canvas, &ctx, strip_rect, &allowed_shells, gap);
        cursor_y += strip_h + if metrics.height <= 420 { 8.0 } else { 10.0 };
    }

    // 2. Recessed Hardware Switch Tabs with top LED slits and sliding indicator.
    let tray_pad = if metrics.height <= 420 { 3.0 } else { 4.0 };
    let tab_tray_h = btn_h + tray_pad * 2.0;
    let tab_tray_rect = [inner_x, cursor_y, inner_w, tab_tray_h];
    draw_console_tabs(canvas, &ctx, tab_tray_rect, tray_pad, btn_h, gap);
    cursor_y += tab_tray_h + if metrics.height <= 420 { 8.0 } else { 10.0 };

    // 3. Active Console Deck Content.
    let content_h = (bottom_limit - cursor_y).max(60.0);
    let content_rect = [inner_x, cursor_y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "hub_content", content_rect);

    match state.hub.active_tab {
        HubTab::DirectHosts => draw_tactile_direct_hosts(canvas, &ctx, content_rect),
        HubTab::SealSkinApps => draw_tactile_sealskin_apps(canvas, &ctx, content_rect),
        HubTab::RunningSessions => draw_tactile_running_sessions(canvas, &ctx, content_rect),
        HubTab::PairConnect => {
            draw_pair_connect(canvas, state, metrics, &palette, content_rect, focused_id);
        }
    }

    canvas.end_region();

    // 4. PromptFont hardware navigation legend footer on roomy viewports.
    if show_footer {
        let footer_rect = [inner_x, bottom_limit + footer_gap, inner_w, footer_h];
        draw_prompt_footer(canvas, state, &palette, footer_rect);
    }

    // 5. GPU Zoom-In / Zoom-Out illuminated focus bracket anchored to `origin_rect`.
    if canvas.is_gpu() && state.hub.transition.is_active() {
        draw_zoom_focus_bracket(canvas, &ctx);
    }
}

/// Computes the exact horizontal width needed by the right-side header button cluster.
fn compute_header_right_width(
    metrics: &DisplayMetrics,
    inner_w: f32,
    connected: bool,
    show_csd: bool,
    gap: f32,
) -> f32 {
    let mut w = 8.0_f32;
    if show_csd {
        let csd_w = if metrics.touch { 44.0 } else { 32.0 };
        w += csd_w * 3.0 + 4.0 * 2.0 + gap + 8.0;
    }
    if connected {
        let resume_w = if metrics.is_compact() {
            if metrics.touch { 88.0 } else { 82.0 }
        } else {
            116.0
        };
        w += resume_w + gap;
    }
    let theme_w = if metrics.is_compact() {
        if metrics.touch { 66.0 } else { 62.0 }
    } else {
        86.0
    };
    w += theme_w + gap;

    if inner_w >= 460.0 || !connected {
        let refresh_w = if metrics.touch {
            if inner_w >= 620.0 { 96.0 } else { 48.0 }
        } else if inner_w >= 620.0 {
            88.0
        } else {
            36.0
        };
        w += refresh_w + gap;
    }
    w
}

/// Draws TACTILE's brushed anodized console header rail with left emerald/amber LED status strip,
/// inline shell rocker switches, Resume/Theme/Refresh controls, and desktop CSD buttons.
#[expect(
    clippy::too_many_arguments,
    reason = "console header helper passes canvas, shared context, geometry, connection/CSD flags, and shell switcher layout"
)]
fn draw_console_header(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    header_rect: [f32; 4],
    btn_h: f32,
    connected: bool,
    show_csd: bool,
    inline_shells: bool,
    inline_shell_w: f32,
    allowed_shells: &[UiShellId],
) {
    let shell = UiShellId::Tactile;
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let metrics = ctx.metrics;
    let state = ctx.state;

    canvas.begin_region(RegionKind::Chrome, "hub_header", header_rect);

    let header_bot = palette.surface_1.blend_over(palette.bg_canvas);
    let header_top = lifted_surface(header_bot, palette, state.theme_dark);
    let status_led = match state.snapshot.status {
        ConnectionStatus::Connected => tokens.led_emerald,
        ConnectionStatus::Connecting
        | ConnectionStatus::Reconnecting
        | ConnectionStatus::Disconnected => tokens.led_amber,
        ConnectionStatus::Failed => palette.danger,
    };

    draw_hub_panel(
        canvas,
        shell,
        header_rect,
        HubPanelStyle {
            radius: ctx.style.panel_radius,
            chamfer: 0.0,
            fill_top: header_top,
            fill_bot: header_bot,
            border: palette.border_strong,
            border_width: 1.0,
            specular_alpha: ctx.style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
            accent_bar: None,
            recessed_bevel: true,
        },
    );

    // Brushed horizontal console seam and recessed bottom lip.
    let seam_x = header_rect[0] + 14.0;
    let seam_w = (header_rect[2] - 28.0).max(0.0);
    if seam_w > 8.0 {
        canvas.hairline_h(
            seam_x,
            header_rect[1] + 2.0,
            seam_w,
            tokens
                .bevel_hi
                .with_alpha(ctx.fade_alpha(tokens.bevel_hi.a)),
        );
        canvas.hairline_h(
            seam_x,
            header_rect[1] + header_rect[3] - 2.0,
            seam_w,
            tokens
                .bevel_lo
                .with_alpha(ctx.fade_alpha(tokens.bevel_lo.a)),
        );
    }

    // Left vertical emerald/amber hardware LED status strip.
    let strip_h = (header_rect[3] - 14.0).max(16.0);
    let strip_rect = [
        header_rect[0] + 4.0,
        header_rect[1] + (header_rect[3] - strip_h) * 0.5,
        4.0,
        strip_h,
    ];
    if canvas.is_gpu() {
        let pulse = 0.78 + 0.22 * (state.motion.pulse_secs * 2.6).sin();
        let glow_a = ctx.fade_alpha((128.0 * pulse).round().clamp(0.0, 255.0) as u8);
        canvas.focus_glow(strip_rect, 2.0, 6.0, status_led.with_alpha(glow_a));
    }
    canvas.rounded_rect(strip_rect, 2.0, status_led);

    // Subtle anodized mounting dots on roomy desktop viewports.
    if !metrics.is_compact() && header_rect[2] >= 640.0 {
        let top_ry = header_rect[1] + 5.0;
        let bot_ry = header_rect[1] + header_rect[3] - 5.0;
        let rx_l = header_rect[0] + 12.0;
        let rx_r = header_rect[0] + header_rect[2] - 6.0;
        canvas.circle([rx_l, top_ry], 1.2, tokens.rivet);
        canvas.circle([rx_l, bot_ry], 1.2, tokens.rivet);
        canvas.circle([rx_r, top_ry], 1.2, tokens.rivet);
        canvas.circle([rx_r, bot_ry], 1.2, tokens.rivet);
    }

    let gap = 6.0_f32;
    let btn_y = header_rect[1] + 6.0;
    let mut right_edge = header_rect[0] + header_rect[2] - 8.0;

    // Far-right integrated native desktop CSD buttons (`hub:win_min`, `hub:win_max`, `hub:win_close`).
    if show_csd {
        let csd_w = if metrics.touch { 44.0 } else { 32.0 };
        let csd_gap = 4.0_f32;
        right_edge -= csd_w;
        draw_csd_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Close,
            ctx.focused_id == Some("hub:win_close"),
        );
        right_edge -= csd_gap + csd_w;
        draw_csd_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Maximize,
            ctx.focused_id == Some("hub:win_max"),
        );
        right_edge -= csd_gap + csd_w;
        draw_csd_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Minimize,
            ctx.focused_id == Some("hub:win_min"),
        );
        right_edge -= gap + 4.0;
        canvas.hairline_v(
            right_edge + 2.0,
            btn_y + 5.0,
            (btn_h - 10.0).max(4.0),
            palette.border_strong,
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
            palette,
            shell,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:resume",
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [right_edge, btn_y, resume_w, btn_h],
                focused: ctx.focused_id == Some("hub:resume"),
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
        palette,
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
            focused: ctx.focused_id == Some("theme:toggle"),
            active: false,
            primary: false,
            danger: false,
        },
    );
    right_edge -= gap;

    let show_refresh = header_rect[2] >= 460.0 || !connected;
    if show_refresh {
        let refresh_w = if metrics.touch {
            if header_rect[2] >= 620.0 { 96.0 } else { 48.0 }
        } else if header_rect[2] >= 620.0 {
            88.0
        } else {
            36.0
        };
        if right_edge - refresh_w >= header_rect[0] + 128.0 {
            right_edge -= refresh_w;
            draw_hub_button(
                canvas,
                palette,
                shell,
                state.theme_dark,
                HubButtonSpec {
                    id: "hub:refresh",
                    role: ElementRole::Button,
                    label: if refresh_w >= 80.0 { "Refresh" } else { "" },
                    icon: Some(icons::ui::REPEAT),
                    rect: [right_edge, btn_y, refresh_w, btn_h],
                    focused: ctx.focused_id == Some("hub:refresh"),
                    active: false,
                    primary: false,
                    danger: false,
                },
            );
            right_edge -= gap;
        }
    }

    // Left brand medallion + bold industrial console title.
    let brand_badge = btn_h.min(30.0);
    let brand_x = header_rect[0] + 16.0;
    let brand_y = btn_y + (btn_h - brand_badge) * 0.5;
    draw_brand_medallion(
        canvas,
        palette,
        shell,
        header_bot,
        [brand_x, brand_y, brand_badge, brand_badge],
    );

    let title_x = brand_x + brand_badge + 10.0;
    let title_w = if inline_shells {
        136.0_f32
    } else {
        (right_edge - title_x - 4.0).max(40.0)
    };
    let title_sz = if metrics.is_compact() { 13.5 } else { 15.0 };
    let title_text = fit_text_face(Face::Bold, "SELKIES HUB", title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &title_text,
    );

    // Inline recessed shell rocker chips on wide viewports (leaving open drag space in center).
    if inline_shells {
        let start_x = title_x + title_w + 10.0;
        let tray_w = (allowed_shells.len() as f32) * inline_shell_w
            + ((allowed_shells.len().saturating_sub(1)) as f32) * gap
            + 6.0;
        let max_tray_right = right_edge - 48.0;
        if start_x + tray_w <= max_tray_right {
            let tray_rect = [start_x - 3.0, btn_y - 2.0, tray_w, btn_h + 4.0];
            draw_recessed_trough(canvas, ctx, tray_rect, 9.0);
            for (idx, &sh) in allowed_shells.iter().enumerate() {
                let sx = start_x + (idx as f32) * (inline_shell_w + gap);
                let sh_id = format!("shell:{}", sh.as_str());
                draw_hub_button(
                    canvas,
                    palette,
                    shell,
                    state.theme_dark,
                    HubButtonSpec {
                        id: &sh_id,
                        role: ElementRole::Chip,
                        label: shell_short_name(sh),
                        icon: None,
                        rect: [sx, btn_y, inline_shell_w, btn_h],
                        focused: ctx.focused_id == Some(sh_id.as_str()),
                        active: sh == state.active_shell,
                        primary: false,
                        danger: false,
                    },
                );
            }
        }
    }

    canvas.end_region();
}

/// Draws a dedicated recessed shell switcher strip on narrow or compact viewports.
fn draw_shell_switch_strip(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    strip_rect: [f32; 4],
    allowed_shells: &[UiShellId],
    gap: f32,
) {
    canvas.begin_region(RegionKind::Chrome, "hub_shells", strip_rect);
    let count = allowed_shells.len();
    let sw = (strip_rect[2] - gap * ((count.saturating_sub(1)) as f32)) / (count as f32);
    for (idx, &sh) in allowed_shells.iter().enumerate() {
        let sx = strip_rect[0] + (idx as f32) * (sw + gap);
        let sh_id = format!("shell:{}", sh.as_str());
        draw_hub_button(
            canvas,
            ctx.palette,
            UiShellId::Tactile,
            ctx.state.theme_dark,
            HubButtonSpec {
                id: &sh_id,
                role: ElementRole::Chip,
                label: shell_short_name(sh),
                icon: None,
                rect: [sx, strip_rect[1], sw, strip_rect[3]],
                focused: ctx.focused_id == Some(sh_id.as_str()),
                active: sh == ctx.state.active_shell,
                primary: false,
                danger: false,
            },
        );
    }
    canvas.end_region();
}

/// Draws TACTILE's recessed hardware switch tab bay with top LED slits and sliding indicator.
fn draw_console_tabs(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    tray_rect: [f32; 4],
    tray_pad: f32,
    btn_h: f32,
    gap: f32,
) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;

    canvas.begin_region(RegionKind::Chrome, "hub_tabs", tray_rect);
    draw_recessed_trough(canvas, ctx, tray_rect, ctx.style.panel_radius);

    let running_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.running.len());
    let apps_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.apps.len());
    let inner_x = tray_rect[0] + tray_pad;
    let inner_w = (tray_rect[2] - tray_pad * 2.0).max(40.0);
    let tab_y = tray_rect[1] + tray_pad;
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
            palette.accent,
        ),
        (
            HubTab::SealSkinApps,
            "hub:tab:1",
            apps_label.as_str(),
            icons::ui::GRID,
            tokens.led_amber,
        ),
        (
            HubTab::RunningSessions,
            "hub:tab:2",
            sessions_label.as_str(),
            icons::ui::PLAY,
            tokens.led_emerald,
        ),
        (
            HubTab::PairConnect,
            "hub:tab:3",
            "Pair",
            icons::ui::QR,
            tokens.accent_hi,
        ),
    ];

    for (idx, (tab_kind, tab_id, label, icon_glyph, led_tint)) in tabs.into_iter().enumerate() {
        let tx = inner_x + (idx as f32) * (tab_w + gap);
        let tab_rect = [tx, tab_y, tab_w, btn_h];
        let active = state.hub.active_tab == tab_kind;
        let focused = ctx.focused_id == Some(tab_id);
        let show_icon = tab_w >= 92.0;

        draw_hub_button(
            canvas,
            palette,
            UiShellId::Tactile,
            state.theme_dark,
            HubButtonSpec {
                id: tab_id,
                role: ElementRole::Tab,
                label,
                icon: if show_icon { Some(icon_glyph) } else { None },
                rect: tab_rect,
                focused,
                active,
                primary: false,
                danger: false,
            },
        );

        // Recessed hardware switch top LED slit.
        let slit_w = (tab_w * 0.24).clamp(14.0, 34.0);
        let slit_rect = [tx + (tab_w - slit_w) * 0.5, tab_y + 3.0, slit_w, 2.2];
        if active {
            if canvas.is_gpu() {
                canvas.focus_glow(
                    slit_rect,
                    1.1,
                    4.0,
                    led_tint.with_alpha(ctx.fade_alpha(120)),
                );
            }
            canvas.rounded_rect(slit_rect, 1.1, led_tint);
        } else {
            canvas.rounded_rect(slit_rect, 1.1, palette.border_subtle);
        }
    }

    // Smooth GPU sliding underside hardware bar driven by `state.hub_tab_indicator`.
    let tab_pos = if canvas.is_gpu() {
        state.hub_tab_indicator.current.clamp(0.0, 3.0)
    } else {
        state.hub.active_tab.index() as f32
    };
    let ind_tab_x = inner_x + tab_pos * (tab_w + gap);
    let bar_w = (tab_w * 0.44).clamp(26.0, 86.0);
    let bar_x = ind_tab_x + (tab_w - bar_w) * 0.5;
    let bar_rect = [bar_x, tab_y + btn_h - 3.0, bar_w, 2.6];
    if canvas.is_gpu() {
        canvas.focus_glow(
            bar_rect,
            1.3,
            5.0,
            palette.accent.with_alpha(ctx.fade_alpha(118)),
        );
        canvas.grad_h(bar_rect, 1.3, tokens.accent_hi, tokens.led_amber);
    } else {
        canvas.rounded_rect(bar_rect, 1.3, palette.accent);
    }

    canvas.end_region();
}

/// Renders TACTILE machined rack bays for saved direct Selkies hosts (`HubTab::DirectHosts`).
fn draw_tactile_direct_hosts(canvas: &mut Canvas, ctx: &TactileHubCtx<'_>, area: [f32; 4]) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;
    let metrics = ctx.metrics;
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    if state.hub.saved_hosts.is_empty() {
        draw_hub_panel(
            canvas,
            UiShellId::Tactile,
            area,
            HubPanelStyle {
                radius: ctx.style.panel_radius,
                chamfer: 0.0,
                fill_top: tokens.bay_top,
                fill_bot: tokens.bay_bot,
                border: palette.border_strong,
                border_width: 1.0,
                specular_alpha: ctx.style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
                accent_bar: Some(tokens.led_amber),
                recessed_bevel: true,
            },
        );
        let pad_x = 18.0_f32;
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
            UiShellId::Tactile,
            state.theme_dark,
            HubButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair Host",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 74.0, 156.0, btn_h],
                focused: ctx.focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    }

    let mut grid_y = area[1];
    if area[3] >= 180.0 {
        let count_tag = format!("{} BAYS", state.hub.saved_hosts.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            "DIRECT HOST RACK",
            Some((&count_tag, palette.text_muted)),
            palette.text_muted,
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
        let hit_rect = [x, y, col_w, card_h];
        let action_id = format!("hub:connect:{}", host.id);
        let is_focused = ctx.focused_id == Some(action_id.as_str());
        let elev = ctx.card_lift(canvas, &action_id);
        let paint_rect = [x, y - elev * 2.0, col_w, card_h];

        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_1)
        } else {
            tokens.bay_bot.blend_over(palette.bg_canvas)
        };
        let fill_top = if is_focused {
            lifted_surface(bg, palette, state.theme_dark)
        } else {
            tokens.bay_top.blend_over(palette.bg_canvas)
        };
        let ink = contrast_ink(bg, palette);
        let rail_col = if is_focused {
            palette.focus_halo
        } else {
            match host.transport {
                TransportKind::WebRtc => tokens.led_emerald,
                TransportKind::WebSockets => tokens.led_amber,
            }
        };

        if canvas.is_gpu() && (is_focused || elev > 0.04) {
            let halo_a = if is_focused {
                ctx.fade_alpha(152)
            } else {
                ctx.fade_alpha((96.0 * elev).round().clamp(0.0, 255.0) as u8)
            };
            let glow_col = ui_kit::lerp_color(palette.focus_halo, tokens.led_amber, 0.35);
            canvas.focus_glow(
                paint_rect,
                ctx.style.panel_radius,
                10.0 + elev * 4.0,
                glow_col.with_alpha(halo_a),
            );
        }

        draw_hub_panel(
            canvas,
            UiShellId::Tactile,
            paint_rect,
            HubPanelStyle {
                radius: ctx.style.panel_radius,
                chamfer: 0.0,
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
                specular_alpha: if is_focused || elev > 0.2 {
                    ctx.style.specular_alpha.saturating_add(24)
                } else {
                    ctx.style.specular_alpha
                },
                shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
                accent_bar: Some(rail_col),
                recessed_bevel: true,
            },
        );

        canvas.tag_element(
            &action_id,
            ElementRole::Card,
            &host.name,
            hit_rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );

        let py = paint_rect[1];
        let pad_x = 16.0_f32;
        let top_y = py + 12.0;
        let badge_h = 20.0_f32;
        let (transport_label, transport_tint) = match host.transport {
            TransportKind::WebSockets => ("WS", tokens.led_amber),
            TransportKind::WebRtc => ("WEBRTC", tokens.led_emerald),
        };
        let tr_w = badge_pill_width(canvas, transport_label, badge_h);
        let tls_w = if host.tls_fingerprint.is_some() && col_w >= 340.0 {
            badge_pill_width(canvas, "TLS PINNED", badge_h)
        } else {
            0.0
        };

        let mut badge_right = x + col_w - pad_x;
        if tls_w > 0.0 {
            badge_right -= tls_w;
            let (fg, bbg, border) = tinted_badge_colors(tokens.led_emerald, bg, palette);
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

        // Recessed host monitor well.
        let icon_box = 28.0_f32;
        let icon_rect = [x + pad_x, top_y, icon_box, icon_box];
        draw_recessed_trough(canvas, ctx, icon_rect, 7.0);
        let (ifg, _, _) = tinted_badge_colors(transport_tint, tokens.trough, palette);
        canvas.icon(icon_rect, 15.0, icons::ui::MONITOR, ifg);

        let title_x = x + pad_x + icon_box + 10.0;
        let title_w = (badge_right - title_x - 8.0).max(32.0);
        let fitted_title = fit_text_face(Face::Bold, &host.name, title_w, 15.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 2.0, title_w, 24.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );

        // Monospaced endpoint bay.
        let url_y = top_y + 34.0;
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

        // Footer metadata + CONNECT hardware prompt.
        let foot_y = py + card_h - 26.0;
        let (foot_icon, foot_icon_col, status_str) = if host.tls_fingerprint.is_some() {
            (
                icons::ui::SHIELD,
                tokens.led_emerald,
                "TLS pinned certificate",
            )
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
        let cta_w = if show_cta { 74.0 } else { 0.0 };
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

/// Renders TACTILE's recessed machined SealSkin application launch bays with uploaded app logo
/// medallions, individual hardware capability switches (`NVENC`, `DRI3`, `URL`), live launch
/// telemetry, and smooth GPU spring hover elevation.
fn draw_tactile_sealskin_apps(canvas: &mut Canvas, ctx: &TactileHubCtx<'_>, area: [f32; 4]) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;
    let metrics = ctx.metrics;
    let btn_h = if metrics.touch { 48.0 } else { 38.0 };
    let surface_1 = palette.surface_1.blend_over(palette.bg_canvas);

    let Some(ws) = state.hub.sealskin.as_ref() else {
        draw_hub_panel(
            canvas,
            UiShellId::Tactile,
            area,
            HubPanelStyle {
                radius: ctx.style.panel_radius,
                chamfer: 0.0,
                fill_top: tokens.bay_top,
                fill_bot: tokens.bay_bot,
                border: palette.border_strong,
                border_width: 1.0,
                specular_alpha: ctx.style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
                accent_bar: Some(tokens.led_amber),
                recessed_bevel: true,
            },
        );
        let pad_x = 18.0_f32;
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
            UiShellId::Tactile,
            state.theme_dark,
            HubButtonSpec {
                id: "hub:tab:3",
                role: ElementRole::Button,
                label: "Open Pair",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 74.0, 156.0, btn_h],
                focused: ctx.focused_id == Some("hub:tab:3"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    };

    let mut grid_y = area[1];

    // 1. Recessed Console Search / Quick-Launch URL Filter Bay.
    let search_h = if metrics.touch { 46.0 } else { 36.0 };
    let grid_gap = 12.0_f32;
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 580.0 {
        2
    } else {
        1
    };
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
        // Align search input to column 0 width on multi-column layouts so 4-way D-pad navigation
        // traverses cleanly down and across launch bays without column capture.
        let search_slot_w = if cols >= 2 {
            let col0_w = (area[2] - grid_gap * ((cols - 1) as f32)) / (cols as f32);
            (col0_w - 4.0).clamp(200.0, 440.0).min(area[2])
        } else {
            area[2]
        };
        let input_w = (search_slot_w - clear_w - search_gap).max(80.0);
        let input_rect = [area[0], grid_y, input_w, search_h];
        let search_focused = ctx.focused_id == Some("hub:search");
        let input_bg = tokens.trough.blend_over(palette.bg_canvas);
        let input_ink = contrast_ink(input_bg, palette);

        if canvas.is_gpu() && search_focused {
            canvas.focus_glow(
                input_rect,
                ctx.style.btn_radius,
                8.0,
                palette.focus_halo.with_alpha(ctx.fade_alpha(132)),
            );
        }
        draw_recessed_trough(canvas, ctx, input_rect, ctx.style.btn_radius);
        canvas.outline(
            input_rect,
            ctx.style.btn_radius,
            if search_focused { 2.0 } else { 1.0 },
            if search_focused {
                palette.focus_halo
            } else if is_url_query {
                tokens.led_emerald
            } else {
                palette.border_strong
            },
        );
        if is_url_query {
            canvas.rounded_rect(
                [
                    input_rect[0] + 3.0,
                    input_rect[1] + 6.0,
                    3.0,
                    search_h - 12.0,
                ],
                1.5,
                tokens.led_emerald,
            );
        }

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
                tokens.led_emerald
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
            let (fg, bbg, border) = tinted_badge_colors(tokens.led_emerald, input_bg, palette);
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
            "Filter launch bays or paste URL..."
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
                UiShellId::Tactile,
                state.theme_dark,
                HubButtonSpec {
                    id: "hub:search_clear",
                    role: ElementRole::Button,
                    label: "",
                    icon: Some(icons::ui::CLOSE),
                    rect: clear_rect,
                    focused: ctx.focused_id == Some("hub:search_clear"),
                    active: false,
                    primary: false,
                    danger: false,
                },
            );
        }

        // Right-aligned SealSkin console link telemetry.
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
                tinted_badge_colors(tokens.led_amber, palette.bg_canvas, palette);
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

        grid_y += search_h + if metrics.height <= 420 { 8.0 } else { 10.0 };
    }

    // 2. Live container launch telemetry bay when an app is starting.
    if let Some(launch) = ws.active_launch.as_ref()
        && area[1] + area[3] - grid_y >= 136.0
    {
        let banner_h = 52.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
        draw_hub_panel(
            canvas,
            UiShellId::Tactile,
            banner,
            HubPanelStyle {
                radius: ctx.style.panel_radius,
                chamfer: 0.0,
                fill_top: lifted_surface(surface_2, palette, state.theme_dark),
                fill_bot: surface_2,
                border: palette.accent,
                border_width: 1.0,
                specular_alpha: ctx.style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
                accent_bar: Some(tokens.led_amber),
                recessed_bevel: true,
            },
        );

        draw_live_led_dot(
            canvas,
            [area[0] + 18.0, grid_y + 17.0],
            tokens.led_amber,
            state,
        );
        let pct_str = format!("{}%", launch.pct.min(100));
        let pct_w = 46.0_f32;
        let label = format!("Launching {}: {}", launch.app_name, launch.stage);
        let label_w = (area[2] - 44.0 - pct_w).max(0.0);
        let fitted = fit_text_face(Face::Bold, &label, label_w, 12.0);
        let _ = canvas.text_clipped_face(
            [area[0] + 32.0, grid_y + 8.0, label_w, 18.0],
            12.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 14.0 - pct_w, grid_y + 8.0, pct_w, 18.0],
            12.0,
            Face::MonoBold,
            palette.accent,
            TextAlign::Right,
            &pct_str,
        );

        let track = [
            area[0] + 14.0,
            grid_y + 34.0,
            (area[2] - 28.0).max(10.0),
            8.0,
        ];
        draw_launch_progress_bar(canvas, palette, track, launch.pct);
        grid_y += banner_h + 10.0;
    }

    let (filtered_apps, url_filtered) = filter_sealskin_apps(&ws.apps, &state.hub.search_query);

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 140.0 {
        let count_tag = format!("{} MODULES", filtered_apps.len());
        let header_title = if url_filtered {
            "URL-CAPABLE LAUNCH BAYS"
        } else {
            "MACHINED APP LAUNCH BAYS"
        };
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            header_title,
            Some((&count_tag, palette.text_muted)),
            palette.text_muted,
        );
        grid_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    if filtered_apps.is_empty() {
        let empty_rect = [area[0], grid_y, area[2], avail_h.clamp(60.0, 128.0)];
        draw_recessed_trough(canvas, ctx, empty_rect, ctx.style.panel_radius);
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

    let col_w = (area[2] - grid_gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 190.0 { 84.0 } else { 112.0 };
    let max_rows = ((avail_h + grid_gap) / (card_h + grid_gap))
        .floor()
        .max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);

    for (idx, app) in filtered_apps.into_iter().take(max_cards).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = area[0] + (col as f32) * (col_w + grid_gap);
        let y = grid_y + (row as f32) * (card_h + grid_gap);
        if y + card_h > area[1] + area[3] + 0.5 {
            break;
        }
        let hit_rect = [x, y, col_w, card_h];
        let action_id = format!("hub:launch:{}", app.id);
        let is_focused = ctx.focused_id == Some(action_id.as_str());
        let elev = ctx.card_lift(canvas, &action_id);
        let paint_rect = [x, y - elev * 2.5, col_w, card_h];
        let card_launch = ws
            .active_launch
            .as_ref()
            .filter(|l| l.app_name.eq_ignore_ascii_case(&app.name));

        draw_app_launch_bay(
            canvas,
            ctx,
            app,
            &action_id,
            hit_rect,
            paint_rect,
            is_focused,
            elev,
            card_launch.map(|l| l.pct),
            surface_1,
        );
    }
}

/// Draws a single TACTILE recessed machined application launch bay with uploaded app logo
/// medallion, individual `NVENC` / `DRI3` / `URL` capability switches, and GPU elevation glow.
#[expect(
    clippy::too_many_arguments,
    reason = "launch bay painter takes canvas, shared context, app metadata, hit/paint geometry, focus/lift, launch percent, and backing surface"
)]
fn draw_app_launch_bay(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    app: &SealSkinAppCard,
    action_id: &str,
    hit_rect: [f32; 4],
    paint_rect: [f32; 4],
    is_focused: bool,
    elev: f32,
    launch_pct: Option<u8>,
    surface_1: Color,
) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;

    let bg = if is_focused {
        palette.accent_soft.blend_over(surface_1)
    } else {
        tokens.bay_bot.blend_over(palette.bg_canvas)
    };
    let fill_top = if is_focused {
        lifted_surface(bg, palette, state.theme_dark)
    } else {
        tokens.bay_top.blend_over(palette.bg_canvas)
    };
    let ink = contrast_ink(bg, palette);
    let rail_col = if app.running_count > 0 {
        tokens.led_emerald
    } else if launch_pct.is_some() {
        tokens.led_amber
    } else if is_focused {
        palette.focus_halo
    } else {
        palette.border_strong
    };

    if canvas.is_gpu() && (is_focused || elev > 0.04) {
        let glow_col = if app.running_count > 0 && !is_focused {
            tokens.led_emerald
        } else {
            ui_kit::lerp_color(palette.focus_halo, tokens.led_amber, 0.35)
        };
        let glow_a = if is_focused {
            ctx.fade_alpha(154)
        } else {
            ctx.fade_alpha((108.0 * elev).round().clamp(0.0, 255.0) as u8)
        };
        canvas.focus_glow(
            paint_rect,
            ctx.style.panel_radius,
            10.0 + elev * 4.5,
            glow_col.with_alpha(glow_a),
        );
    }

    draw_hub_panel(
        canvas,
        UiShellId::Tactile,
        paint_rect,
        HubPanelStyle {
            radius: ctx.style.panel_radius,
            chamfer: 0.0,
            fill_top,
            fill_bot: bg,
            border: if is_focused {
                palette.focus_halo
            } else if launch_pct.is_some() {
                tokens.led_amber
            } else if elev > 0.25 {
                palette.border_strong
            } else {
                palette.border_subtle
            },
            border_width: if is_focused { 2.0 } else { 1.0 },
            specular_alpha: if is_focused || elev > 0.2 {
                ctx.style.specular_alpha.saturating_add(28)
            } else {
                ctx.style.specular_alpha
            },
            shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
            accent_bar: Some(rail_col),
            recessed_bevel: true,
        },
    );

    canvas.tag_element(
        action_id,
        ElementRole::Card,
        &app.name,
        hit_rect,
        is_focused,
        true,
        Some(ink),
        Some(bg),
    );

    let x = paint_rect[0];
    let y = paint_rect[1];
    let col_w = paint_rect[2];
    let card_h = paint_rect[3];
    let pad_x = 15.0_f32;
    let top_y = y + 11.0;
    let logo_sz = if card_h >= 100.0 { 40.0 } else { 30.0 };

    // Recessed machined logo medallion well.
    let well_rect = [x + pad_x - 2.0, top_y - 2.0, logo_sz + 4.0, logo_sz + 4.0];
    draw_recessed_trough(canvas, ctx, well_rect, 9.0);
    let logo_rect = [x + pad_x, top_y, logo_sz, logo_sz];
    draw_app_logo_or_badge(
        canvas,
        state,
        palette,
        UiShellId::Tactile,
        bg,
        app,
        logo_rect,
    );

    // Top-right bay status badge with live LED when running.
    let badge_h = 20.0_f32;
    let mut right_cursor = x + col_w - pad_x;
    let running_label = if app.running_count > 0 {
        format!("{} LIVE", app.running_count)
    } else if launch_pct.is_some() {
        "BOOTING".to_owned()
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
            let (bfg, bbg, bborder) = tinted_badge_colors(tokens.led_emerald, bg, palette);
            ui_kit::badge_pill(
                canvas,
                [right_cursor, top_y + 1.0, badge_w, badge_h],
                &running_label,
                bfg,
                bbg,
                bborder,
            );
        } else if launch_pct.is_some() {
            let (bfg, bbg, bborder) = tinted_badge_colors(tokens.led_amber, bg, palette);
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

    // App title + category subtitle beside logo well.
    let title_x = x + pad_x + logo_sz + 11.0;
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

    // Bottom recessed hardware capability switch bank (`NVENC`, `DRI3`, `URL`) or launch progress.
    if let Some(pct) = launch_pct {
        let prog_y = y + card_h - 18.0;
        let track = [x + pad_x, prog_y, (col_w - pad_x * 2.0).max(20.0), 7.0];
        draw_launch_progress_bar(canvas, palette, track, pct);
    } else {
        let bank_h = 22.0_f32;
        let bank_y = y + card_h - bank_h - 8.0;
        let bank_w = (col_w - pad_x * 2.0).max(40.0);
        let bank_rect = [x + pad_x, bank_y, bank_w, bank_h];
        draw_recessed_trough(canvas, ctx, bank_rect, 6.0);

        let chip_h = 16.0_f32;
        let chip_y = bank_y + (bank_h - chip_h) * 0.5;
        let mut chip_x = bank_rect[0] + 4.0;
        let chip_limit = bank_rect[0] + bank_rect[2] - 24.0;

        let mut switches: Vec<(&str, Color)> = Vec::with_capacity(3);
        if app.nvidia_support {
            switches.push(("NVENC", tokens.led_emerald));
        }
        if app.dri3_support {
            switches.push(("DRI3", tokens.sky));
        }
        if app.url_support {
            switches.push(("URL", tokens.led_amber));
        }

        if switches.is_empty() {
            let cw = badge_pill_width(canvas, "APP", chip_h);
            if chip_x + cw <= chip_limit {
                let bbg = palette.surface_2.blend_over(palette.bg_canvas);
                draw_hardware_cap_switch(
                    canvas,
                    [chip_x, chip_y, cw, chip_h],
                    "APP",
                    palette.text_muted,
                    bbg,
                    palette.border_subtle,
                    palette.text_muted,
                );
            }
        } else {
            for (label, tint) in switches {
                let cw = badge_pill_width(canvas, label, chip_h) + 6.0;
                if chip_x + cw > chip_limit {
                    break;
                }
                let (fg, cbg, border) = tinted_badge_colors(tint, tokens.trough, palette);
                draw_hardware_cap_switch(
                    canvas,
                    [chip_x, chip_y, cw, chip_h],
                    label,
                    fg,
                    cbg,
                    border,
                    tint,
                );
                chip_x += cw + 4.0;
            }
        }

        // Right launch trigger indicator inside the recessed deck.
        canvas.icon(
            [bank_rect[0] + bank_rect[2] - 19.0, chip_y + 1.0, 14.0, 14.0],
            12.0,
            icons::ui::PLAY,
            if is_focused {
                palette.focus_halo
            } else {
                palette.accent
            },
        );
    }
}

/// Renders a single machined micro-switch capability badge (`NVENC`, `DRI3`, `URL`) with a tiny
/// illuminated status dot on its left edge.
fn draw_hardware_cap_switch(
    canvas: &mut Canvas,
    rect: [f32; 4],
    label: &str,
    fg: Color,
    bg: Color,
    border: Color,
    led: Color,
) {
    if rect[2] <= 4.0 || rect[3] <= 4.0 {
        return;
    }
    canvas.rounded_rect(rect, 4.0, bg);
    canvas.outline(rect, 4.0, 1.0, border);
    canvas.circle([rect[0] + 6.0, rect[1] + rect[3] * 0.5], 2.0, led);
    let text_x = rect[0] + 10.0;
    let text_w = (rect[2] - 13.0).max(4.0);
    let sz = (rect[3] * 0.56).clamp(8.5, 10.5);
    let fitted = canvas.fit_text_face(Face::MonoBold, sz, label, text_w);
    let _ = canvas.text_clipped_face(
        [text_x, rect[1], text_w, rect[3]],
        sz,
        Face::MonoBold,
        fg,
        TextAlign::Center,
        &fitted,
    );
}

/// Renders TACTILE's monitor-bezel 16:9 live running session preview cards (`HubTab::RunningSessions`).
fn draw_tactile_running_sessions(canvas: &mut Canvas, ctx: &TactileHubCtx<'_>, area: [f32; 4]) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;
    let metrics = ctx.metrics;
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

    // Active background session console strip when connected and height permits.
    let banner_h = btn_h + 18.0;
    if connected && area[3] >= banner_h + 150.0 {
        let banner_rect = [area[0], cursor_y, area[2], banner_h];
        let banner_bg = palette.accent_soft.blend_over(surface_1);
        draw_hub_panel(
            canvas,
            UiShellId::Tactile,
            banner_rect,
            HubPanelStyle {
                radius: ctx.style.panel_radius,
                chamfer: 0.0,
                fill_top: lifted_surface(banner_bg, palette, state.theme_dark),
                fill_bot: banner_bg,
                border: tokens.led_emerald,
                border_width: 1.5,
                specular_alpha: ctx.style.specular_alpha,
                shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
                accent_bar: Some(tokens.led_emerald),
                recessed_bevel: true,
            },
        );

        let resume_w = if metrics.is_compact() { 116.0 } else { 154.0 };
        let resume_x = banner_rect[0] + banner_rect[2] - 10.0 - resume_w;
        let resume_y = banner_rect[1] + (banner_h - btn_h) * 0.5;
        draw_hub_button(
            canvas,
            palette,
            UiShellId::Tactile,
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
                focused: ctx.focused_id == Some("hub:resume_session"),
                active: false,
                primary: true,
                danger: false,
            },
        );

        let led_cx = banner_rect[0] + 22.0;
        let led_cy = banner_rect[1] + banner_h * 0.5;
        draw_live_led_dot(canvas, [led_cx, led_cy], tokens.led_emerald, state);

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
            "Stream remains connected while you switch bays or launch apps.",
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
        draw_recessed_trough(canvas, ctx, empty_rect, ctx.style.panel_radius);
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
        let count_tag = format!("{} LIVE MONITORS", running.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, cursor_y, (area[2] - 4.0).max(0.0), 18.0],
            "LIVE SESSION MONITOR WALL",
            Some((&count_tag, tokens.led_emerald)),
            palette.text_muted,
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
        let ideal_preview_h = ((col_w - 20.0) * 9.0 / 16.0).clamp(96.0, 186.0);
        let max_card_h = avail_h.min(ideal_preview_h + foot_h + 14.0);
        let preview_h = (max_card_h - foot_h - 14.0).max(84.0);
        let card_h = preview_h + foot_h + 14.0;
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
            draw_monitor_bezel_card(
                canvas,
                ctx,
                sess,
                idx,
                [x, y, col_w, card_h],
                preview_h,
                btn_h,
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
            draw_monitor_compact_row(canvas, ctx, sess, [area[0], y, area[2], row_h], btn_h);
        }
    }
}

/// Draws a single TACTILE monitor-bezel 16:9 live running session preview card.
fn draw_monitor_bezel_card(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    sess: &RunningSessionCard,
    idx: usize,
    rect: [f32; 4],
    preview_h: f32,
    btn_h: f32,
) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;
    let metrics = ctx.metrics;

    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let card_focused =
        ctx.focused_id == Some(attach_id.as_str()) || ctx.focused_id == Some(stop_id.as_str());
    let elev = ctx
        .card_lift(canvas, &attach_id)
        .max(ctx.card_lift(canvas, &stop_id));
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let led_col = if is_starting {
        tokens.led_amber
    } else {
        Color::hex(0x22e58b)
    };
    let rail_col = if is_starting {
        tokens.led_amber
    } else {
        tokens.led_emerald
    };

    let paint_rect = [rect[0], rect[1] - elev * 2.0, rect[2], rect[3]];
    if canvas.is_gpu() && (card_focused || elev > 0.04) {
        let glow_a = if card_focused {
            ctx.fade_alpha(138)
        } else {
            ctx.fade_alpha((94.0 * elev).round().clamp(0.0, 255.0) as u8)
        };
        canvas.focus_glow(
            paint_rect,
            ctx.style.panel_radius,
            10.0 + elev * 4.0,
            rail_col.with_alpha(glow_a),
        );
    }

    draw_hub_panel(
        canvas,
        UiShellId::Tactile,
        paint_rect,
        HubPanelStyle {
            radius: ctx.style.panel_radius,
            chamfer: 0.0,
            fill_top: tokens.bay_top.blend_over(palette.bg_canvas),
            fill_bot: tokens.bay_bot.blend_over(palette.bg_canvas),
            border: if card_focused {
                palette.focus_halo
            } else {
                palette.border_strong
            },
            border_width: if card_focused { 1.5 } else { 1.0 },
            specular_alpha: ctx.style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
            accent_bar: Some(rail_col),
            recessed_bevel: true,
        },
    );

    // Outer recessed monitor bezel housing the 16:9 screen.
    let pad_l = 12.0_f32;
    let pad_r = 10.0_f32;
    let pad_t = 9.0_f32;
    let bezel_rect = [
        paint_rect[0] + pad_l,
        paint_rect[1] + pad_t,
        (paint_rect[2] - pad_l - pad_r).max(44.0),
        preview_h,
    ];
    let screen_r = 6.0_f32;
    canvas.rounded_rect(bezel_rect, screen_r + 2.0, tokens.bezel_well);
    canvas.outline(bezel_rect, screen_r + 2.0, 1.0, tokens.bevel_lo);

    let preview_rect = [
        bezel_rect[0] + 3.0,
        bezel_rect[1] + 3.0,
        (bezel_rect[2] - 6.0).max(36.0),
        (bezel_rect[3] - 6.0).max(36.0),
    ];
    canvas.rounded_rect(preview_rect, screen_r, Color::hex(0x0b0e14));

    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            preview_rect,
            tex_id,
            screen_r,
            0.0,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else if let Some((logo_tex, logo_img)) = state.hub_app_logo(&sess.app_id) {
        let logo_sz = (preview_rect[3] * 0.44).clamp(32.0, 56.0);
        let lr = [
            preview_rect[0] + (preview_rect[2] - logo_sz) * 0.5,
            preview_rect[1] + (preview_rect[3] - logo_sz) * 0.40,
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
        let icon_sz = (preview_rect[3] * 0.36).clamp(24.0, 40.0);
        canvas.icon(
            [
                preview_rect[0],
                preview_rect[1],
                preview_rect[2],
                preview_rect[3] * 0.72,
            ],
            icon_sz,
            icons::ui::MONITOR,
            Color::rgba(220, 230, 248, 96),
        );
    }

    // Bottom dark telemetry scrim for crisp white overlaid session labels.
    let scrim_h = (preview_rect[3] * 0.48).clamp(36.0, 60.0);
    let scrim_rect = [
        preview_rect[0],
        preview_rect[1] + preview_rect[3] - scrim_h,
        preview_rect[2],
        scrim_h,
    ];
    canvas.grad_v(
        scrim_rect,
        screen_r,
        Color::rgba(8, 10, 14, 18),
        Color::rgba(8, 10, 14, 228),
    );

    // Top-left illuminated bezel LED status capsule.
    let live_lbl = if is_starting { "STARTING" } else { "LIVE" };
    let pill_w = badge_pill_width(canvas, live_lbl, 20.0) + 12.0;
    let pill_rect = [preview_rect[0] + 7.0, preview_rect[1] + 7.0, pill_w, 20.0];
    canvas.rounded_rect(pill_rect, 10.0, Color::rgba(10, 12, 18, 228));
    canvas.outline(pill_rect, 10.0, 1.0, led_col.with_alpha(150));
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

    // Top-right broadcast monitor channel readout (`CH-01`, `CH-02`, ...).
    if preview_rect[2] >= 180.0 {
        let ch_lbl = format!("CH-{:02}", idx + 1);
        let ch_w = 46.0_f32;
        let ch_rect = [
            preview_rect[0] + preview_rect[2] - 7.0 - ch_w,
            preview_rect[1] + 7.0,
            ch_w,
            19.0,
        ];
        canvas.rounded_rect(ch_rect, 4.0, Color::rgba(10, 12, 18, 210));
        canvas.outline(ch_rect, 4.0, 1.0, Color::rgba(255, 255, 255, 36));
        let _ = canvas.text_clipped_face(
            ch_rect,
            9.5,
            Face::MonoBold,
            Color::rgba(232, 224, 228, 236),
            TextAlign::Center,
            &ch_lbl,
        );
    }

    // Bottom overlaid session name + mono ID inside the monitor bezel.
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
        Color::rgba(218, 226, 240, 232),
        TextAlign::Left,
        &fitted_id,
    );

    canvas.outline(preview_rect, screen_r, 1.0, Color::rgba(255, 255, 255, 28));

    // Bottom hardware control deck with crisp `[Resume]` and `[Stop]` switches.
    let foot_y = rect[1] + pad_t + preview_h + 8.0;
    let inner_w = (rect[2] - pad_l - pad_r).max(80.0);
    let btn_gap = 8.0_f32;
    let stop_w = (if metrics.touch { 88.0_f32 } else { 82.0_f32 }).min(inner_w * 0.42);
    let stop_x = rect[0] + rect[2] - pad_r - stop_w;

    if sess.can_reattach {
        let resume_w = (inner_w - stop_w - btn_gap).max(48.0);
        draw_hub_button(
            canvas,
            palette,
            UiShellId::Tactile,
            state.theme_dark,
            HubButtonSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [rect[0] + pad_l, foot_y, resume_w, btn_h],
                focused: ctx.focused_id == Some(attach_id.as_str()),
                active: false,
                primary: true,
                danger: false,
            },
        );
    }

    draw_hub_button(
        canvas,
        palette,
        UiShellId::Tactile,
        state.theme_dark,
        HubButtonSpec {
            id: &stop_id,
            role: ElementRole::Button,
            label: "Stop",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, foot_y, stop_w, btn_h],
            focused: ctx.focused_id == Some(stop_id.as_str()),
            active: false,
            primary: false,
            danger: true,
        },
    );
}

/// Draws a compact horizontal monitor-bezel row for short landscape viewports.
fn draw_monitor_compact_row(
    canvas: &mut Canvas,
    ctx: &TactileHubCtx<'_>,
    sess: &RunningSessionCard,
    row_rect: [f32; 4],
    btn_h: f32,
) {
    let palette = ctx.palette;
    let tokens = ctx.tokens;
    let state = ctx.state;
    let metrics = ctx.metrics;
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let rail_col = if is_starting {
        tokens.led_amber
    } else {
        tokens.led_emerald
    };

    draw_hub_panel(
        canvas,
        UiShellId::Tactile,
        row_rect,
        HubPanelStyle {
            radius: ctx.style.panel_radius,
            chamfer: 0.0,
            fill_top: tokens.bay_top.blend_over(palette.bg_canvas),
            fill_bot: tokens.bay_bot.blend_over(palette.bg_canvas),
            border: palette.border_strong,
            border_width: 1.0,
            specular_alpha: ctx.style.specular_alpha,
            shadow: Color::rgba(0, 0, 0, ctx.fade_alpha(ctx.style.shadow_alpha)),
            accent_bar: Some(rail_col),
            recessed_bevel: true,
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
            UiShellId::Tactile,
            state.theme_dark,
            HubButtonSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [attach_x, btn_y, attach_w, btn_h],
                focused: ctx.focused_id == Some(attach_id.as_str()),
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
        UiShellId::Tactile,
        state.theme_dark,
        HubButtonSpec {
            id: &stop_id,
            role: ElementRole::Button,
            label: "Stop",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, btn_y, stop_w, btn_h],
            focused: ctx.focused_id == Some(stop_id.as_str()),
            active: false,
            primary: false,
            danger: true,
        },
    );

    // Mini 16:9 monitor bezel thumbnail on the left.
    let thumb_h = (row_rect[3] - 14.0).max(28.0);
    let thumb_w = (thumb_h * 16.0 / 9.0).min(96.0);
    let thumb_rect = [
        row_rect[0] + 12.0,
        row_rect[1] + (row_rect[3] - thumb_h) * 0.5,
        thumb_w,
        thumb_h,
    ];
    canvas.rounded_rect(thumb_rect, 6.0, tokens.bezel_well);
    if let Some((tex_id, img)) = state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            thumb_rect,
            tex_id,
            6.0,
            0.0,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else {
        canvas.icon(thumb_rect, 16.0, icons::ui::MONITOR, rail_col);
    }
    canvas.outline(thumb_rect, 6.0, 1.0, palette.border_subtle);
    draw_live_led_dot(
        canvas,
        [thumb_rect[0] + 8.0, thumb_rect[1] + 8.0],
        rail_col,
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

/// Draws a recessed anodized hardware trough with inset top shadow and bottom specular lip.
fn draw_recessed_trough(canvas: &mut Canvas, ctx: &TactileHubCtx<'_>, rect: [f32; 4], radius: f32) {
    if rect[2] <= 2.0 || rect[3] <= 2.0 {
        return;
    }
    let tokens = ctx.tokens;
    canvas.rounded_rect(rect, radius, tokens.trough);
    let inset = radius.clamp(2.0, rect[2] * 0.25);
    let line_w = (rect[2] - inset * 2.0).max(0.0);
    if line_w > 2.0 {
        canvas.hairline_h(rect[0] + inset, rect[1] + 1.0, line_w, tokens.bevel_lo);
        canvas.hairline_h(
            rect[0] + inset,
            rect[1] + rect[3] - 1.0,
            line_w,
            tokens
                .bevel_hi
                .with_alpha(if tokens.dark { 26 } else { 110 }),
        );
    }
    canvas.outline(rect, radius, 1.0, ctx.palette.border_subtle);
}

/// Draws an illuminated machined hardware focus bracket anchored around
/// `state.hub.transition.origin_rect` during active GPU `ZoomIn` and `ZoomOut` transitions.
fn draw_zoom_focus_bracket(canvas: &mut Canvas, ctx: &TactileHubCtx<'_>) {
    let tr = &ctx.state.hub.transition;
    if !tr.is_active() {
        return;
    }
    let vw = ctx.metrics.width as f32;
    let vh = ctx.metrics.height as f32;
    let origin = if tr.origin_rect.is_empty() {
        let cw = (vw * 0.42).clamp(160.0, vw * 0.8);
        let ch = (cw * 9.0 / 16.0).clamp(90.0, vh * 0.6);
        [(vw - cw) * 0.5, (vh - ch) * 0.5, cw, ch]
    } else {
        [
            tr.origin_rect.x as f32,
            tr.origin_rect.y as f32,
            tr.origin_rect.w as f32,
            tr.origin_rect.h as f32,
        ]
    };

    let eased = tr.eased_progress();
    let intensity = match tr.kind {
        HubTransitionKind::ZoomIn => (1.0 - eased * 0.72).clamp(0.18, 1.0),
        HubTransitionKind::ZoomOut => (0.28 + eased * 0.72).clamp(0.18, 1.0),
        HubTransitionKind::Idle => return,
    };
    let expand = match tr.kind {
        HubTransitionKind::ZoomIn => 2.0 + eased * 6.0,
        HubTransitionKind::ZoomOut => 2.0 + (1.0 - eased) * 6.0,
        HubTransitionKind::Idle => 0.0,
    };

    let bx = (origin[0] - expand).clamp(2.0, (vw - 12.0).max(2.0));
    let by = (origin[1] - expand).clamp(2.0, (vh - 12.0).max(2.0));
    let bw = (origin[2] + expand * 2.0).clamp(16.0, (vw - bx - 2.0).max(16.0));
    let bh = (origin[3] + expand * 2.0).clamp(16.0, (vh - by - 2.0).max(16.0));
    let bracket_rect = [bx, by, bw, bh];

    let accent = match tr.kind {
        HubTransitionKind::ZoomIn => ctx.tokens.accent_hi,
        HubTransitionKind::ZoomOut => ctx.tokens.led_emerald,
        HubTransitionKind::Idle => ctx.palette.accent,
    };
    let glow_a = (164.0 * intensity).round().clamp(0.0, 255.0) as u8;
    let stroke_a = (240.0 * intensity).round().clamp(0.0, 255.0) as u8;
    let stroke_col = accent.with_alpha(stroke_a);

    canvas.focus_glow(
        bracket_rect,
        ctx.style.panel_radius + 2.0,
        12.0,
        accent.with_alpha(glow_a),
    );
    canvas.outline(
        bracket_rect,
        ctx.style.panel_radius + 2.0,
        1.5,
        accent.with_alpha(glow_a / 2),
    );

    // Four machined L-shaped corner brackets locking onto the originating hardware bay.
    let arm = (bw.min(bh) * 0.18).clamp(12.0, 26.0);
    let thick = 3.0_f32;
    let corners = [
        // Top-left
        [bx, by, arm, thick],
        [bx, by, thick, arm],
        // Top-right
        [bx + bw - arm, by, arm, thick],
        [bx + bw - thick, by, thick, arm],
        // Bottom-left
        [bx, by + bh - thick, arm, thick],
        [bx, by + bh - arm, thick, arm],
        // Bottom-right
        [bx + bw - arm, by + bh - thick, arm, thick],
        [bx + bw - thick, by + bh - arm, thick, arm],
    ];
    for seg in corners {
        canvas.rounded_rect(seg, 1.5, stroke_col);
    }

    // Illuminated corner lock LEDs.
    let led_col = ctx.tokens.led_amber.with_alpha(stroke_a);
    canvas.circle([bx + 6.0, by + 6.0], 2.2, led_col);
    canvas.circle([bx + bw - 6.0, by + 6.0], 2.2, led_col);
}

/// Short display label for a [`UiShellId`] inside TACTILE console switch strips.
const fn shell_short_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "Vec01",
        UiShellId::Pulse => "Pulse",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::batch::{UiCmd, UiTextureFormat, UiTextureUpload};
    use crate::contract::{ClientCapabilities, InputOwnership, Rect};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
    use crate::state::{LaunchProgress, SavedHost, SealSkinWorkspace};

    fn tactile_test_state(tab: HubTab, dark: bool) -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Tactile;
        state.snapshot.active_shell = UiShellId::Tactile;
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
                    id: "blender".to_owned(),
                    name: "Blender".to_owned(),
                    category: "Studio".to_owned(),
                    running_count: 0,
                    logo_path: Some("/icons/blender.png".to_owned()),
                    nvidia_support: true,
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
                launch_id: "launch-1".to_owned(),
                app_name: "Blender".to_owned(),
                stage: "Allocating NVENC".to_owned(),
                pct: 64,
                error: None,
            }),
        });
        state
    }

    #[test]
    fn tactile_hub_renders_cleanly_on_gpu_and_cpu_across_transitions_textures_and_viewports() {
        let compact_960x640 = DisplayMetrics {
            width: 960,
            height: 640,
            scale: 1.0,
            insets: [0.0; 4],
            touch: false,
            dark_mode: true,
        };
        let viewports = [
            ("desktop_1080p", ViewportPreset::Desktop1080p.metrics()),
            ("handheld_800p", ViewportPreset::Handheld800p.metrics()),
            ("compact_960x640", compact_960x640),
            ("mobile_portrait", ViewportPreset::MobilePortrait.metrics()),
            (
                "mobile_landscape",
                ViewportPreset::MobileLandscape.metrics(),
            ),
        ];

        for dark in [true, false] {
            for tab in [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ] {
                let mut state = tactile_test_state(tab, dark);
                let logo_rgba = [232_u8, 64, 122, 255].repeat(16 * 16);
                let shot_rgba = [28_u8, 204, 142, 255].repeat(32 * 18);
                let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba);
                let shot_tex = state.set_hub_session_preview("sess-1", 32, 18, shot_rgba);

                for (vp_name, mut metrics) in viewports {
                    metrics.dark_mode = dark;
                    let mut inspect = Canvas::new_inspect(metrics);
                    draw(&mut inspect, &state, &metrics, Some("hub:tab:0"));
                    let tree = inspect.into_inspect_tree();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "tactile dark={dark} tab={tab:?} vp={vp_name} lints: {lints:?}"
                    );

                    // 100% 4-way gamepad reachability with zero direction mismatches.
                    let mut rt = SelkiesUi::new(state.clone(), metrics);
                    let nav = rt.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "tactile dark={dark} tab={tab:?} vp={vp_name} nav: {nav:?}"
                    );
                    assert!(
                        nav.mouse_only.is_empty() && nav.dead_ends.is_empty(),
                        "tactile dark={dark} tab={tab:?} vp={vp_name} nav: {nav:?}"
                    );
                    assert_eq!(
                        nav.direction_mismatches, 0,
                        "tactile dark={dark} tab={tab:?} vp={vp_name} nav: {nav:?}"
                    );

                    // Verify uploaded app logo and session preview textures emit GPU Image commands
                    // and CPU rasterizes cleanly without panicking.
                    let gpu_frame = rt.draw_gpu();
                    assert!(!gpu_frame.is_empty());
                    if tab == HubTab::SealSkinApps {
                        assert!(
                            gpu_frame.commands.iter().any(
                                |c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == logo_tex)
                            ),
                            "expected uploaded app logo texture on GPU for {vp_name}"
                        );
                    } else if tab == HubTab::RunningSessions {
                        assert!(
                            gpu_frame.commands.iter().any(
                                |c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == shot_tex)
                            ),
                            "expected uploaded session preview texture on GPU for {vp_name}"
                        );
                    }

                    let cpu = rt.draw_cpu();
                    assert_eq!(cpu.width, metrics.width);
                    assert_eq!(cpu.height, metrics.height);
                }

                // Mid-ZoomIn and mid-ZoomOut GPU transitions emit focus-bracket geometry and zero
                // layout lints on CPU/Inspect.
                if tab == HubTab::SealSkinApps || tab == HubTab::RunningSessions {
                    let metrics = ViewportPreset::Handheld800p.metrics();
                    let origin = Rect::new(40, 220, 360, 120);

                    let mut zoom_in_state = state.clone();
                    zoom_in_state
                        .hub
                        .transition
                        .start_zoom_in(origin, "firefox");
                    let _ = zoom_in_state.tick_hub_springs(140, true);
                    assert_eq!(zoom_in_state.hub.transition.kind, HubTransitionKind::ZoomIn);
                    let mut gpu_in = Canvas::new_gpu(metrics);
                    draw(
                        &mut gpu_in,
                        &zoom_in_state,
                        &metrics,
                        Some("hub:launch:firefox"),
                    );
                    let frame_in = gpu_in.into_gpu_frame().expect("gpu zoom-in frame");
                    assert!(!frame_in.is_empty());
                    let mut insp_in = Canvas::new_inspect(metrics);
                    draw(
                        &mut insp_in,
                        &zoom_in_state,
                        &metrics,
                        Some("hub:launch:firefox"),
                    );
                    assert!(insp_in.into_inspect_tree().lints().is_empty());

                    let mut zoom_out_state = state.clone();
                    zoom_out_state
                        .hub
                        .transition
                        .start_zoom_out(origin, "sess-1");
                    let _ = zoom_out_state.tick_hub_springs(140, true);
                    assert_eq!(
                        zoom_out_state.hub.transition.kind,
                        HubTransitionKind::ZoomOut
                    );
                    let mut gpu_out = Canvas::new_gpu(metrics);
                    draw(
                        &mut gpu_out,
                        &zoom_out_state,
                        &metrics,
                        Some("hub:reattach:sess-1"),
                    );
                    let frame_out = gpu_out.into_gpu_frame().expect("gpu zoom-out frame");
                    assert!(!frame_out.is_empty());
                    let mut insp_out = Canvas::new_inspect(metrics);
                    draw(
                        &mut insp_out,
                        &zoom_out_state,
                        &metrics,
                        Some("hub:reattach:sess-1"),
                    );
                    assert!(insp_out.into_inspect_tree().lints().is_empty());

                    // Verify texture uploads drain cleanly once in SelkiesUi.
                    let mut upload_rt = SelkiesUi::new(state.clone(), metrics);
                    let uploaded = upload_rt.draw_gpu();
                    assert!(uploaded.uploads.iter().any(|u| matches!(
                        u,
                        UiTextureUpload::Full {
                            id,
                            format: UiTextureFormat::Rgba8,
                            ..
                        } if *id == logo_tex || *id == shot_tex
                    )));
                }
            }
        }
    }
}
