/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PULSE theme Session Hub renderer.
//!
//! Renders the native SealSkin Session Hub as a console-grade kinetic obsidian spotlight stage
//! matching the visual DNA of [`crate::shells::pulse`]:
//! - Animated multi-point neon magenta, electric violet, and cyan radial blooms driven by
//!   `state.motion.pulse_secs` and tracking the active tab spotlight (`state.hub_tab_indicator`).
//! - Sleek dark-stage header bar with a magenta-to-cyan crest line, Selkies PULSE brand medallion,
//!   inline or stacked shell chips, vibrant gradient `[Resume]` CTA, theme/refresh pills, and
//!   integrated desktop CSD window pills (`hub:win_min`, `hub:win_max`, `hub:win_close`).
//! - Console tab rail with a GPU-animated glowing magenta-to-cyan sliding underline.
//! - Hero-banner active session spotlight showcasing a large 16:9 live desktop preview
//!   (`canvas.image_rgba`), pulsing neon focus halo, live status pill, gradient `[Resume]` CTA,
//!   and crimson `[Stop]` pill, gracefully adapting to compact horizontal rows on short landscape
//!   viewports.
//! - Elevated SealSkin spotlight app tiles with uploaded app logos, bouncy GPU hover/focus lift
//!   (`state.hub_card_elevation_value`), neon focus rims, capability chips, and energetic gradient
//!   `[Launch]` action pills.
//! - GPU zoom transition choreography (`state.hub.transition`) animating an expanding or
//!   contracting neon spotlight pulse around `origin_rect` while the stage smoothly dims or
//!   brightens.
//! - Vivid, sharp CPU software fallback (`!canvas.is_gpu()`) with zero blur passes and WCAG-safe
//!   contrast across Dark and Light modes on every viewport preset.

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
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, palette_for_state, tinted_badge_colors,
};

use super::{
    CsdKind, HubThemeStyle, draw_app_logo_or_badge, draw_launch_progress_bar, draw_live_led_dot,
    filter_sealskin_apps, looks_like_url,
};

/// Minimum interactive hit-target extent on touch surfaces.
const TOUCH_MIN_PX: f32 = 48.0;

/// Primary rounded corner radius for PULSE Hub stage panels and spotlight cards.
const STAGE_PANEL_RADIUS: f32 = 14.0;

/// Rounded corner radius for PULSE Hub pills, chips, and inputs.
const STAGE_PILL_RADIUS: f32 = 10.0;

/// Returns PULSE's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: STAGE_PANEL_RADIUS,
        btn_radius: STAGE_PILL_RADIUS,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 46 } else { 96 },
        shadow_alpha: if theme_dark { 164 } else { 58 },
        recessed_bevel: false,
        neon_stage: true,
    }
}

/// PULSE console-stage color tokens derived from [`ShellPalette`] for Dark and Light polarity.
#[derive(Clone, Copy)]
struct PulseStageColors {
    palette: ShellPalette,
    dark: bool,
    violet: Color,
    pink_hi: Color,
    stage_top: Color,
    stage_bot: Color,
    card_top: Color,
    card_bot: Color,
    control_fill: Color,
    recess_fill: Color,
    card_border: Color,
    shadow: Color,
    specular_alpha: u8,
}

impl PulseStageColors {
    /// Derives PULSE console-stage tokens matching [`crate::shells::pulse`] for `state`.
    fn from_state(state: &UiState) -> Self {
        let palette = palette_for_state(state);
        if state.theme_dark {
            Self {
                palette,
                dark: true,
                violet: Color::hex(0x8b5cf6),
                pink_hi: Color::hex(0xf472b6),
                stage_top: Color::hex(0x14192c),
                stage_bot: Color::hex(0x0d101d),
                card_top: Color::hex(0x161c30),
                card_bot: Color::hex(0x0f1423),
                control_fill: Color::hex(0x1b2238),
                recess_fill: Color::hex(0x0a0d17),
                card_border: Color::rgba(139, 92, 246, 56),
                shadow: Color::rgba(0, 0, 0, 168),
                specular_alpha: 42,
            }
        } else {
            Self {
                palette,
                dark: false,
                violet: Color::hex(0x7c3aed),
                pink_hi: Color::hex(0xba1668),
                stage_top: Color::hex(0xfafcff),
                stage_bot: Color::hex(0xedf1fa),
                card_top: Color::hex(0xf8faff),
                card_bot: Color::hex(0xeaf0fa),
                control_fill: Color::hex(0xe3e9f7),
                recess_fill: Color::hex(0xdee5f4),
                card_border: Color::rgba(24, 30, 52, 42),
                shadow: Color::rgba(15, 23, 42, 54),
                specular_alpha: 120,
            }
        }
    }

    /// Returns the opaque average backing color for a stage card for WCAG contrast verification.
    fn card_opaque(&self) -> Color {
        self.card_top
            .lerp(self.card_bot, 0.5)
            .blend_over(self.palette.bg_canvas)
    }

    /// Returns the opaque average backing color for the header/tab chrome stage bar.
    fn stage_opaque(&self) -> Color {
        self.stage_top
            .lerp(self.stage_bot, 0.5)
            .blend_over(self.palette.bg_canvas)
    }

    /// Returns the primary neon magenta accent.
    const fn magenta(&self) -> Color {
        self.palette.accent
    }

    /// Returns the electric cyan focus halo accent.
    const fn cyan(&self) -> Color {
        self.palette.focus_halo
    }

    /// Returns the emerald live status accent.
    const fn emerald(&self) -> Color {
        self.palette.success
    }
}

/// Shared per-frame rendering context for PULSE Session Hub helpers.
struct PulseHubCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    colors: PulseStageColors,
    focused_id: Option<&'a str>,
    is_gpu: bool,
}

impl<'a> PulseHubCtx<'a> {
    /// Returns the normalized GPU hover/focus elevation (`0.0..=1.0`) for Hub element `id`.
    fn card_lift(&self, id: &str) -> f32 {
        if self.is_gpu {
            self.state.hub_card_elevation_value(id)
        } else {
            0.0
        }
    }

    /// Returns the standard interactive button height (`48` px on touch, `34` px on desktop).
    fn btn_h(&self) -> f32 {
        if self.metrics.touch {
            TOUCH_MIN_PX
        } else {
            34.0
        }
    }
}

/// Interactive PULSE pill button descriptor.
struct PulseButtonSpec<'a> {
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

/// Renders the PULSE Session Hub into `canvas`.
pub(super) fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let colors = PulseStageColors::from_state(state);
    let is_gpu = canvas.is_gpu();
    let enter_t = if is_gpu {
        let spring_t = state.hub_transition.current.clamp(0.0, 1.0);
        let zoom_opacity = state.hub.transition.hub_opacity();
        (spring_t * zoom_opacity).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let enter_slide_y = (1.0 - enter_t) * 14.0;

    canvas.clear(colors.palette.bg_canvas);
    draw_stage_backdrop(canvas, state, metrics, &colors, enter_t);

    let ctx = PulseHubCtx {
        state,
        metrics,
        colors,
        focused_id,
        is_gpu,
    };

    let safe = metrics.safe_rect();
    let pad = if metrics.is_compact() { 8.0 } else { 14.0 };
    let inner_x = safe[0] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(160.0);
    let top_pad = if metrics.height <= 420 { 8.0 } else { 12.0 };
    let mut cursor_y = safe[1] + top_pad + enter_slide_y;

    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 30.0 } else { 0.0 };
    let footer_gap = if show_footer { 8.0 } else { 0.0 };
    let bottom_limit = safe[1] + safe[3] - top_pad - footer_h - footer_gap;

    // 1. Sleek Dark-Stage Header Bar with inline or stacked shell chips and desktop CSD pills.
    let btn_h = ctx.btn_h();
    let header_h = btn_h + 12.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    let drew_inline_shells = draw_stage_header(canvas, &ctx, header_rect, btn_h);
    cursor_y += header_h + 10.0;

    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;
    if can_switch_shell && !drew_inline_shells && !allowed_shells.is_empty() {
        let strip_rect = [inner_x, cursor_y, inner_w, btn_h];
        draw_shell_strip(canvas, &ctx, strip_rect, &allowed_shells);
        cursor_y += btn_h + 10.0;
    }

    // 2. Console Stage Tab Rail with GPU-animated glowing gradient underline.
    let tab_h = btn_h;
    let tab_rect = [inner_x, cursor_y, inner_w, tab_h];
    draw_stage_tabs(canvas, &ctx, tab_rect);
    cursor_y += tab_h + 10.0;

    // 3. Active Stage Content Region.
    let content_h = (bottom_limit - cursor_y).max(60.0);
    let content_rect = [inner_x, cursor_y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "hub_content", content_rect);
    match state.hub.active_tab {
        HubTab::DirectHosts => draw_direct_hosts_stage(canvas, &ctx, content_rect),
        HubTab::SealSkinApps => draw_apps_stage(canvas, &ctx, content_rect),
        HubTab::RunningSessions => draw_sessions_stage(canvas, &ctx, content_rect),
        HubTab::PairConnect => draw_pair_stage(canvas, &ctx, content_rect),
    }
    canvas.end_region();

    // 4. Console PromptFont Footer on roomy viewports.
    if show_footer {
        let footer_rect = [inner_x, bottom_limit + footer_gap, inner_w, footer_h];
        draw_stage_footer(canvas, &ctx, footer_rect);
    }

    // 5. GPU ZoomIn / ZoomOut spotlight transition choreography overlay.
    if is_gpu && state.hub.transition.is_active() {
        draw_zoom_transition_fx(canvas, &ctx);
    }
}

/// Renders PULSE's animated console spotlight stage backdrop with neon magenta, violet, and cyan
/// radial blooms on GPU canvases, and a crisp flat horizon crest on CPU canvases.
fn draw_stage_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    colors: &PulseStageColors,
    enter_t: f32,
) {
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    if vw <= 0.0 || vh <= 0.0 {
        return;
    }

    if !canvas.is_gpu() {
        // Vivid, clean CPU fallback with zero blur passes: subtle stage crest hairline.
        let crest_w = (vw * 0.64).min(vw);
        let crest_x = (vw - crest_w) * 0.5;
        canvas.hairline_h(
            crest_x,
            1.0,
            crest_w,
            colors
                .magenta()
                .with_alpha(if colors.dark { 120 } else { 80 }),
        );
        return;
    }

    let max_dim = vw.max(vh);
    let pulse = state.motion.pulse_secs;
    let breath = 0.88 + 0.12 * (pulse * 1.15).sin();
    let drift_x = (pulse * 0.55).sin() * (vw * 0.035);
    let drift_y = (pulse * 0.42).cos() * (vh * 0.025);
    let tab_frac = (state.hub_tab_indicator.current.clamp(0.0, 3.0) + 0.5) / 4.0;
    let spotlight_x = vw * (0.18 + tab_frac * 0.64);

    let scale_a = |base: u8| -> u8 {
        (f32::from(base) * enter_t * breath)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    let (a_mag, a_vio, a_cya, a_spot) = if colors.dark {
        (scale_a(62), scale_a(48), scale_a(42), scale_a(44))
    } else {
        (scale_a(30), scale_a(24), scale_a(22), scale_a(22))
    };

    // Overhead magenta key spotlight.
    canvas.radial_glow(
        [vw * 0.50 + drift_x * 0.6, vh * 0.06],
        max_dim * 0.54,
        Color::rgba(236, 72, 153, a_mag),
    );
    // Active-tab tracking neon stage sweep.
    canvas.radial_glow(
        [spotlight_x, vh * 0.16],
        max_dim * 0.34,
        Color::rgba(244, 114, 182, a_spot),
    );
    // Left-wing electric violet rim wash.
    canvas.radial_glow(
        [vw * 0.12 - drift_x, vh * 0.62 + drift_y],
        max_dim * 0.48,
        Color::rgba(139, 92, 246, a_vio),
    );
    // Right-floor neon cyan balance bloom.
    canvas.radial_glow(
        [vw * 0.88 + drift_x * 0.7, vh * 0.80 - drift_y],
        max_dim * 0.48,
        Color::rgba(34, 211, 238, a_cya),
    );
}

/// Renders PULSE's GPU zoom transition spotlight pulse expanding or contracting around
/// `state.hub.transition.origin_rect` while smoothly dimming or brightening the stage.
fn draw_zoom_transition_fx(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>) {
    let tr = &ctx.state.hub.transition;
    if !tr.is_active() {
        return;
    }
    let vw = ctx.metrics.width as f32;
    let vh = ctx.metrics.height as f32;
    let viewport = Rect::new(0, 0, ctx.metrics.width as i32, ctx.metrics.height as i32);
    let t = tr.eased_progress();

    // Smoothly dim the stage on ZoomIn and brighten back into the Hub on ZoomOut.
    let dim_factor = match tr.kind {
        HubTransitionKind::ZoomIn => t,
        HubTransitionKind::ZoomOut => 1.0 - t,
        HubTransitionKind::Idle => 0.0,
    };
    let dim_alpha = (dim_factor * if ctx.colors.dark { 172.0 } else { 112.0 })
        .round()
        .clamp(0.0, 255.0) as u8;
    if dim_alpha > 0 {
        canvas.fill_rect([0.0, 0.0, vw, vh], Color::rgba(6, 8, 16, dim_alpha));
    }

    let origin_f = if tr.origin_rect.is_empty() {
        let cw = (vw * 0.42).max(160.0);
        let ch = (cw * 9.0 / 16.0).clamp(90.0, vh * 0.6);
        [(vw - cw) * 0.5, (vh - ch) * 0.5, cw, ch]
    } else {
        tr.origin_rect.to_f32()
    };
    let active_f = tr
        .active_video_rect(viewport)
        .map_or(origin_f, Rect::to_f32);

    let cx = active_f[0] + active_f[2] * 0.5;
    let cy = active_f[1] + active_f[3] * 0.5;
    let energy = (1.0 - (t * 2.0 - 1.0).abs()).clamp(0.25, 1.0);
    let pulse_radius = (active_f[2].max(active_f[3]) * 0.65).clamp(48.0, vw.max(vh) * 0.72);
    let mag_a = (128.0 * energy).round().clamp(0.0, 255.0) as u8;
    let cya_a = (104.0 * energy).round().clamp(0.0, 255.0) as u8;

    canvas.radial_glow(
        [cx, cy],
        pulse_radius,
        ctx.colors.magenta().with_alpha(mag_a),
    );
    canvas.radial_glow(
        [
            origin_f[0] + origin_f[2] * 0.5,
            origin_f[1] + origin_f[3] * 0.5,
        ],
        pulse_radius * 0.72,
        ctx.colors.cyan().with_alpha(cya_a),
    );

    let ring_r = (STAGE_PANEL_RADIUS * (1.0 - dim_factor * 0.75)).max(3.0);
    let ring_col = ui_kit::lerp_color(ctx.colors.magenta(), ctx.colors.cyan(), t);
    canvas.focus_glow(active_f, ring_r, 14.0, ring_col.with_alpha(mag_a));
    canvas.outline(active_f, ring_r, 2.0, ring_col.with_alpha(220));
}

/// Renders the integrated PULSE dark-stage header bar (`hub_header`) and returns `true` when the
/// shell switcher chips were rendered inline inside the header.
fn draw_stage_header(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    header_rect: [f32; 4],
    btn_h: f32,
) -> bool {
    let state = ctx.state;
    let metrics = ctx.metrics;
    let colors = &ctx.colors;
    let caps = state.snapshot.capabilities;
    let connected = matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let show_csd = caps.is_native
        && !caps.is_mobile
        && state.snapshot.display_mode != DisplayMode::Fullscreen
        && !(metrics.touch && metrics.is_compact());
    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;

    canvas.begin_region(RegionKind::Chrome, "hub_header", header_rect);

    draw_stage_panel(
        canvas,
        ctx,
        header_rect,
        STAGE_PANEL_RADIUS,
        colors.stage_top,
        colors.stage_bot,
        colors.card_border,
        1.0,
        true,
    );

    // Signature PULSE top neon magenta -> violet -> cyan stage crest line.
    let crest_inset = STAGE_PANEL_RADIUS.min(header_rect[2] * 0.15);
    let crest_w = (header_rect[2] - crest_inset * 2.0).max(0.0);
    if crest_w > 8.0 {
        canvas.grad_h(
            [
                header_rect[0] + crest_inset,
                header_rect[1] + 1.0,
                crest_w,
                2.0,
            ],
            1.0,
            colors
                .magenta()
                .with_alpha(if colors.dark { 215 } else { 170 }),
            colors
                .cyan()
                .with_alpha(if colors.dark { 215 } else { 170 }),
        );
    }

    let gap = 6.0_f32;
    let btn_y = header_rect[1] + 6.0;
    let mut right_edge = header_rect[0] + header_rect[2] - 8.0;

    // Far-right desktop CSD controls styled as sleek dark-stage icon pills.
    if show_csd {
        let csd_w = if metrics.touch { TOUCH_MIN_PX } else { 32.0 };
        let csd_gap = 4.0_f32;
        right_edge -= csd_w;
        draw_pulse_csd_pill(
            canvas,
            ctx,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Close,
            ctx.focused_id == Some("hub:win_close"),
        );
        right_edge -= csd_gap + csd_w;
        draw_pulse_csd_pill(
            canvas,
            ctx,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Maximize,
            ctx.focused_id == Some("hub:win_max"),
        );
        right_edge -= csd_gap + csd_w;
        draw_pulse_csd_pill(
            canvas,
            ctx,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Minimize,
            ctx.focused_id == Some("hub:win_min"),
        );
        right_edge -= gap + 4.0;
        canvas.hairline_v(
            right_edge + 2.0,
            btn_y + 6.0,
            (btn_h - 12.0).max(4.0),
            colors.palette.border_subtle,
        );
        right_edge -= 4.0;
    }

    // Active session Resume CTA when connected.
    if connected {
        let resume_w = if metrics.is_compact() {
            if metrics.touch { 88.0 } else { 82.0 }
        } else {
            116.0
        };
        right_edge -= resume_w;
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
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

    // Dark/Light polarity toggle (`theme:toggle`).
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
    draw_pulse_button(
        canvas,
        ctx,
        PulseButtonSpec {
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

    // Manual catalog/sessions refresh trigger (`hub:refresh`).
    let show_refresh = header_rect[2] >= 460.0 || !connected;
    if show_refresh {
        let refresh_w = if metrics.touch {
            if header_rect[2] >= 680.0 {
                96.0
            } else {
                TOUCH_MIN_PX
            }
        } else if header_rect[2] >= 620.0 {
            88.0
        } else {
            36.0
        };
        if right_edge - refresh_w >= header_rect[0] + 124.0 {
            right_edge -= refresh_w;
            draw_pulse_button(
                canvas,
                ctx,
                PulseButtonSpec {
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

    // Left brand identity: glowing PULSE Selkies medallion + bold title + PULSE stage badge.
    let brand_sz = btn_h.min(30.0);
    let brand_x = header_rect[0] + 12.0;
    let brand_y = btn_y + (btn_h - brand_sz) * 0.5;
    ui_kit::draw_selkies_mark(
        canvas,
        [brand_x, brand_y, brand_sz, brand_sz],
        colors.magenta(),
        colors.cyan(),
        Color::WHITE,
    );

    let title_x = brand_x + brand_sz + 10.0;
    let title_sz = if metrics.is_compact() { 13.5 } else { 15.5 };
    let shell_w = if header_rect[2] >= 1140.0 {
        80.0
    } else if metrics.touch {
        66.0
    } else {
        70.0
    };
    let shells_total_w = if allowed_shells.is_empty() {
        0.0
    } else {
        (allowed_shells.len() as f32) * shell_w
            + ((allowed_shells.len().saturating_sub(1)) as f32) * gap
    };
    let min_drag_space = 56.0_f32;
    let pulse_tag_w = badge_pill_width(canvas, "PULSE", 20.0);
    let compact_title_w = 96.0_f32;
    let inline_shells = can_switch_shell
        && !allowed_shells.is_empty()
        && (title_x + compact_title_w + 10.0 + shells_total_w + min_drag_space <= right_edge);

    let show_pulse_tag = !inline_shells && (right_edge - title_x >= 180.0);
    let title_w = if inline_shells {
        compact_title_w
    } else if show_pulse_tag {
        (right_edge - title_x - pulse_tag_w - 14.0).clamp(48.0, 140.0)
    } else {
        (right_edge - title_x - 6.0).max(40.0)
    };
    let title_raw = if inline_shells {
        "SELKIES"
    } else {
        "SELKIES HUB"
    };
    let stage_bg = colors.stage_opaque();
    let title_ink = safe_ink(colors.palette.text_primary, stage_bg, &colors.palette);
    let fitted_title = fit_text_face(Face::Bold, title_raw, title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        Face::Bold,
        title_ink,
        TextAlign::Left,
        &fitted_title,
    );

    if show_pulse_tag {
        let measured = canvas
            .measure_text_face(Face::Bold, title_sz, &fitted_title)
            .0;
        let tag_x = (title_x + measured + 10.0).min(right_edge - pulse_tag_w - 6.0);
        if tag_x + pulse_tag_w <= right_edge - 4.0 {
            let (bfg, bbg, bborder) =
                tinted_badge_colors(colors.magenta(), stage_bg, &colors.palette);
            ui_kit::badge_pill(
                canvas,
                [tag_x, btn_y + (btn_h - 20.0) * 0.5, pulse_tag_w, 20.0],
                "PULSE",
                bfg,
                bbg,
                bborder,
            );
        }
    }

    if inline_shells {
        let start_x = title_x + compact_title_w + 8.0;
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = start_x + (idx as f32) * (shell_w + gap);
            let sh_id = format!("shell:{}", sh.as_str());
            draw_pulse_button(
                canvas,
                ctx,
                PulseButtonSpec {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_short_name(sh),
                    icon: None,
                    rect: [sx, btn_y, shell_w, btn_h],
                    focused: ctx.focused_id == Some(sh_id.as_str()),
                    active: sh == state.active_shell,
                    primary: false,
                    danger: false,
                },
            );
        }
    }

    canvas.end_region();
    inline_shells
}

/// Renders the dedicated PULSE shell switcher strip on narrow/medium viewports.
fn draw_shell_strip(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    strip_rect: [f32; 4],
    allowed_shells: &[UiShellId],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_shells", strip_rect);
    let gap = 6.0_f32;
    let count = allowed_shells.len();
    let sw = (strip_rect[2] - gap * ((count.saturating_sub(1)) as f32)) / (count as f32);
    for (idx, &sh) in allowed_shells.iter().enumerate() {
        let sx = strip_rect[0] + (idx as f32) * (sw + gap);
        let sh_id = format!("shell:{}", sh.as_str());
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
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

/// Renders the four PULSE console-stage navigation tabs with a GPU-animated glowing gradient
/// underline driven by `state.hub_tab_indicator.current`.
fn draw_stage_tabs(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, tab_rect: [f32; 4]) {
    let state = ctx.state;
    let colors = &ctx.colors;
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", tab_rect);

    let running_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.running.len());
    let apps_count = state.hub.sealskin.as_ref().map_or(0, |ws| ws.apps.len());
    let gap = 6.0_f32;
    let tab_w = (tab_rect[2] - gap * 3.0) / 4.0;
    let apps_label = if apps_count > 0 && tab_w >= 122.0 {
        format!("Apps ({apps_count})")
    } else {
        "Apps".to_owned()
    };
    let sessions_label = if running_count > 0 && tab_w >= 138.0 {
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
        let tx = tab_rect[0] + (idx as f32) * (tab_w + gap);
        let active = state.hub.active_tab == tab_kind;
        let show_icon = tab_w >= 92.0;
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: tab_id,
                role: ElementRole::Tab,
                label,
                icon: if show_icon { Some(icon_glyph) } else { None },
                rect: [tx, tab_rect[1], tab_w, tab_rect[3]],
                focused: ctx.focused_id == Some(tab_id),
                active,
                primary: false,
                danger: false,
            },
        );
    }

    // Smooth GPU sliding neon gradient underline driven by `state.hub_tab_indicator`.
    let tab_pos = if ctx.is_gpu {
        state.hub_tab_indicator.current.clamp(0.0, 3.0)
    } else {
        state.hub.active_tab.index() as f32
    };
    let ind_x = tab_rect[0] + tab_pos * (tab_w + gap);
    let bar_w = (tab_w * 0.56).clamp(30.0, 112.0);
    let bar_x = ind_x + (tab_w - bar_w) * 0.5;
    let bar_h = 3.0_f32;
    let bar_y = tab_rect[1] + tab_rect[3] - bar_h - 0.5;
    if ctx.is_gpu {
        canvas.focus_glow(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            8.0,
            colors.magenta().with_alpha(164),
        );
        canvas.grad_h(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            colors.magenta(),
            colors.cyan(),
        );
    } else {
        canvas.grad_h(
            [bar_x, bar_y, bar_w, bar_h],
            bar_h * 0.5,
            colors.magenta(),
            colors.cyan(),
        );
    }

    canvas.end_region();
}

/// Renders the PULSE Direct Hosts spotlight stage (`HubTab::DirectHosts`).
fn draw_direct_hosts_stage(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, area: [f32; 4]) {
    let state = ctx.state;
    let colors = &ctx.colors;
    let btn_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        38.0
    };

    if state.hub.saved_hosts.is_empty() {
        draw_stage_panel(
            canvas,
            ctx,
            area,
            STAGE_PANEL_RADIUS,
            colors.card_top,
            colors.card_bot,
            colors.card_border,
            1.0,
            true,
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        let bg_opaque = colors.card_opaque();
        let (ifg, ibg, iborder) = tinted_badge_colors(colors.magenta(), bg_opaque, &colors.palette);
        canvas.rounded_rect([area[0] + pad_x, area[1] + 16.0, 32.0, 32.0], 9.0, ibg);
        canvas.outline(
            [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0],
            9.0,
            1.0,
            iborder,
        );
        canvas.icon(
            [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0],
            17.0,
            icons::ui::PLUG,
            ifg,
        );

        let title_x = area[0] + pad_x + 42.0;
        let title_w = (inner_w - 42.0).max(0.0);
        let title = fit_text_face(Face::Bold, "No Saved Direct Hosts", title_w, 15.5);
        let _ = canvas.text_clipped_face(
            [title_x, area[1] + 20.0, title_w, 24.0],
            15.5,
            Face::Bold,
            safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &title,
        );
        let msg = fit_text(
            "Pair a Selkies server to save direct WebRTC or WebSockets endpoints.",
            inner_w,
            13.0,
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 56.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &msg,
        );
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair Host",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 86.0, 160.0, btn_h],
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
        let count_tag = format!("{} SAVED", state.hub.saved_hosts.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            "DIRECT STREAM STAGE",
            Some((&count_tag, colors.pink_hi)),
            colors.palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = 12.0_f32;
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 220.0 { 96.0 } else { 116.0 };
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
        let lift = ctx.card_lift(&action_id);
        let paint_rect = [x, y - lift * 2.5, col_w, card_h];

        let transport_tint = match host.transport {
            TransportKind::WebRtc => colors.emerald(),
            TransportKind::WebSockets => colors.magenta(),
        };
        let fill_top = if is_focused {
            colors
                .magenta()
                .with_alpha(if colors.dark { 42 } else { 24 })
                .blend_over(colors.card_top)
        } else {
            colors.card_top
        };
        let fill_bot = if is_focused {
            colors
                .violet
                .with_alpha(if colors.dark { 36 } else { 20 })
                .blend_over(colors.card_bot)
        } else {
            colors.card_bot
        };
        let bg_opaque = fill_top
            .lerp(fill_bot, 0.5)
            .blend_over(colors.palette.bg_canvas);
        let ink = safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette);

        if ctx.is_gpu && (is_focused || lift > 0.04) {
            let glow_col = if is_focused {
                colors.cyan()
            } else {
                transport_tint
            };
            let glow_a = if is_focused {
                182
            } else {
                (118.0 * lift).round().clamp(0.0, 255.0) as u8
            };
            canvas.focus_glow(
                paint_rect,
                STAGE_PANEL_RADIUS,
                11.0 + lift * 5.0,
                glow_col.with_alpha(glow_a),
            );
        }

        draw_stage_panel(
            canvas,
            ctx,
            paint_rect,
            STAGE_PANEL_RADIUS,
            fill_top,
            fill_bot,
            if is_focused {
                colors.cyan()
            } else if lift > 0.25 {
                colors.magenta().with_alpha(164)
            } else {
                colors.card_border
            },
            if is_focused { 2.0 } else { 1.0 },
            true,
        );

        // Left neon stage accent rail.
        canvas.rounded_rect(
            [
                paint_rect[0] + 3.0,
                paint_rect[1] + 12.0,
                3.0,
                (paint_rect[3] - 24.0).max(8.0),
            ],
            1.5,
            if is_focused {
                colors.cyan()
            } else {
                transport_tint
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
            Some(bg_opaque),
        );

        let pad_x = 16.0_f32;
        let top_y = paint_rect[1] + 12.0;
        let badge_h = 20.0_f32;
        let transport_label = match host.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "WEBRTC",
        };
        let tr_w = badge_pill_width(canvas, transport_label, badge_h);
        let tls_w = if host.tls_fingerprint.is_some() && col_w >= 340.0 {
            badge_pill_width(canvas, "TLS PINNED", badge_h)
        } else {
            0.0
        };

        let mut badge_right = paint_rect[0] + col_w - pad_x;
        if tls_w > 0.0 {
            badge_right -= tls_w;
            let (fg, bbg, border) =
                tinted_badge_colors(colors.emerald(), bg_opaque, &colors.palette);
            ui_kit::badge_pill(
                canvas,
                [badge_right, top_y + 2.0, tls_w, badge_h],
                "TLS PINNED",
                fg,
                bbg,
                border,
            );
            badge_right -= 6.0;
        }
        badge_right -= tr_w;
        let (tfg, tbg, tborder) = tinted_badge_colors(transport_tint, bg_opaque, &colors.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_right, top_y + 2.0, tr_w, badge_h],
            transport_label,
            tfg,
            tbg,
            tborder,
        );

        // Left host medallion + bold host name.
        let icon_box = 28.0_f32;
        let (ifg, ibg, iborder) = tinted_badge_colors(transport_tint, bg_opaque, &colors.palette);
        canvas.rounded_rect([paint_rect[0] + pad_x, top_y, icon_box, icon_box], 8.0, ibg);
        canvas.outline(
            [paint_rect[0] + pad_x, top_y, icon_box, icon_box],
            8.0,
            1.0,
            iborder,
        );
        canvas.icon(
            [paint_rect[0] + pad_x, top_y, icon_box, icon_box],
            14.5,
            icons::ui::MONITOR,
            ifg,
        );

        let title_x = paint_rect[0] + pad_x + icon_box + 10.0;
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

        // Monospaced endpoint URL.
        let url_y = top_y + 34.0;
        let url_w = (col_w - pad_x * 2.0).max(0.0);
        let fitted_url = fit_text_face(Face::Mono, &host.url, url_w, 12.0);
        let _ = canvas.text_clipped_face(
            [paint_rect[0] + pad_x, url_y, url_w, 18.0],
            12.0,
            Face::Mono,
            safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fitted_url,
        );

        // Bottom row: TLS status + neon CONNECT pill.
        let foot_y = paint_rect[1] + card_h - 30.0;
        let (foot_icon, foot_col, status_str) = if host.tls_fingerprint.is_some() {
            (icons::ui::SHIELD, colors.emerald(), "TLS pinned endpoint")
        } else {
            (
                icons::ui::PLUG,
                colors.palette.text_muted,
                "Direct Selkies host",
            )
        };
        canvas.icon(
            [paint_rect[0] + pad_x, foot_y + 4.0, 14.0, 14.0],
            13.0,
            foot_icon,
            foot_col,
        );

        let show_pill = col_w >= 250.0;
        let pill_w = if show_pill { 88.0 } else { 0.0 };
        let status_w = (col_w - pad_x * 2.0 - 20.0 - pill_w - 8.0).max(20.0);
        let fitted_status = fit_text(status_str, status_w, 11.0);
        let _ = canvas.text_clipped_face(
            [paint_rect[0] + pad_x + 20.0, foot_y + 3.0, status_w, 16.0],
            11.0,
            Face::Regular,
            safe_ink(colors.palette.text_muted, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fitted_status,
        );

        if show_pill {
            draw_visual_cta_pill(
                canvas,
                ctx,
                [paint_rect[0] + col_w - pad_x - pill_w, foot_y, pill_w, 22.0],
                "Connect",
                icons::ui::PLAY,
                is_focused || lift > 0.25,
            );
        }
    }
}

/// Renders the PULSE SealSkin Application Spotlight launcher (`HubTab::SealSkinApps`).
fn draw_apps_stage(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, area: [f32; 4]) {
    let state = ctx.state;
    let metrics = ctx.metrics;
    let colors = &ctx.colors;
    let btn_h = if metrics.touch { TOUCH_MIN_PX } else { 38.0 };

    let Some(ws) = state.hub.sealskin.as_ref() else {
        draw_stage_panel(
            canvas,
            ctx,
            area,
            STAGE_PANEL_RADIUS,
            colors.card_top,
            colors.card_bot,
            colors.card_border,
            1.0,
            true,
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        let bg_opaque = colors.card_opaque();
        let (ifg, ibg, iborder) = tinted_badge_colors(colors.magenta(), bg_opaque, &colors.palette);
        canvas.rounded_rect([area[0] + pad_x, area[1] + 16.0, 32.0, 32.0], 9.0, ibg);
        canvas.outline(
            [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0],
            9.0,
            1.0,
            iborder,
        );
        canvas.icon(
            [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0],
            17.0,
            icons::ui::GRID,
            ifg,
        );

        let title_x = area[0] + pad_x + 42.0;
        let title_w = (inner_w - 42.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [title_x, area[1] + 20.0, title_w, 24.0],
            15.5,
            Face::Bold,
            safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text_face(Face::Bold, "No SealSkin Workspace Linked", title_w, 15.5),
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 56.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text(
                "Open Pair to link an Application Key or Key-File E2EE v2 credential.",
                inner_w,
                13.0,
            ),
        );
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: "hub:tab:3",
                role: ElementRole::Button,
                label: "Open Pair",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 86.0, 160.0, btn_h],
                focused: ctx.focused_id == Some("hub:tab:3"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    };

    let mut grid_y = area[1];

    // 1. Recessed PULSE Search / Quick-Launch URL Stage Bar.
    let search_h = if metrics.touch { TOUCH_MIN_PX } else { 36.0 };
    if area[3] >= search_h + 90.0 {
        let query = state.hub.search_query.as_str();
        let has_query = !query.is_empty();
        let is_url_query = looks_like_url(query);
        let clear_w = if has_query {
            if metrics.touch { TOUCH_MIN_PX } else { 36.0 }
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
        // Align search slot to column 0 width on multi-column grids for clean 4-way D-pad nav.
        let search_slot_w = if preview_cols >= 2 {
            let col0_w = (area[2] - grid_gap * ((preview_cols - 1) as f32)) / (preview_cols as f32);
            (col0_w - 4.0).clamp(200.0, 440.0).min(area[2])
        } else {
            area[2]
        };
        let input_w = (search_slot_w - clear_w - search_gap).max(80.0);
        let input_rect = [area[0], grid_y, input_w, search_h];
        let search_focused = ctx.focused_id == Some("hub:search");
        let input_bg = colors.recess_fill.blend_over(colors.palette.bg_canvas);
        let input_ink = safe_ink(colors.palette.text_primary, input_bg, &colors.palette);

        if ctx.is_gpu && search_focused {
            canvas.focus_glow(
                input_rect,
                STAGE_PILL_RADIUS,
                9.0,
                colors.cyan().with_alpha(150),
            );
        }
        draw_stage_panel(
            canvas,
            ctx,
            input_rect,
            STAGE_PILL_RADIUS,
            colors.control_fill.lerp(colors.recess_fill, 0.55),
            colors.recess_fill,
            if search_focused {
                colors.cyan()
            } else if is_url_query {
                colors.emerald()
            } else {
                colors.card_border
            },
            if search_focused { 2.0 } else { 1.0 },
            false,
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
                colors.emerald()
            } else if search_focused {
                colors.cyan()
            } else {
                colors.pink_hi
            },
        );

        let url_pill_w = if is_url_query && input_w >= 240.0 {
            badge_pill_width(canvas, "URL", 20.0)
        } else {
            0.0
        };
        if url_pill_w > 0.0 {
            let (fg, bbg, border) =
                tinted_badge_colors(colors.emerald(), input_bg, &colors.palette);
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
            "Search apps or paste a URL..."
        };
        let display_col = if has_query {
            input_ink
        } else {
            safe_ink(colors.palette.text_muted, input_bg, &colors.palette)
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
            draw_pulse_button(
                canvas,
                ctx,
                PulseButtonSpec {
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

        // Right-aligned SealSkin workspace status & auth badge on wide toolbars.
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
                tinted_badge_colors(colors.cyan(), colors.palette.bg_canvas, &colors.palette);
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
                    colors.palette.text_muted,
                    TextAlign::Right,
                    &fitted_ws,
                );
            }
        }

        grid_y += search_h + 10.0;
    }

    // 2. Live Launch Progress Stage Banner when a container is starting.
    if let Some(launch) = ws.active_launch.as_ref()
        && area[1] + area[3] - grid_y >= 142.0
    {
        let banner_h = 52.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        if ctx.is_gpu {
            canvas.focus_glow(banner, 12.0, 10.0, colors.magenta().with_alpha(92));
        }
        draw_stage_panel(
            canvas,
            ctx,
            banner,
            12.0,
            colors.card_top,
            colors.card_bot,
            colors.magenta(),
            1.5,
            true,
        );
        canvas.icon(
            [area[0] + 12.0, grid_y + 9.0, 16.0, 16.0],
            14.0,
            icons::ui::PLAY,
            colors.pink_hi,
        );
        let pct_str = format!("{}%", launch.pct.min(100));
        let pct_w = 46.0_f32;
        let label = format!("Launching {}: {}", launch.app_name, launch.stage);
        let label_w = (area[2] - 42.0 - pct_w).max(0.0);
        let bg_opaque = colors.card_opaque();
        let _ = canvas.text_clipped_face(
            [area[0] + 34.0, grid_y + 7.0, label_w, 18.0],
            12.0,
            Face::Bold,
            safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text_face(Face::Bold, &label, label_w, 12.0),
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 12.0 - pct_w, grid_y + 7.0, pct_w, 18.0],
            12.0,
            Face::MonoBold,
            safe_ink(colors.cyan(), bg_opaque, &colors.palette),
            TextAlign::Right,
            &pct_str,
        );
        let track = [
            area[0] + 12.0,
            grid_y + 33.0,
            (area[2] - 24.0).max(10.0),
            8.0,
        ];
        draw_launch_progress_bar(canvas, &colors.palette, track, launch.pct);
        grid_y += banner_h + 10.0;
    }

    let (filtered_apps, url_filtered) = filter_sealskin_apps(&ws.apps, &state.hub.search_query);

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 146.0 {
        let auth_tag = match ws.auth_kind {
            SealSkinAuthKind::ApplicationKey => "APP KEY",
            SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
        };
        let header_title = if url_filtered {
            "URL SPOTLIGHT APPS"
        } else {
            "SPOTLIGHT APPLICATION STAGE"
        };
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, grid_y, (area[2] - 4.0).max(0.0), 18.0],
            header_title,
            Some((auth_tag, colors.cyan())),
            colors.palette.text_muted,
        );
        grid_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    if filtered_apps.is_empty() {
        let empty_rect = [area[0], grid_y, area[2], avail_h.clamp(60.0, 124.0)];
        draw_stage_panel(
            canvas,
            ctx,
            empty_rect,
            STAGE_PANEL_RADIUS,
            colors.card_top,
            colors.card_bot,
            colors.card_border,
            1.0,
            false,
        );
        let msg = if state.hub.search_query.trim().is_empty() {
            "No applications published in this SealSkin catalog yet."
        } else {
            "No applications match your current filter."
        };
        let text_w = (empty_rect[2] - 32.0).max(20.0);
        let _ = canvas.text_clipped_face(
            [empty_rect[0] + 16.0, empty_rect[1] + 18.0, text_w, 22.0],
            13.0,
            Face::Regular,
            safe_ink(
                colors.palette.text_secondary,
                colors.card_opaque(),
                &colors.palette,
            ),
            TextAlign::Left,
            &fit_text(msg, text_w, 13.0),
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
    let card_h = if avail_h < 190.0 { 92.0 } else { 118.0 };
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
        draw_app_spotlight_tile(
            canvas,
            ctx,
            ws.active_launch.as_ref(),
            app,
            [x, y, col_w, card_h],
        );
    }
}

/// Renders one PULSE spotlight application tile with elevated logo artwork, bouncy GPU hover lift,
/// neon focus rim, capability badges, and an energetic gradient `[Launch]` action pill.
fn draw_app_spotlight_tile(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    active_launch: Option<&crate::state::LaunchProgress>,
    app: &SealSkinAppCard,
    hit_rect: [f32; 4],
) {
    let colors = &ctx.colors;
    let action_id = format!("hub:launch:{}", app.id);
    let is_focused = ctx.focused_id == Some(action_id.as_str());
    let lift = ctx.card_lift(&action_id);
    let paint_rect = [
        hit_rect[0],
        hit_rect[1] - lift * 3.0,
        hit_rect[2],
        hit_rect[3],
    ];
    let card_launch = active_launch.filter(|l| l.app_name.eq_ignore_ascii_case(&app.name));

    let fill_top = if is_focused {
        colors
            .magenta()
            .with_alpha(if colors.dark { 44 } else { 26 })
            .blend_over(colors.card_top)
    } else if lift > 0.05 {
        colors
            .violet
            .with_alpha(if colors.dark {
                (34.0 * lift).round() as u8
            } else {
                (18.0 * lift).round() as u8
            })
            .blend_over(colors.card_top)
    } else {
        colors.card_top
    };
    let fill_bot = if is_focused {
        colors
            .violet
            .with_alpha(if colors.dark { 36 } else { 20 })
            .blend_over(colors.card_bot)
    } else {
        colors.card_bot
    };
    let bg_opaque = fill_top
        .lerp(fill_bot, 0.5)
        .blend_over(colors.palette.bg_canvas);
    let ink = safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette);

    if ctx.is_gpu && (is_focused || lift > 0.04) {
        let glow_col = if is_focused {
            colors.cyan()
        } else {
            colors.magenta()
        };
        let glow_a = if is_focused {
            196
        } else {
            (132.0 * lift).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(
            paint_rect,
            STAGE_PANEL_RADIUS,
            12.0 + lift * 5.0,
            glow_col.with_alpha(glow_a),
        );
    }

    let border_col = if is_focused {
        colors.cyan()
    } else if card_launch.is_some() {
        colors.magenta()
    } else if lift > 0.25 {
        ui_kit::lerp_color(colors.magenta(), colors.cyan(), 0.45)
    } else {
        colors.card_border
    };
    draw_stage_panel(
        canvas,
        ctx,
        paint_rect,
        STAGE_PANEL_RADIUS,
        fill_top,
        fill_bot,
        border_col,
        if is_focused { 2.0 } else { 1.0 },
        true,
    );

    // Subtle GPU corner spotlight bloom inside the elevated app tile.
    if ctx.is_gpu && (is_focused || lift > 0.1 || app.running_count > 0) {
        let spot_col = if app.running_count > 0 {
            colors.emerald()
        } else {
            colors.magenta()
        };
        let spot_a = if is_focused {
            46
        } else if lift > 0.1 {
            (38.0 * lift).round() as u8
        } else {
            24
        };
        canvas.radial_glow(
            [paint_rect[0] + 34.0, paint_rect[1] + 30.0],
            paint_rect[3] * 0.72,
            spot_col.with_alpha(spot_a),
        );
    }

    canvas.tag_element(
        &action_id,
        ElementRole::Card,
        &app.name,
        hit_rect,
        is_focused,
        true,
        Some(ink),
        Some(bg_opaque),
    );

    let pad_x = 14.0_f32;
    let top_y = paint_rect[1] + 12.0;
    let logo_sz = if paint_rect[3] >= 106.0 { 42.0 } else { 32.0 };
    let logo_rect = [paint_rect[0] + pad_x, top_y, logo_sz, logo_sz];

    if ctx.is_gpu && (is_focused || lift > 0.15) {
        canvas.focus_glow(
            logo_rect,
            10.0,
            6.0,
            colors
                .magenta()
                .with_alpha(if is_focused { 96 } else { 64 }),
        );
    }
    draw_app_logo_or_badge(
        canvas,
        ctx.state,
        &colors.palette,
        UiShellId::Pulse,
        bg_opaque,
        app,
        logo_rect,
    );

    // Top-right LIVE badge when instances are already active.
    let badge_h = 20.0_f32;
    let mut right_cursor = paint_rect[0] + paint_rect[2] - pad_x;
    if app.running_count > 0 && paint_rect[2] >= 210.0 {
        let live_lbl = format!("{} LIVE", app.running_count);
        let bw = badge_pill_width(canvas, &live_lbl, badge_h);
        right_cursor -= bw;
        let (bfg, bbg, bborder) = tinted_badge_colors(colors.emerald(), bg_opaque, &colors.palette);
        ui_kit::badge_pill(
            canvas,
            [right_cursor, top_y + 1.0, bw, badge_h],
            &live_lbl,
            bfg,
            bbg,
            bborder,
        );
        right_cursor -= 6.0;
    }

    // Bold title and category subtitle beside the elevated logo pedestal.
    let title_x = paint_rect[0] + pad_x + logo_sz + 12.0;
    let title_w = (right_cursor - title_x).max(24.0);
    let _ = canvas.text_clipped_face(
        [title_x, top_y + 1.0, title_w, 20.0],
        15.0,
        Face::Bold,
        ink,
        TextAlign::Left,
        &fit_text_face(Face::Bold, &app.name, title_w, 15.0),
    );
    let cat_w = (paint_rect[0] + paint_rect[2] - pad_x - title_x).max(24.0);
    let _ = canvas.text_clipped_face(
        [title_x, top_y + 23.0, cat_w, 16.0],
        11.5,
        Face::Regular,
        safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text(&app.category, cat_w, 11.5),
    );

    // Bottom row: inline launch progress bar OR capability chips + energetic gradient [Launch] pill.
    if let Some(launch) = card_launch {
        let prog_y = paint_rect[1] + paint_rect[3] - 18.0;
        let track = [
            paint_rect[0] + pad_x,
            prog_y,
            (paint_rect[2] - pad_x * 2.0).max(20.0),
            7.0,
        ];
        draw_launch_progress_bar(canvas, &colors.palette, track, launch.pct);
    } else {
        let foot_h = 24.0_f32;
        let foot_y = paint_rect[1] + paint_rect[3] - foot_h - 10.0;
        let launch_pill_w = if paint_rect[2] >= 220.0 { 86.0 } else { 68.0 };
        let launch_rect = [
            paint_rect[0] + paint_rect[2] - pad_x - launch_pill_w,
            foot_y,
            launch_pill_w,
            foot_h,
        ];

        let mut chip_x = paint_rect[0] + pad_x;
        let chip_limit = launch_rect[0] - 8.0;
        let chip_h = 18.0_f32;
        let chip_y = foot_y + (foot_h - chip_h) * 0.5;
        let mut chips: Vec<(&str, Color)> = Vec::with_capacity(2);
        if app.nvidia_support || app.dri3_support {
            chips.push(("GPU", colors.emerald()));
        }
        if app.url_support {
            chips.push(("URL", colors.cyan()));
        }
        for (label, tint) in chips {
            let cw = badge_pill_width(canvas, label, chip_h);
            if chip_x + cw > chip_limit {
                break;
            }
            let (fg, cbg, border) = tinted_badge_colors(tint, bg_opaque, &colors.palette);
            ui_kit::badge_pill(canvas, [chip_x, chip_y, cw, chip_h], label, fg, cbg, border);
            chip_x += cw + 5.0;
        }

        draw_visual_cta_pill(
            canvas,
            ctx,
            launch_rect,
            "Launch",
            icons::ui::PLAY,
            is_focused || lift > 0.25,
        );
    }
}

/// Renders the PULSE Running Sessions stage (`HubTab::RunningSessions`) featuring a bold
/// hero-banner active session spotlight with a large 16:9 live preview, pulsing neon focus halo,
/// gradient `[Resume]` CTA, and `[Stop]` pill.
fn draw_sessions_stage(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, area: [f32; 4]) {
    let state = ctx.state;
    let colors = &ctx.colors;
    let btn_h = ctx.btn_h();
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

    // Empty running sessions list: show active background stream hero when connected, or clean empty card.
    if running.is_empty() {
        if connected {
            draw_connected_background_hero(canvas, ctx, area, btn_h);
        } else {
            draw_stage_panel(
                canvas,
                ctx,
                area,
                STAGE_PANEL_RADIUS,
                colors.card_top,
                colors.card_bot,
                colors.card_border,
                1.0,
                true,
            );
            let pad_x = 18.0_f32;
            let inner_w = (area[2] - pad_x * 2.0).max(0.0);
            let bg_opaque = colors.card_opaque();
            canvas.icon(
                [area[0] + pad_x, area[1] + 18.0, 20.0, 20.0],
                18.0,
                icons::ui::MONITOR,
                colors.palette.text_muted,
            );
            let _ = canvas.text_clipped_face(
                [
                    area[0] + pad_x + 28.0,
                    area[1] + 17.0,
                    (inner_w - 28.0).max(0.0),
                    22.0,
                ],
                14.0,
                Face::Bold,
                safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
                TextAlign::Left,
                &fit_text_face(
                    Face::Bold,
                    "No Active SealSkin Sessions Running",
                    (inner_w - 28.0).max(0.0),
                    14.0,
                ),
            );
            let _ = canvas.text_clipped_face(
                [area[0] + pad_x, area[1] + 46.0, inner_w, 20.0],
                12.5,
                Face::Regular,
                safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
                TextAlign::Left,
                &fit_text(
                    "Launch an application from the Apps spotlight to stream live on PULSE.",
                    inner_w,
                    12.5,
                ),
            );
        }
        return;
    }

    let mut cursor_y = area[1];

    // On short landscape viewports (for example Mobile Landscape 844x390), render crisp compact
    // horizontal 16:9 spotlight rows so every touch target stays >= 48px with zero clipping.
    if area[3] < 236.0 {
        let gap = 10.0_f32;
        let row_h = if running.len() == 1 {
            area[3].min(148.0).max(btn_h + 18.0)
        } else {
            (btn_h + 24.0).min(area[3].max(btn_h + 4.0))
        };
        let max_rows = ((area[3] + gap) / (row_h + gap)).floor().max(1.0) as usize;
        for (idx, sess) in running.iter().take(max_rows).enumerate() {
            let y = cursor_y + (idx as f32) * (row_h + gap);
            if y + row_h > area[1] + area[3] + 0.5 {
                break;
            }
            draw_compact_session_row(canvas, ctx, sess, [area[0], y, area[2], row_h], btn_h);
        }
        return;
    }

    // Roomy viewports: Stage Kicker + Hero-Banner Active Session Spotlight for `running[0]`.
    if area[3] >= 260.0 {
        let count_tag = format!("{} LIVE", running.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 2.0, cursor_y, (area[2] - 4.0).max(0.0), 18.0],
            "ACTIVE SESSION SPOTLIGHT",
            Some((&count_tag, colors.emerald())),
            colors.palette.text_muted,
        );
        cursor_y += 22.0;
    }

    let avail_h = (area[1] + area[3] - cursor_y).max(160.0);
    let has_more = running.len() > 1;
    let hero_h = if area[2] >= 640.0 {
        let ideal = if has_more { 232.0 } else { 286.0 };
        avail_h.min(ideal).max(186.0)
    } else {
        let ideal = if has_more { 268.0 } else { 318.0 };
        avail_h.min(ideal).max(210.0)
    };
    let hero_rect = [area[0], cursor_y, area[2], hero_h];
    draw_hero_session_spotlight(canvas, ctx, &running[0], connected, hero_rect, btn_h);
    cursor_y += hero_h + 12.0;

    // Additional running sessions below the hero spotlight when multiple sessions are live.
    if running.len() > 1 {
        let rem_h = (area[1] + area[3] - cursor_y).max(0.0);
        let gap = 12.0_f32;
        if rem_h >= 196.0 {
            let cols: usize = if area[2] >= 1040.0 {
                3
            } else if area[2] >= 580.0 {
                2
            } else {
                1
            };
            let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
            let foot_h = btn_h + 18.0;
            let preview_h = ((col_w - 16.0) * 9.0 / 16.0).clamp(84.0, 152.0);
            let card_h = (preview_h + foot_h + 12.0).min(rem_h);
            let adj_preview_h = (card_h - foot_h - 12.0).max(72.0);
            let max_rows = ((rem_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
            let max_cards = max_rows.saturating_mul(cols);
            for (idx, sess) in running[1..].iter().take(max_cards).enumerate() {
                let col = idx % cols;
                let row = idx / cols;
                let x = area[0] + (col as f32) * (col_w + gap);
                let y = cursor_y + (row as f32) * (card_h + gap);
                if y + card_h > area[1] + area[3] + 0.5 {
                    break;
                }
                draw_secondary_session_card(
                    canvas,
                    ctx,
                    sess,
                    [x, y, col_w, card_h],
                    adj_preview_h,
                    btn_h,
                );
            }
        } else if rem_h >= btn_h + 18.0 {
            let row_h = (btn_h + 20.0).min(rem_h);
            let max_rows = ((rem_h + gap) / (row_h + gap)).floor().max(1.0) as usize;
            for (idx, sess) in running[1..].iter().take(max_rows).enumerate() {
                let y = cursor_y + (idx as f32) * (row_h + gap);
                if y + row_h > area[1] + area[3] + 0.5 {
                    break;
                }
                draw_compact_session_row(canvas, ctx, sess, [area[0], y, area[2], row_h], btn_h);
            }
        }
    }
}

/// Renders the active background stream hero banner when a stream is connected with no listed
/// SealSkin session cards.
fn draw_connected_background_hero(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    area: [f32; 4],
    btn_h: f32,
) {
    let colors = &ctx.colors;
    let hero_h = area[3].clamp(btn_h + 44.0, 140.0);
    let rect = [area[0], area[1], area[2], hero_h];
    let focused = ctx.focused_id == Some("hub:resume_session");

    if ctx.is_gpu {
        let pulse = 0.78 + 0.22 * (ctx.state.motion.pulse_secs * 2.4).sin();
        let halo_a = (124.0 * pulse).round().clamp(0.0, 255.0) as u8;
        canvas.focus_glow(
            rect,
            STAGE_PANEL_RADIUS,
            14.0,
            colors.emerald().with_alpha(halo_a),
        );
    }

    draw_stage_panel(
        canvas,
        ctx,
        rect,
        STAGE_PANEL_RADIUS,
        colors.card_top,
        colors.card_bot,
        if focused {
            colors.cyan()
        } else {
            colors.emerald()
        },
        1.5,
        true,
    );

    let pad = 16.0_f32;
    let resume_w = if ctx.metrics.is_compact() {
        126.0
    } else {
        164.0
    };
    let resume_x = rect[0] + rect[2] - pad - resume_w;
    let resume_y = rect[1] + (hero_h - btn_h) * 0.5;
    draw_pulse_button(
        canvas,
        ctx,
        PulseButtonSpec {
            id: "hub:resume_session",
            role: ElementRole::Button,
            label: if ctx.metrics.is_compact() {
                "Resume"
            } else {
                "Resume Session"
            },
            icon: Some(icons::ui::PLAY),
            rect: [resume_x, resume_y, resume_w, btn_h],
            focused,
            active: false,
            primary: true,
            danger: false,
        },
    );

    draw_live_led_dot(
        canvas,
        [rect[0] + pad + 6.0, rect[1] + hero_h * 0.5],
        colors.emerald(),
        ctx.state,
    );
    let text_x = rect[0] + pad + 22.0;
    let text_w = (resume_x - text_x - 12.0).max(40.0);
    let bg_opaque = colors.card_opaque();
    let _ = canvas.text_clipped_face(
        [text_x, rect[1] + hero_h * 0.5 - 20.0, text_w, 20.0],
        15.0,
        Face::Bold,
        safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text_face(
            Face::Bold,
            "Active Session Live in Background",
            text_w,
            15.0,
        ),
    );
    let _ = canvas.text_clipped_face(
        [text_x, rect[1] + hero_h * 0.5 + 3.0, text_w, 18.0],
        12.0,
        Face::Regular,
        safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text(
            "Your live Selkies stream stays connected while browsing the PULSE stage.",
            text_w,
            12.0,
        ),
    );
}

/// Renders the bold PULSE Hero-Banner Active Session Spotlight with a large 16:9 live preview,
/// pulsing neon focus halo, vibrant gradient `[Resume]` CTA, and `[Stop]` pill.
fn draw_hero_session_spotlight(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    sess: &RunningSessionCard,
    connected: bool,
    rect: [f32; 4],
    btn_h: f32,
) {
    let colors = &ctx.colors;
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let attach_focused = ctx.focused_id == Some(attach_id.as_str());
    let stop_focused = ctx.focused_id == Some(stop_id.as_str());
    let hero_focused = attach_focused || stop_focused;
    let lift = ctx.card_lift(&attach_id).max(ctx.card_lift(&stop_id));

    if ctx.is_gpu {
        let pulse = 0.76 + 0.24 * (ctx.state.motion.pulse_secs * 2.2).sin();
        let halo_col = if hero_focused {
            colors.cyan()
        } else {
            colors.magenta()
        };
        let halo_a = if hero_focused {
            (184.0 * pulse).round().clamp(0.0, 255.0) as u8
        } else {
            ((96.0 + 48.0 * lift) * pulse).round().clamp(0.0, 255.0) as u8
        };
        canvas.focus_glow(
            rect,
            STAGE_PANEL_RADIUS,
            16.0 + lift * 4.0,
            halo_col.with_alpha(halo_a),
        );
    }

    let hero_top = colors
        .magenta()
        .with_alpha(if colors.dark { 28 } else { 14 })
        .blend_over(colors.card_top);
    let hero_bot = colors
        .violet
        .with_alpha(if colors.dark { 22 } else { 12 })
        .blend_over(colors.card_bot);
    let bg_opaque = hero_top
        .lerp(hero_bot, 0.5)
        .blend_over(colors.palette.bg_canvas);

    draw_stage_panel(
        canvas,
        ctx,
        rect,
        STAGE_PANEL_RADIUS,
        hero_top,
        hero_bot,
        if hero_focused {
            colors.cyan()
        } else {
            colors.magenta().with_alpha(154)
        },
        if hero_focused { 2.0 } else { 1.5 },
        true,
    );

    let pad = 12.0_f32;
    let wide_split = rect[2] >= 640.0;

    if wide_split {
        // Cinematic 16:9 live preview stage on the left, bold info + CTA deck on the right.
        let inner_h = (rect[3] - pad * 2.0).max(96.0);
        let max_prev_w = (rect[2] * 0.54).min(inner_h * 16.0 / 9.0);
        let prev_w = max_prev_w.clamp(192.0, (rect[2] - 248.0).max(192.0));
        let prev_h = (prev_w * 9.0 / 16.0).min(inner_h);
        let prev_y = rect[1] + (rect[3] - prev_h) * 0.5;
        let preview_rect = [rect[0] + pad, prev_y, prev_w, prev_h];

        draw_session_preview_viewport(canvas, ctx, sess, preview_rect, false);

        let info_x = preview_rect[0] + preview_rect[2] + 18.0;
        let info_w = (rect[0] + rect[2] - pad - info_x).max(120.0);
        let info_top = rect[1] + pad + 4.0;

        // Live badge + background status pill.
        let is_starting = sess.status.eq_ignore_ascii_case("starting");
        let status_lbl = if is_starting {
            "STARTING"
        } else if connected {
            "LIVE IN BACKGROUND"
        } else {
            "LIVE SESSION"
        };
        let status_tint = if is_starting {
            colors.palette.warning
        } else {
            colors.emerald()
        };
        let badge_w = badge_pill_width(canvas, status_lbl, 22.0).min(info_w);
        let (bfg, bbg, bborder) = tinted_badge_colors(status_tint, bg_opaque, &colors.palette);
        ui_kit::badge_pill(
            canvas,
            [info_x, info_top, badge_w, 22.0],
            status_lbl,
            bfg,
            bbg,
            bborder,
        );

        let title_y = info_top + 32.0;
        let _ = canvas.text_clipped_face(
            [info_x, title_y, info_w, 28.0],
            20.0,
            Face::Bold,
            safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text_face(Face::Bold, &sess.app_name, info_w, 20.0),
        );

        let id_y = title_y + 30.0;
        let _ = canvas.text_clipped_face(
            [info_x, id_y, info_w, 18.0],
            12.0,
            Face::Mono,
            safe_ink(colors.cyan(), bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text_face(Face::Mono, &sess.session_id, info_w, 12.0),
        );

        let btn_y = rect[1] + rect[3] - pad - btn_h;
        if btn_y >= id_y + 36.0 {
            let _ = canvas.text_clipped_face(
                [info_x, id_y + 24.0, info_w, 18.0],
                12.0,
                Face::Regular,
                safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
                TextAlign::Left,
                &fit_text(
                    "Instant resume with full audio, input, and low-latency stream.",
                    info_w,
                    12.0,
                ),
            );
        }

        // Action deck: vibrant gradient [Resume] CTA + crimson [Stop] pill.
        let btn_gap = 10.0_f32;
        let stop_w = (if ctx.metrics.touch {
            104.0_f32
        } else {
            96.0_f32
        })
        .min(info_w * 0.42);
        let stop_x = info_x + info_w - stop_w;
        if sess.can_reattach {
            let resume_w = (info_w - stop_w - btn_gap).max(76.0);
            draw_pulse_button(
                canvas,
                ctx,
                PulseButtonSpec {
                    id: &attach_id,
                    role: ElementRole::Button,
                    label: "Resume",
                    icon: Some(icons::ui::PLAY),
                    rect: [info_x, btn_y, resume_w, btn_h],
                    focused: attach_focused,
                    active: false,
                    primary: true,
                    danger: false,
                },
            );
        }
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: &stop_id,
                role: ElementRole::Button,
                label: "Stop",
                icon: Some(icons::ui::STOP),
                rect: [stop_x, btn_y, stop_w, btn_h],
                focused: stop_focused,
                active: false,
                primary: false,
                danger: true,
            },
        );
    } else {
        // Vertical portrait hero spotlight: 16:9 preview + overlaid scrim + full-width action row.
        let inner_w = (rect[2] - pad * 2.0).max(80.0);
        let foot_space = btn_h + 12.0;
        let preview_h = (rect[3] - pad * 2.0 - foot_space).max(96.0);
        let preview_rect = [rect[0] + pad, rect[1] + pad, inner_w, preview_h];
        draw_session_preview_viewport(canvas, ctx, sess, preview_rect, true);

        let foot_y = preview_rect[1] + preview_rect[3] + 10.0;
        let btn_gap = 8.0_f32;
        let stop_w = (if ctx.metrics.touch {
            96.0_f32
        } else {
            86.0_f32
        })
        .min(inner_w * 0.40);
        let stop_x = rect[0] + rect[2] - pad - stop_w;
        if sess.can_reattach {
            let resume_w = (inner_w - stop_w - btn_gap).max(72.0);
            draw_pulse_button(
                canvas,
                ctx,
                PulseButtonSpec {
                    id: &attach_id,
                    role: ElementRole::Button,
                    label: "Resume",
                    icon: Some(icons::ui::PLAY),
                    rect: [rect[0] + pad, foot_y, resume_w, btn_h],
                    focused: attach_focused,
                    active: false,
                    primary: true,
                    danger: false,
                },
            );
        }
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: &stop_id,
                role: ElementRole::Button,
                label: "Stop",
                icon: Some(icons::ui::STOP),
                rect: [stop_x, foot_y, stop_w, btn_h],
                focused: stop_focused,
                active: false,
                primary: false,
                danger: true,
            },
        );
    }
}

/// Renders a secondary 16:9 live desktop preview card for additional running SealSkin sessions.
fn draw_secondary_session_card(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    sess: &RunningSessionCard,
    rect: [f32; 4],
    preview_h: f32,
    btn_h: f32,
) {
    let colors = &ctx.colors;
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let attach_focused = ctx.focused_id == Some(attach_id.as_str());
    let stop_focused = ctx.focused_id == Some(stop_id.as_str());
    let focused = attach_focused || stop_focused;
    let lift = ctx.card_lift(&attach_id).max(ctx.card_lift(&stop_id));

    if ctx.is_gpu && (focused || lift > 0.05) {
        canvas.focus_glow(
            rect,
            STAGE_PANEL_RADIUS,
            11.0 + lift * 4.0,
            if focused {
                colors.cyan().with_alpha(164)
            } else {
                colors.emerald().with_alpha((110.0 * lift).round() as u8)
            },
        );
    }

    draw_stage_panel(
        canvas,
        ctx,
        rect,
        STAGE_PANEL_RADIUS,
        colors.card_top,
        colors.card_bot,
        if focused {
            colors.cyan()
        } else {
            colors.card_border
        },
        if focused { 1.5 } else { 1.0 },
        true,
    );

    let pad = 8.0_f32;
    let preview_rect = [
        rect[0] + pad,
        rect[1] + pad,
        (rect[2] - pad * 2.0).max(40.0),
        preview_h,
    ];
    draw_session_preview_viewport(canvas, ctx, sess, preview_rect, true);

    let foot_y = preview_rect[1] + preview_rect[3] + 8.0;
    let inner_w = (rect[2] - pad * 2.0).max(80.0);
    let btn_gap = 8.0_f32;
    let stop_w = (if ctx.metrics.touch {
        88.0_f32
    } else {
        82.0_f32
    })
    .min(inner_w * 0.42);
    let stop_x = rect[0] + rect[2] - pad - stop_w;
    if sess.can_reattach {
        let resume_w = (inner_w - stop_w - btn_gap).max(48.0);
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [rect[0] + pad, foot_y, resume_w, btn_h],
                focused: attach_focused,
                active: false,
                primary: true,
                danger: false,
            },
        );
    }
    draw_pulse_button(
        canvas,
        ctx,
        PulseButtonSpec {
            id: &stop_id,
            role: ElementRole::Button,
            label: "Stop",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, foot_y, stop_w, btn_h],
            focused: stop_focused,
            active: false,
            primary: false,
            danger: true,
        },
    );
}

/// Renders the crisp 16:9 live desktop preview surface (uploaded RGBA8 frame, app logo fallback,
/// pulsing LIVE badge, and optional bottom gradient scrim with title + session ID).
fn draw_session_preview_viewport(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    sess: &RunningSessionCard,
    preview_rect: [f32; 4],
    overlay_labels: bool,
) {
    let colors = &ctx.colors;
    let preview_r = 10.0_f32;
    let stage_bg = Color::hex(0x090c15);
    canvas.rounded_rect(preview_rect, preview_r, stage_bg);

    if let Some((tex_id, img)) = ctx.state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            preview_rect,
            tex_id,
            preview_r,
            0.0,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else if let Some((logo_tex, logo_img)) = ctx.state.hub_app_logo(&sess.app_id) {
        let logo_sz = (preview_rect[3] * 0.44).clamp(32.0, 64.0);
        let lr = [
            preview_rect[0] + (preview_rect[2] - logo_sz) * 0.5,
            preview_rect[1] + (preview_rect[3] - logo_sz) * if overlay_labels { 0.38 } else { 0.5 },
            logo_sz,
            logo_sz,
        ];
        canvas.image_rgba(
            lr,
            logo_tex,
            10.0,
            0.0,
            Color::WHITE,
            Some((logo_img.width, logo_img.height, logo_img.rgba.as_slice())),
            false,
        );
    } else {
        let icon_sz = (preview_rect[3] * 0.36).clamp(24.0, 44.0);
        canvas.icon(
            [
                preview_rect[0],
                preview_rect[1],
                preview_rect[2],
                preview_rect[3] * if overlay_labels { 0.72 } else { 1.0 },
            ],
            icon_sz,
            icons::ui::MONITOR,
            Color::rgba(226, 232, 248, 108),
        );
    }

    if overlay_labels {
        let scrim_h = (preview_rect[3] * 0.48).clamp(38.0, 62.0);
        let scrim_rect = [
            preview_rect[0],
            preview_rect[1] + preview_rect[3] - scrim_h,
            preview_rect[2],
            scrim_h,
        ];
        canvas.grad_v(
            scrim_rect,
            preview_r.min(8.0),
            Color::rgba(8, 10, 18, 16),
            Color::rgba(8, 10, 18, 228),
        );
        let name_w = (preview_rect[2] - 16.0).max(24.0);
        let _ = canvas.text_clipped_face(
            [
                preview_rect[0] + 8.0,
                preview_rect[1] + preview_rect[3] - 35.0,
                name_w,
                18.0,
            ],
            14.0,
            Face::Bold,
            Color::WHITE,
            TextAlign::Left,
            &fit_text_face(Face::Bold, &sess.app_name, name_w, 14.0),
        );
        let _ = canvas.text_clipped_face(
            [
                preview_rect[0] + 8.0,
                preview_rect[1] + preview_rect[3] - 17.0,
                name_w,
                14.0,
            ],
            10.5,
            Face::Mono,
            Color::rgba(216, 226, 242, 234),
            TextAlign::Left,
            &fit_text_face(Face::Mono, &sess.session_id, name_w, 10.5),
        );
    }

    // Top-left pulsing emerald LIVE indicator pill inside the preview frame.
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let led_col = if is_starting {
        colors.palette.warning
    } else {
        Color::hex(0x22e58b)
    };
    let live_lbl = if is_starting { "STARTING" } else { "LIVE" };
    let pill_w = badge_pill_width(canvas, live_lbl, 20.0) + 12.0;
    let pill_rect = [preview_rect[0] + 8.0, preview_rect[1] + 8.0, pill_w, 20.0];
    canvas.rounded_rect(pill_rect, 10.0, Color::rgba(10, 14, 24, 224));
    canvas.outline(pill_rect, 10.0, 1.0, led_col.with_alpha(156));
    draw_live_led_dot(
        canvas,
        [pill_rect[0] + 10.0, pill_rect[1] + 10.0],
        led_col,
        ctx.state,
    );
    let _ = canvas.text_clipped_face(
        [pill_rect[0] + 18.0, pill_rect[1] + 2.0, pill_w - 22.0, 16.0],
        10.0,
        Face::MonoBold,
        Color::WHITE,
        TextAlign::Left,
        live_lbl,
    );

    canvas.outline(
        preview_rect,
        preview_r,
        1.0,
        colors
            .magenta()
            .with_alpha(if colors.dark { 108 } else { 88 }),
    );
}

/// Renders a sleek horizontal 16:9 spotlight session row for short landscape viewports.
fn draw_compact_session_row(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    sess: &RunningSessionCard,
    row_rect: [f32; 4],
    btn_h: f32,
) {
    let colors = &ctx.colors;
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let attach_focused = ctx.focused_id == Some(attach_id.as_str());
    let stop_focused = ctx.focused_id == Some(stop_id.as_str());
    let focused = attach_focused || stop_focused;

    if ctx.is_gpu && focused {
        canvas.focus_glow(
            row_rect,
            STAGE_PANEL_RADIUS,
            12.0,
            colors.cyan().with_alpha(152),
        );
    }

    draw_stage_panel(
        canvas,
        ctx,
        row_rect,
        STAGE_PANEL_RADIUS,
        colors.card_top,
        colors.card_bot,
        if focused {
            colors.cyan()
        } else {
            colors.emerald().with_alpha(140)
        },
        if focused { 1.5 } else { 1.0 },
        true,
    );

    let stop_w = if ctx.metrics.is_compact() { 76.0 } else { 88.0 };
    let attach_w = if ctx.metrics.is_compact() {
        88.0
    } else {
        108.0
    };
    let btn_y = row_rect[1] + (row_rect[3] - btn_h) * 0.5;
    let stop_x = row_rect[0] + row_rect[2] - 12.0 - stop_w;
    let mut text_right = stop_x - 10.0;

    if sess.can_reattach {
        let attach_x = stop_x - 8.0 - attach_w;
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [attach_x, btn_y, attach_w, btn_h],
                focused: attach_focused,
                active: false,
                primary: true,
                danger: false,
            },
        );
        text_right = attach_x - 10.0;
    }

    draw_pulse_button(
        canvas,
        ctx,
        PulseButtonSpec {
            id: &stop_id,
            role: ElementRole::Button,
            label: "Stop",
            icon: Some(icons::ui::STOP),
            rect: [stop_x, btn_y, stop_w, btn_h],
            focused: stop_focused,
            active: false,
            primary: false,
            danger: true,
        },
    );

    // Crisp 16:9 thumbnail preview on the left.
    let thumb_h = (row_rect[3] - 16.0).clamp(32.0, 92.0);
    let thumb_w = (thumb_h * 16.0 / 9.0).min(156.0);
    let thumb_rect = [
        row_rect[0] + 12.0,
        row_rect[1] + (row_rect[3] - thumb_h) * 0.5,
        thumb_w,
        thumb_h,
    ];
    let tr = 8.0_f32;
    canvas.rounded_rect(thumb_rect, tr, Color::hex(0x090c15));
    if let Some((tex_id, img)) = ctx.state.hub_session_preview(&sess.session_id) {
        canvas.image_rgba(
            thumb_rect,
            tex_id,
            tr,
            0.0,
            Color::WHITE,
            Some((img.width, img.height, img.rgba.as_slice())),
            true,
        );
    } else if let Some((logo_tex, logo_img)) = ctx.state.hub_app_logo(&sess.app_id) {
        let sz = (thumb_h * 0.62).clamp(20.0, 44.0);
        canvas.image_rgba(
            [
                thumb_rect[0] + (thumb_rect[2] - sz) * 0.5,
                thumb_rect[1] + (thumb_rect[3] - sz) * 0.5,
                sz,
                sz,
            ],
            logo_tex,
            6.0,
            0.0,
            Color::WHITE,
            Some((logo_img.width, logo_img.height, logo_img.rgba.as_slice())),
            false,
        );
    } else {
        canvas.icon(thumb_rect, 18.0, icons::ui::MONITOR, colors.emerald());
    }
    canvas.outline(thumb_rect, tr, 1.0, colors.magenta().with_alpha(120));
    draw_live_led_dot(
        canvas,
        [thumb_rect[0] + 9.0, thumb_rect[1] + 9.0],
        colors.emerald(),
        ctx.state,
    );

    let text_x = thumb_rect[0] + thumb_rect[2] + 12.0;
    let avail_text_w = (text_right - text_x).max(36.0);
    let bg_opaque = colors.card_opaque();
    let text_cy = row_rect[1] + row_rect[3] * 0.5;
    let _ = canvas.text_clipped_face(
        [text_x, text_cy - 19.0, avail_text_w, 20.0],
        15.0,
        Face::Bold,
        safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text_face(Face::Bold, &sess.app_name, avail_text_w, 15.0),
    );
    let _ = canvas.text_clipped_face(
        [text_x, text_cy + 3.0, avail_text_w, 16.0],
        11.5,
        Face::Mono,
        safe_ink(colors.cyan(), bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text_face(Face::Mono, &sess.session_id, avail_text_w, 11.5),
    );
}

/// Renders the PULSE Pair & Diagnostics stage (`HubTab::PairConnect`).
fn draw_pair_stage(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, area: [f32; 4]) {
    let state = ctx.state;
    let colors = &ctx.colors;
    let btn_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        36.0
    };
    let gap = 12.0_f32;
    let bg_opaque = colors.card_opaque();

    let (left_rect, right_rect) = if area[2] >= 600.0 {
        let half_w = (area[2] - gap) * 0.5;
        let card_h = area[3].min(228.0);
        (
            [area[0], area[1], half_w, card_h],
            [area[0] + half_w + gap, area[1], half_w, card_h],
        )
    } else {
        let half_h = ((area[3] - gap) * 0.5).clamp(116.0, 184.0);
        (
            [area[0], area[1], area[2], half_h],
            [area[0], area[1] + half_h + gap, area[2], half_h],
        )
    };

    // Card 1: SealSkin Workspace Pairing (Application Key / E2EE v2).
    draw_stage_panel(
        canvas,
        ctx,
        left_rect,
        STAGE_PANEL_RADIUS,
        colors.card_top,
        colors.card_bot,
        colors.card_border,
        1.0,
        true,
    );
    canvas.rounded_rect(
        [
            left_rect[0] + 3.0,
            left_rect[1] + 12.0,
            3.0,
            (left_rect[3] - 24.0).max(8.0),
        ],
        1.5,
        colors.magenta(),
    );

    let (ws_url, auth_badge, auth_tint, conn_label, conn_col) = match state.hub.sealskin.as_ref() {
        Some(ws) => {
            let (badge, tint) = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => ("APP KEY", colors.magenta()),
                SealSkinAuthKind::KeyFileE2eeV2 => ("E2EE V2", colors.cyan()),
            };
            let (status, scol) = if ws.connected {
                ("Linked workspace", colors.emerald())
            } else {
                ("Workspace offline", colors.palette.warning)
            };
            (ws.server_url.as_str(), badge, tint, status, scol)
        }
        None => (
            "No SealSkin server configured",
            "UNLINKED",
            colors.palette.text_muted,
            "Ready for Application Key or E2EE v2",
            colors.palette.text_muted,
        ),
    };

    let pad_x = 16.0_f32;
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
        safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
        TextAlign::Left,
        &fit_text_face(Face::Bold, "SealSkin Workspace", ltitle_w, 15.0),
    );
    if auth_w > 0.0 {
        let (bfg, bbg, bborder) = tinted_badge_colors(auth_tint, bg_opaque, &colors.palette);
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
        safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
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
            safe_ink(colors.palette.text_muted, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text(conn_label, status_w, 11.0),
        );
    }

    if lw >= 296.0 {
        let pair_gap = 8.0_f32;
        let pair_w = ((lw - pair_gap) * 0.5).min(178.0);
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: "hub:pair",
                role: ElementRole::Button,
                label: "Connect SealSkin",
                icon: Some(icons::ui::PLUG),
                rect: [left_rect[0] + pad_x, qr_btn_y, pair_w, btn_h],
                focused: ctx.focused_id == Some("hub:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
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
                focused: ctx.focused_id == Some("modal:pair"),
                active: false,
                primary: false,
                danger: false,
            },
        );
    } else {
        let qr_btn_w = lw.clamp(136.0, 196.0);
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Show Pair QR",
                icon: Some(icons::ui::QR),
                rect: [left_rect[0] + pad_x, qr_btn_y, qr_btn_w, btn_h],
                focused: ctx.focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
    }

    // Card 2: TOFU TLS & Diagnostics.
    if right_rect[1] + right_rect[3] <= area[1] + area[3] + 0.5 {
        draw_stage_panel(
            canvas,
            ctx,
            right_rect,
            STAGE_PANEL_RADIUS,
            colors.card_top,
            colors.card_bot,
            colors.card_border,
            1.0,
            true,
        );
        canvas.rounded_rect(
            [
                right_rect[0] + 3.0,
                right_rect[1] + 12.0,
                3.0,
                (right_rect[3] - 24.0).max(8.0),
            ],
            1.5,
            colors.cyan(),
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
            colors.emerald(),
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
            safe_ink(colors.palette.text_primary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text_face(Face::Bold, "TOFU TLS & Diagnostics", rtitle_w, 15.0),
        );
        if tls_w > 0.0 {
            let (bfg, bbg, bborder) =
                tinted_badge_colors(colors.emerald(), bg_opaque, &colors.palette);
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
            safe_ink(colors.palette.text_secondary, bg_opaque, &colors.palette),
            TextAlign::Left,
            &fit_text(
                "Verify pinned TLS fingerprints and inspect transport telemetry.",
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
                safe_ink(colors.palette.text_muted, bg_opaque, &colors.palette),
                TextAlign::Left,
                &fit_text_face(Face::Mono, fp_preview, rw, 11.0),
            );
        }
        let diag_btn_w = rw.clamp(136.0, 196.0);
        draw_pulse_button(
            canvas,
            ctx,
            PulseButtonSpec {
                id: "modal:diagnostics",
                role: ElementRole::Button,
                label: "Diagnostics",
                icon: Some(icons::ui::TERMINAL),
                rect: [right_rect[0] + pad_x, diag_btn_y, diag_btn_w, btn_h],
                focused: ctx.focused_id == Some("modal:diagnostics"),
                active: false,
                primary: false,
                danger: false,
            },
        );
    }
}

/// Renders the PULSE console PromptFont footer bar across the bottom of roomy viewports.
fn draw_stage_footer(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, rect: [f32; 4]) {
    let colors = &ctx.colors;
    canvas.begin_region(RegionKind::Chrome, "hub_footer", rect);

    draw_stage_panel(
        canvas,
        ctx,
        rect,
        STAGE_PILL_RADIUS,
        colors.stage_top,
        colors.stage_bot,
        colors.card_border,
        1.0,
        false,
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
    let bg_opaque = colors.stage_opaque();
    let glyph_ink = safe_ink(colors.cyan(), bg_opaque, &colors.palette);
    let label_ink = safe_ink(colors.palette.text_muted, bg_opaque, &colors.palette);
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
            glyph_ink,
        );
        let _ = canvas.text_clipped_face(
            [x + 20.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
            11.0,
            Face::Mono,
            label_ink,
            TextAlign::Left,
            label,
        );
        x += item_w + 14.0;
    }

    let tag = "PULSE STAGE";
    let tag_w = canvas.measure_text_face(Face::MonoBold, 10.0, tag).0 + 10.0;
    if right_limit - x >= tag_w + 12.0 {
        let _ = canvas.text_clipped_face(
            [right_limit - tag_w, rect[1] + 2.0, tag_w, rect[3] - 4.0],
            10.0,
            Face::MonoBold,
            safe_ink(colors.pink_hi, bg_opaque, &colors.palette),
            TextAlign::Right,
            tag,
        );
    }

    canvas.end_region();
}

/// Draws a sleek PULSE dark-stage container panel (GPU glass gradient + shadow + specular top
/// hairline, crisp flat antialiased geometry on CPU).
#[expect(
    clippy::too_many_arguments,
    reason = "stage panel primitive accepts rect, radius, top/bot gradient, border color/width, and shadow toggle"
)]
fn draw_stage_panel(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    rect: [f32; 4],
    radius: f32,
    fill_top: Color,
    fill_bot: Color,
    border: Color,
    border_width: f32,
    with_shadow: bool,
) {
    if ctx.is_gpu {
        ui_kit::glass_panel(
            canvas,
            rect,
            radius,
            fill_top,
            fill_bot,
            border,
            ctx.colors.specular_alpha,
            if with_shadow {
                ctx.colors.shadow
            } else {
                Color::TRANSPARENT
            },
        );
        if border_width > 1.0 && border.a > 0 {
            canvas.outline(rect, radius, border_width, border);
        }
    } else {
        canvas.rounded_rect(rect, radius, fill_bot);
        let inset = radius.clamp(2.0, rect[2] * 0.25);
        let line_w = (rect[2] - inset * 2.0).max(0.0);
        if line_w > 1.0 {
            canvas.hairline_h(
                rect[0] + inset,
                rect[1] + 1.0,
                line_w,
                Color::rgba(255, 255, 255, ctx.colors.specular_alpha / 2),
            );
        }
        if border.a > 0 {
            canvas.outline(rect, radius, border_width, border);
        }
    }
}

/// Draws a sleek PULSE desktop CSD icon pill (`hub:win_min`, `hub:win_max`, `hub:win_close`).
fn draw_pulse_csd_pill(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    rect: [f32; 4],
    kind: CsdKind,
    focused: bool,
) {
    let colors = &ctx.colors;
    let (id, label, is_close) = match kind {
        CsdKind::Minimize => ("hub:win_min", "Minimize Window", false),
        CsdKind::Maximize => ("hub:win_max", "Maximize Window", false),
        CsdKind::Close => ("hub:win_close", "Close Window", true),
    };
    let hover = ctx.card_lift(id);
    let base = colors.control_fill.blend_over(colors.palette.bg_canvas);
    let fill = if is_close && (focused || hover > 0.25) {
        colors.palette.danger
    } else if is_close {
        colors.palette.danger.with_alpha(38).blend_over(base)
    } else if focused {
        colors.violet.with_alpha(72).blend_over(base)
    } else {
        base
    };
    let ink = contrast_ink(fill, &colors.palette);
    let radius = 8.0_f32;
    let border = if focused {
        colors.cyan()
    } else if is_close {
        colors.palette.danger.with_alpha(146)
    } else if hover > 0.2 {
        colors.cyan().with_alpha(146)
    } else {
        colors.card_border
    };

    if ctx.is_gpu && (focused || hover > 0.08) {
        let glow_col = if is_close {
            colors.palette.danger
        } else {
            colors.cyan()
        };
        canvas.focus_glow(
            rect,
            radius,
            8.0,
            glow_col.with_alpha(if focused {
                164
            } else {
                (92.0 * hover).round() as u8
            }),
        );
    }

    canvas.rounded_rect(rect, radius, fill);
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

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
            let icon_col =
                if !focused && hover <= 0.25 && colors.palette.danger.contrast_ratio(fill) >= 4.5 {
                    colors.palette.danger
                } else {
                    ink
                };
            canvas.icon(rect, 13.0, icons::ui::CLOSE, icon_col);
        }
    }
}

/// Draws a non-tagged visual gradient CTA pill inside a clickable spotlight card (for example
/// `[Launch]` or `[Connect]`) so the card remains a single clean interactive hit target.
fn draw_visual_cta_pill(
    canvas: &mut Canvas,
    ctx: &PulseHubCtx<'_>,
    rect: [f32; 4],
    label: &str,
    icon: &str,
    highlighted: bool,
) {
    let colors = &ctx.colors;
    let r = (rect[3] * 0.5).min(10.0);
    let left_col = colors.magenta();
    let right_col = if highlighted {
        colors.cyan()
    } else {
        colors.violet
    };
    let fill_avg = left_col.lerp(right_col, 0.5);
    let ink = contrast_ink(fill_avg, &colors.palette);

    if ctx.is_gpu && highlighted {
        canvas.focus_glow(rect, r, 7.0, colors.magenta().with_alpha(128));
    }
    canvas.grad_h(rect, r, left_col, right_col);
    canvas.outline(
        rect,
        r,
        1.0,
        if highlighted {
            Color::rgba(255, 255, 255, 148)
        } else {
            Color::rgba(255, 255, 255, 58)
        },
    );

    let icon_sz = 11.0_f32;
    let gap = 4.0_f32;
    let text_w = canvas.measure_text_face(Face::Bold, 11.0, label).0;
    let group_w = icon_sz + gap + text_w;
    let start_x = rect[0] + (rect[2] - group_w) * 0.5;
    canvas.icon(
        [
            start_x,
            rect[1] + (rect[3] - icon_sz) * 0.5,
            icon_sz,
            icon_sz,
        ],
        icon_sz,
        icon,
        ink,
    );
    let max_tw = (rect[0] + rect[2] - (start_x + icon_sz + gap) - 4.0).max(1.0);
    let fitted = fit_text_face(Face::Bold, label, max_tw, 11.0);
    let _ = canvas.text_clipped_face(
        [
            start_x + icon_sz + gap,
            rect[1] + 2.0,
            max_tw,
            rect[3] - 4.0,
        ],
        11.0,
        Face::Bold,
        ink,
        TextAlign::Left,
        &fitted,
    );
}

/// Draws an interactive PULSE pill button with vibrant neon gradients on primary CTAs,
/// magenta-violet washes on active tabs/chips, cyan focus halos, and WCAG-safe contrast.
fn draw_pulse_button(canvas: &mut Canvas, ctx: &PulseHubCtx<'_>, spec: PulseButtonSpec<'_>) {
    let colors = &ctx.colors;
    let radius = STAGE_PILL_RADIUS;
    let hover = ctx.card_lift(spec.id);
    let base = colors.control_fill.blend_over(colors.palette.bg_canvas);

    if ctx.is_gpu {
        if spec.focused {
            canvas.focus_glow(spec.rect, radius, 11.0, colors.cyan().with_alpha(178));
        } else if spec.primary {
            canvas.focus_glow(
                spec.rect,
                radius,
                8.0 + hover * 3.0,
                colors
                    .magenta()
                    .with_alpha(if colors.dark { 116 } else { 62 }),
            );
        } else if spec.active {
            canvas.focus_glow(
                spec.rect,
                radius,
                7.0,
                colors.violet.with_alpha(if colors.dark { 96 } else { 44 }),
            );
        } else if hover > 0.08 {
            let glow_col = if spec.danger {
                colors.palette.danger
            } else {
                colors.cyan()
            };
            canvas.focus_glow(
                spec.rect,
                radius,
                7.0,
                glow_col.with_alpha((92.0 * hover).round().clamp(0.0, 255.0) as u8),
            );
        }
    }

    let fill_opaque = if spec.primary {
        let left_col = colors.magenta();
        let right_col = if ctx.is_gpu {
            colors.cyan().lerp(colors.violet, 0.35)
        } else {
            colors.violet
        };
        if ctx.is_gpu {
            canvas.shadow(
                spec.rect,
                radius,
                10.0,
                3.0,
                colors
                    .magenta()
                    .with_alpha(if colors.dark { 110 } else { 52 }),
            );
        }
        canvas.grad_h(spec.rect, radius, left_col, right_col);
        left_col.lerp(right_col, 0.5)
    } else if spec.active {
        let l = colors
            .magenta()
            .with_alpha(if colors.dark { 74 } else { 46 });
        let r = colors.violet.with_alpha(if colors.dark { 86 } else { 54 });
        canvas.rounded_rect(spec.rect, radius, base);
        canvas.grad_h(spec.rect, radius, l, r);
        l.lerp(r, 0.5).blend_over(base)
    } else if spec.danger {
        let fill = colors
            .palette
            .danger
            .with_alpha(if colors.dark { 42 } else { 28 })
            .blend_over(base);
        canvas.rounded_rect(spec.rect, radius, fill);
        fill
    } else {
        let fill = if hover > 0.05 {
            ui_kit::lerp_color(
                base,
                colors
                    .palette
                    .surface_3
                    .blend_over(colors.palette.bg_canvas),
                hover * 0.45,
            )
        } else {
            base
        };
        canvas.rounded_rect(spec.rect, radius, fill);
        fill
    };

    let border = if spec.focused {
        colors.cyan()
    } else if spec.primary {
        Color::rgba(255, 255, 255, if colors.dark { 96 } else { 130 })
    } else if spec.active {
        colors.magenta()
    } else if spec.danger {
        colors.palette.danger.with_alpha(152)
    } else if hover > 0.2 {
        colors.cyan().with_alpha(132)
    } else {
        colors.card_border
    };
    canvas.outline(
        spec.rect,
        radius,
        if spec.focused { 2.0 } else { 1.0 },
        border,
    );

    let preferred_ink = if spec.primary {
        contrast_ink(fill_opaque, &colors.palette)
    } else if spec.danger {
        colors.palette.danger
    } else {
        colors.palette.text_primary
    };
    let ink = safe_ink(preferred_ink, fill_opaque, &colors.palette);

    let font_size: f32 = if spec.rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let face = if spec.primary || spec.active || spec.focused {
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
        Some(fill_opaque),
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
        let icon_col = if spec.danger
            && !spec.primary
            && colors.palette.danger.contrast_ratio(fill_opaque) >= 3.0
        {
            colors.palette.danger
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

/// Ensures `preferred` meets WCAG AA contrast (`>= 4.5`) against `bg`, falling back to
/// [`contrast_ink`].
fn safe_ink(preferred: Color, bg: Color, palette: &ShellPalette) -> Color {
    if preferred.contrast_ratio(bg) >= 4.5 {
        preferred
    } else {
        contrast_ink(bg, palette)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::batch::UiCmd;
    use crate::contract::{ClientCapabilities, InputOwnership, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
    use crate::state::{LaunchProgress, SavedHost, SealSkinWorkspace};

    fn pulse_hub_state(tab: HubTab) -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Pulse;
        state.snapshot.active_shell = UiShellId::Pulse;
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::Hub;
        state.hub.active_tab = tab;
        state.hub_transition.snap(1.0);
        state.hub_tab_indicator.snap(tab.index() as f32);
        state.motion.pulse_secs = 1.25;
        state.hub.saved_hosts = vec![
            SavedHost {
                id: "rig-01".to_owned(),
                name: "Neon Console Rig".to_owned(),
                url: "https://rig-01.lan:8080".to_owned(),
                transport: TransportKind::WebRtc,
                tls_fingerprint: Some("sha256:pulse1234".to_owned()),
                last_connected_ms: Some(1_700_000_000_000),
            },
            SavedHost {
                id: "dev-ws".to_owned(),
                name: "Shader Node".to_owned(),
                url: "https://shader.lan:8443".to_owned(),
                transport: TransportKind::WebSockets,
                tls_fingerprint: None,
                last_connected_ms: None,
            },
        ];
        state.hub.sealskin = Some(SealSkinWorkspace {
            server_url: "https://sealskin.pulse.lan".to_owned(),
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
                    category: "Creative".to_owned(),
                    running_count: 0,
                    logo_path: Some("/icons/blender.png".to_owned()),
                    nvidia_support: true,
                    url_support: false,
                    dri3_support: true,
                },
            ],
            running: vec![
                RunningSessionCard {
                    session_id: "sess-hero".to_owned(),
                    app_id: "firefox".to_owned(),
                    app_name: "Firefox".to_owned(),
                    status: "running".to_owned(),
                    can_reattach: true,
                },
                RunningSessionCard {
                    session_id: "sess-aux".to_owned(),
                    app_id: "blender".to_owned(),
                    app_name: "Blender".to_owned(),
                    status: "starting".to_owned(),
                    can_reattach: true,
                },
            ],
            active_launch: Some(LaunchProgress {
                launch_id: "l-pulse".to_owned(),
                app_name: "Blender".to_owned(),
                stage: "Allocating GPU".to_owned(),
                pct: 64,
                error: None,
            }),
        });
        state
    }

    #[test]
    fn pulse_hub_renders_cleanly_on_gpu_and_cpu_with_zoom_transitions_and_media_assets() {
        for dark in [true, false] {
            for tab in [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ] {
                let mut state = pulse_hub_state(tab);
                state.theme_dark = dark;
                let logo_rgba = [236_u8, 72, 153, 255].repeat(16 * 16);
                let shot_rgba = [34_u8, 211, 238, 255].repeat(32 * 18);
                let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba);
                let shot_tex = state.set_hub_session_preview("sess-hero", 32, 18, shot_rgba);

                for preset in ViewportPreset::ALL {
                    let mut metrics = preset.metrics();
                    metrics.dark_mode = dark;

                    let mut inspect = Canvas::new_inspect(metrics);
                    draw(&mut inspect, &state, &metrics, Some("hub:tab:0"));
                    let tree = inspect.into_inspect_tree();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "PULSE Hub dark={dark} tab={tab:?} preset={preset:?} emitted lints: {lints:?}"
                    );

                    let mut rt = SelkiesUi::new(state.clone(), metrics);
                    let nav = rt.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "PULSE Hub dark={dark} tab={tab:?} preset={preset:?} unreachable: {nav:?}"
                    );
                    assert!(
                        nav.dead_ends.is_empty(),
                        "PULSE Hub dark={dark} tab={tab:?} preset={preset:?} dead-ends: {:?}",
                        nav.dead_ends
                    );
                    assert_eq!(
                        nav.direction_mismatches, 0,
                        "PULSE Hub dark={dark} tab={tab:?} preset={preset:?} direction mismatches: {nav:?}"
                    );
                }

                // Verify uploaded app logo and 16:9 hero preview render on GPU and CPU.
                let mut metrics = ViewportPreset::Desktop1080p.metrics();
                metrics.dark_mode = dark;
                let mut rt = SelkiesUi::new(state.clone(), metrics);
                let gpu_frame = rt.draw_gpu();
                assert!(!gpu_frame.is_empty());
                if tab == HubTab::SealSkinApps {
                    assert!(
                        gpu_frame.commands.iter().any(
                            |c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == logo_tex)
                        ),
                        "PULSE Apps tab must emit GPU Image command for uploaded app logo"
                    );
                }
                if tab == HubTab::RunningSessions {
                    assert!(
                        gpu_frame.commands.iter().any(
                            |c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == shot_tex)
                        ),
                        "PULSE Sessions hero must emit GPU Image command for 16:9 preview"
                    );
                    let cpu_surface = rt.draw_cpu();
                    let has_cyan_preview = cpu_surface
                        .pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|px| px[0] < 60 && px[1] > 180 && px[2] > 200 && px[3] == 255);
                    assert!(
                        has_cyan_preview,
                        "PULSE Sessions CPU fallback must blit uploaded 16:9 preview pixels"
                    );
                }
            }
        }

        // Verify mid-ZoomIn and mid-ZoomOut GPU choreography and CPU fallback with zero lints.
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let origin = Rect::new(80, 220, 380, 118);
        for kind in [HubTransitionKind::ZoomIn, HubTransitionKind::ZoomOut] {
            let mut state = pulse_hub_state(HubTab::SealSkinApps);
            match kind {
                HubTransitionKind::ZoomIn => state.hub.transition.start_zoom_in(origin, "firefox"),
                HubTransitionKind::ZoomOut => {
                    state.hub.transition.start_zoom_out(origin, "sess-hero");
                }
                HubTransitionKind::Idle => {}
            }
            state.hub.transition.progress = 0.45;
            assert!(state.hub.transition.is_active());

            let mut gpu = Canvas::new_gpu(metrics);
            draw(&mut gpu, &state, &metrics, Some("hub:launch:firefox"));
            let (frame, _, gpu_tree) = gpu.finish();
            assert!(
                gpu_tree.lints().is_empty(),
                "PULSE mid-{kind:?} GPU pass emitted lints: {:?}",
                gpu_tree.lints()
            );
            let frame = frame.expect("gpu frame");
            assert!(
                frame
                    .commands
                    .iter()
                    .any(|c| matches!(c, UiCmd::RadialGlow { .. })),
                "PULSE mid-{kind:?} GPU pass must emit neon spotlight radial glow commands"
            );

            let mut cpu = Canvas::new_cpu(metrics);
            draw(&mut cpu, &state, &metrics, Some("hub:launch:firefox"));
            let (_, surface, cpu_tree) = cpu.finish();
            assert!(surface.is_some());
            assert!(
                cpu_tree.lints().is_empty(),
                "PULSE mid-{kind:?} CPU pass emitted lints: {:?}",
                cpu_tree.lints()
            );
        }

        // Verify empty states and locked ShellPolicy emit zero lints.
        let mut empty_state = UiState::new();
        empty_state.active_shell = UiShellId::Pulse;
        empty_state.snapshot.active_shell = UiShellId::Pulse;
        empty_state.snapshot.capabilities = ClientCapabilities::desktop_native();
        empty_state.snapshot.input_ownership = InputOwnership::Hub;
        empty_state.shell_policy = ShellPolicy::locked(UiShellId::Pulse);
        empty_state.hub_transition.snap(1.0);
        for tab in [
            HubTab::DirectHosts,
            HubTab::SealSkinApps,
            HubTab::RunningSessions,
            HubTab::PairConnect,
        ] {
            empty_state.hub.active_tab = tab;
            let mut inspect = Canvas::new_inspect(metrics);
            draw(&mut inspect, &empty_state, &metrics, Some("hub:tab:0"));
            let tree = inspect.into_inspect_tree();
            assert!(
                tree.lints().is_empty(),
                "PULSE empty state tab={tab:?} emitted lints: {:?}",
                tree.lints()
            );
            assert!(tree.elements.iter().all(|el| !el.id.starts_with("shell:")));
        }
    }
}
