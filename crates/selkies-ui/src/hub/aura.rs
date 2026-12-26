/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! AURA theme Session Hub renderer.
//!
//! Renders the native SealSkin Session Hub in AURA's Scandinavian spatial frosted-glass design
//! language (Midnight Glass in dark mode and Daylight Frost in light mode):
//! - **Animated GPU Aurora Backdrop**: drifting multi-point violet, pearl-rose, and nordic-aqua
//!   radial blooms driven by [`crate::state::UiMotion::pulse_secs`], smoothly blooming and
//!   dissolving during [`crate::state::HubTransitionKind::ZoomIn`] and
//!   [`crate::state::HubTransitionKind::ZoomOut`] while emitting a luminous pearl halo around
//!   [`crate::state::HubTransition::origin_rect`].
//! - **Floating Glass Header Capsule**: translucent rounded capsule with a 1px pearl top specular
//!   rim, pearl-gradient Selkies emblem, generous open center drag space, inline or strip shell
//!   selector pills, iridescent primary `[Resume]` pill, and subtle translucent glass desktop CSD
//!   window controls (`hub:win_min`, `hub:win_max`, `hub:win_close`).
//! - **Airy Floating Pill Tab Rail**: unified frosted-glass capsule housing all four Hub sections
//!   above a smooth GPU spring-animated frosted pearl indicator driven by
//!   [`crate::state::UiState::hub_tab_indicator`].
//! - **Frosted Glass App & Session Cards**: soft rounded-18px frosted glass SealSkin app cards
//!   with centered/elevated logo medallions (`draw_app_logo_or_badge`) and pearl hover halos
//!   (`state.hub_card_elevation_value`), plus floating glass 16:9 live session preview cards with
//!   a luminous bottom glass overlay bar and soft `[Resume]` / `[Stop]` pills.
//! - **Crisp CPU Fallback**: on software canvases (`!canvas.is_gpu()`), every surface drops blur
//!   and glow passes cleanly while preserving antialiased frosted geometry, subtle 1px top
//!   specular hairlines, WCAG AA contrast, and bilinear RGBA8 thumbnails.

use std::f32::consts::PI;

use crate::contract::{ConnectionStatus, DisplayMode, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::state::{
    HubTab, HubTransitionKind, RunningSessionCard, SealSkinAppCard, SealSkinAuthKind, UiState,
};
use crate::theme::{Color, ShellPalette, Translucency};
use crate::ui_kit;
use crate::widgets::{
    badge_pill_width, contrast_ink, fit_text, fit_text_face, palette_for_state,
    tinted_badge_colors, translucency_from_pct,
};

use super::{
    CsdKind, HubThemeStyle, draw_app_logo_or_badge, draw_live_led_dot, filter_sealskin_apps,
    looks_like_url,
};

/// Iridescent pearl-rose primary accent (`#f3a4cf`), matching `shells::aura`.
const PEARL_ROSE: Color = Color::hex(0xf3a4cf);
/// Iridescent lavender mid-stop accent (`#c2b0f8`), matching `shells::aura`.
const PEARL_VIOLET: Color = Color::hex(0xc2b0f8);
/// Iridescent nordic-aqua end-stop accent (`#89e3e8`), matching `shells::aura`.
const PEARL_AQUA: Color = Color::hex(0x89e3e8);
/// High-contrast midnight ink paired with luminous pearl-gradient surfaces (> 9.5:1 contrast).
const PEARL_INK: Color = Color::hex(0x111522);
/// Signature AURA rounded-18px frosted glass card radius.
const CARD_RADIUS: f32 = 18.0;
/// Minimum touch target height in logical pixels when `metrics.touch` is `true`.
const TOUCH_HIT_PX: f32 = 48.0;

/// Scales an 8-bit alpha channel by `factor` in `[0.0, 1.0]`.
fn scale_u8(base: u8, factor: f32) -> u8 {
    (f32::from(base) * factor.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8
}

/// Returns AURA's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: CARD_RADIUS,
        btn_radius: 14.0,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 62 } else { 150 },
        shadow_alpha: if theme_dark { 132 } else { 44 },
        recessed_bevel: false,
        neon_stage: false,
    }
}

/// Mode- and translucency-aware frosted glass tokens for Midnight Glass and Daylight Frost.
#[derive(Clone, Copy)]
struct AuraGlassTokens {
    dark: bool,
    header_top: Color,
    header_bot: Color,
    rail_top: Color,
    rail_bot: Color,
    card_top: Color,
    card_bot: Color,
    pill_top: Color,
    pill_bot: Color,
    pill_active_top: Color,
    pill_active_bot: Color,
    recessed: Color,
    border: Color,
    border_strong: Color,
    pearl_border: Color,
    specular_alpha: u8,
    shadow: Color,
    emerald: Color,
    danger_tint: Color,
}

impl AuraGlassTokens {
    /// Builds AURA's Midnight Glass or Daylight Frost Hub tokens for `dark`, `tier`, and `alpha`.
    fn build(dark: bool, tier: Translucency, alpha_scale: f32) -> Self {
        let ga = scale_u8(tier.glass_alpha(), alpha_scale);
        let card_a = scale_u8(tier.glass_alpha().saturating_sub(12).max(176), alpha_scale);
        let pill_a = scale_u8(tier.glass_alpha().saturating_add(12), alpha_scale);
        if dark {
            Self {
                dark: true,
                header_top: Color::hex(0x182034).with_alpha(ga),
                header_bot: Color::hex(0x101624).with_alpha(ga),
                rail_top: Color::hex(0x131928).with_alpha(card_a),
                rail_bot: Color::hex(0x0e1320).with_alpha(card_a),
                card_top: Color::hex(0x1a2236).with_alpha(card_a),
                card_bot: Color::hex(0x121827).with_alpha(card_a),
                pill_top: Color::hex(0x252f47).with_alpha(pill_a),
                pill_bot: Color::hex(0x1b2336).with_alpha(pill_a),
                pill_active_top: Color::rgba(243, 164, 207, scale_u8(62, alpha_scale)),
                pill_active_bot: Color::rgba(194, 176, 248, scale_u8(46, alpha_scale)),
                recessed: Color::rgba(9, 13, 22, scale_u8(186, alpha_scale)),
                border: Color::rgba(225, 220, 255, scale_u8(38, alpha_scale)),
                border_strong: Color::rgba(243, 164, 207, scale_u8(88, alpha_scale)),
                pearl_border: Color::rgba(243, 164, 207, scale_u8(168, alpha_scale)),
                specular_alpha: scale_u8(64, alpha_scale),
                shadow: Color::rgba(3, 6, 16, scale_u8(146, alpha_scale)),
                emerald: Color::hex(0x34d399),
                danger_tint: Color::hex(0xff7a90),
            }
        } else {
            Self {
                dark: false,
                header_top: Color::hex(0xfafcff).with_alpha(ga),
                header_bot: Color::hex(0xeff4fc).with_alpha(ga),
                rail_top: Color::hex(0xf1f5fd).with_alpha(card_a),
                rail_bot: Color::hex(0xe5ecf9).with_alpha(card_a),
                card_top: Color::hex(0xffffff).with_alpha(card_a),
                card_bot: Color::hex(0xf2f6fd).with_alpha(card_a),
                pill_top: Color::hex(0xfbfdff).with_alpha(pill_a),
                pill_bot: Color::hex(0xe7eefb).with_alpha(pill_a),
                pill_active_top: Color::rgba(166, 38, 112, scale_u8(34, alpha_scale)),
                pill_active_bot: Color::rgba(99, 63, 209, scale_u8(28, alpha_scale)),
                recessed: Color::rgba(218, 227, 243, scale_u8(204, alpha_scale)),
                border: Color::rgba(24, 36, 66, scale_u8(34, alpha_scale)),
                border_strong: Color::rgba(99, 63, 209, scale_u8(80, alpha_scale)),
                pearl_border: Color::rgba(166, 38, 112, scale_u8(150, alpha_scale)),
                specular_alpha: scale_u8(212, alpha_scale),
                shadow: Color::rgba(18, 28, 52, scale_u8(44, alpha_scale)),
                emerald: Color::hex(0x059669),
                danger_tint: Color::hex(0xb52240),
            }
        }
    }

    /// Returns the opaque composited card surface over `bg_canvas` for WCAG contrast math.
    fn card_solid(self, bg_canvas: Color) -> Color {
        self.card_top.lerp(self.card_bot, 0.5).blend_over(bg_canvas)
    }

    /// Returns the opaque composited pill surface over `parent_bg` for WCAG contrast math.
    fn pill_solid(self, parent_bg: Color) -> Color {
        self.pill_top.lerp(self.pill_bot, 0.5).blend_over(parent_bg)
    }

    /// Returns the opaque composited header surface over `bg_canvas` for WCAG contrast math.
    fn header_solid(self, bg_canvas: Color) -> Color {
        self.header_top
            .lerp(self.header_bot, 0.5)
            .blend_over(bg_canvas)
    }
}

/// Shared per-frame drawing context for the AURA Session Hub.
struct AuraHubCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    tokens: AuraGlassTokens,
    focused_id: Option<&'a str>,
    enter_t: f32,
}

impl AuraHubCtx<'_> {
    /// Returns smooth GPU hover/focus elevation in `[0.0, 1.0]` for `card_id` (`0.0` on CPU).
    fn card_lift(&self, canvas: &Canvas, card_id: &str) -> f32 {
        if canvas.is_gpu() {
            self.state.hub_card_elevation_value(card_id)
        } else {
            0.0
        }
    }
}

/// Specification for an AURA frosted-glass pill button.
struct AuraPillSpec<'a> {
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

/// Short display label for a [`UiShellId`] inside AURA's header or shell strip.
const fn shell_short_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "Vec01",
        UiShellId::Pulse => "Pulse",
    }
}

/// Renders AURA's animated multi-point GPU aurora backdrop with violet, rose, and aqua blooms
/// that gently drift with `state.motion.pulse_secs` and smoothly bloom/dissolve during active
/// `ZoomIn` and `ZoomOut` transitions.
pub(super) fn draw_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    _palette: &ShellPalette,
    enter_t: f32,
) {
    if !canvas.is_gpu() {
        return;
    }
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    let max_dim = vw.max(vh);
    let phase = state.motion.pulse_secs * 0.42;
    let drift_x = phase.sin() * (vw * 0.032);
    let drift_y = (phase * 0.85).cos() * (vh * 0.024);

    // During ZoomIn/ZoomOut transitions, swell the aurora softly as the Hub dissolves/blooms.
    let zoom_bell = if state.hub.transition.is_active() {
        let p = state.hub.transition.eased_progress();
        (p * PI).sin().clamp(0.0, 1.0)
    } else {
        0.0
    };
    let radius_boost = 1.0 + zoom_bell * 0.20;
    let alpha_boost = (enter_t + zoom_bell * 0.24).clamp(0.0, 1.15);
    let scale_a =
        |base: u8| -> u8 { (f32::from(base) * alpha_boost).round().clamp(0.0, 255.0) as u8 };

    let (av, ar, aa, az) = if state.theme_dark {
        (scale_a(54), scale_a(44), scale_a(40), scale_a(28))
    } else {
        (scale_a(32), scale_a(26), scale_a(24), scale_a(18))
    };

    canvas.radial_glow(
        [vw * 0.16 + drift_x, vh * 0.12 + drift_y],
        max_dim * 0.54 * radius_boost,
        PEARL_VIOLET.with_alpha(av),
    );
    canvas.radial_glow(
        [vw * 0.84 - drift_x, vh * 0.18 - drift_y],
        max_dim * 0.50 * radius_boost,
        PEARL_ROSE.with_alpha(ar),
    );
    canvas.radial_glow(
        [vw * 0.52 + drift_y * 1.1, vh * 0.90 - drift_x * 0.6],
        max_dim * 0.52 * radius_boost,
        PEARL_AQUA.with_alpha(aa),
    );
    canvas.radial_glow(
        [vw * 0.50 - drift_x * 0.4, vh * 0.42 + drift_y * 0.5],
        max_dim * 0.36 * radius_boost,
        PEARL_VIOLET.lerp(PEARL_ROSE, 0.5).with_alpha(az),
    );
}

/// Emits AURA's luminous GPU pearl halo orbiting `state.hub.transition.origin_rect` while a
/// `ZoomIn` or `ZoomOut` transition glides a session out of or back into its glass card.
fn draw_zoom_origin_halo(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>) {
    if !canvas.is_gpu() || !ctx.state.hub.transition.is_active() {
        return;
    }
    let origin = ctx.state.hub.transition.origin_rect;
    if origin.is_empty() {
        return;
    }
    let t = ctx.state.hub.transition.eased_progress();
    let bell = (t * PI).sin().clamp(0.0, 1.0);
    let intensity = (0.35 + 0.65 * bell).clamp(0.0, 1.0);
    let spread = match ctx.state.hub.transition.kind {
        HubTransitionKind::ZoomIn => t * 14.0,
        HubTransitionKind::ZoomOut => (1.0 - t) * 14.0,
        HubTransitionKind::Idle => 0.0,
    };

    let base = origin.to_f32();
    let halo_rect = [
        base[0] - spread,
        base[1] - spread,
        base[2] + spread * 2.0,
        base[3] + spread * 2.0,
    ];
    let radius = CARD_RADIUS + spread * 0.4;
    let cx = halo_rect[0] + halo_rect[2] * 0.5;
    let cy = halo_rect[1] + halo_rect[3] * 0.5;
    let glow_r = halo_rect[2].max(halo_rect[3]) * 0.68;

    let rose_a = scale_u8(if ctx.tokens.dark { 74 } else { 48 }, intensity);
    let aqua_a = scale_u8(if ctx.tokens.dark { 64 } else { 42 }, intensity);
    canvas.radial_glow(
        [cx - halo_rect[2] * 0.16, cy],
        glow_r,
        PEARL_ROSE.with_alpha(rose_a),
    );
    canvas.radial_glow(
        [cx + halo_rect[2] * 0.16, cy],
        glow_r,
        PEARL_AQUA.with_alpha(aqua_a),
    );
    canvas.focus_glow(
        halo_rect,
        radius,
        14.0 + bell * 10.0,
        PEARL_VIOLET.with_alpha(scale_u8(168, intensity)),
    );
    let rim_col = PEARL_ROSE
        .lerp(PEARL_AQUA, t)
        .with_alpha(scale_u8(if ctx.tokens.dark { 220 } else { 188 }, intensity));
    canvas.outline(halo_rect, radius, 1.8, rim_col);
}

/// Renders the complete AURA frosted-glass Session Hub into `canvas`.
pub(super) fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let palette = palette_for_state(state);
    let enter_t = if canvas.is_gpu() {
        let spring_t = state.hub_transition.current.clamp(0.0, 1.0);
        let zoom_opacity = state.hub.transition.hub_opacity();
        (spring_t * zoom_opacity).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let tier = translucency_from_pct(state.translucency);
    let alpha_scale = if canvas.is_gpu() {
        enter_t.clamp(0.10, 1.0)
    } else {
        1.0
    };
    let tokens = AuraGlassTokens::build(state.theme_dark, tier, alpha_scale);
    let ctx = AuraHubCtx {
        state,
        metrics,
        palette: &palette,
        tokens,
        focused_id,
        enter_t,
    };

    canvas.clear(palette.bg_canvas);
    draw_backdrop(canvas, state, metrics, &palette, enter_t);

    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }

    let short_vp = metrics.height <= 420;
    let pad_x = if metrics.is_compact() || short_vp {
        8.0
    } else {
        20.0
    };
    let top_pad = if short_vp { 6.0 } else { 14.0 };
    let bot_pad = if short_vp { 6.0 } else { 14.0 };
    let section_gap = if short_vp { 6.0 } else { 12.0 };
    let enter_slide_y = if canvas.is_gpu() {
        (1.0 - enter_t) * 14.0
    } else {
        0.0
    };

    let inner_x = safe[0] + pad_x;
    let inner_w = (safe[2] - pad_x * 2.0).max(160.0);
    let mut cursor_y = safe[1] + top_pad + enter_slide_y;

    let show_footer = inner_w >= 540.0 && safe[3] >= 480.0;
    let footer_h = if show_footer { 30.0 } else { 0.0 };
    let footer_gap = if show_footer { 10.0 } else { 0.0 };
    let bottom_limit = safe[1] + safe[3] - bot_pad - footer_h - footer_gap;

    let btn_h = if metrics.touch { TOUCH_HIT_PX } else { 34.0 };
    let can_switch_shell = state.shell_policy.can_switch();
    let allowed_shells = state.shell_policy.normalized().allowed;
    let inline_shells = can_switch_shell
        && !allowed_shells.is_empty()
        && if metrics.touch {
            inner_w >= 1080.0
        } else {
            inner_w >= 920.0
        };

    // 1. Floating Translucent Glass Header Capsule (`hub_header`).
    let header_pad_y = if short_vp { 4.0 } else { 6.0 };
    let header_h = btn_h + header_pad_y * 2.0;
    let header_rect = [inner_x, cursor_y, inner_w, header_h];
    draw_header_capsule(
        canvas,
        &ctx,
        header_rect,
        btn_h,
        header_pad_y,
        inline_shells,
        &allowed_shells,
    );
    cursor_y += header_h + section_gap;

    // Optional floating shell pill strip on narrow, compact, or touch-tablet viewports.
    if can_switch_shell && !inline_shells && !allowed_shells.is_empty() {
        let strip_h = btn_h;
        let strip_rect = [inner_x, cursor_y, inner_w, strip_h];
        draw_shell_strip(canvas, &ctx, strip_rect, &allowed_shells);
        cursor_y += strip_h + section_gap;
    }

    // 2. Airy Floating Pill Tab Rail (`hub_tabs`) with spring-animated pearl indicator.
    let rail_pad_y = if short_vp { 2.0 } else { 4.0 };
    let rail_h = btn_h + rail_pad_y * 2.0;
    let rail_rect = [inner_x, cursor_y, inner_w, rail_h];
    draw_pill_tab_rail(canvas, &ctx, rail_rect, btn_h, rail_pad_y);
    cursor_y += rail_h + section_gap;

    // 3. Active Tab Content (`hub_content`).
    let content_h = (bottom_limit - cursor_y).max(60.0);
    let content_rect = [inner_x, cursor_y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "hub_content", content_rect);
    match state.hub.active_tab {
        HubTab::DirectHosts => draw_direct_hosts(canvas, &ctx, content_rect),
        HubTab::SealSkinApps => draw_sealskin_apps(canvas, &ctx, content_rect),
        HubTab::RunningSessions => draw_running_sessions(canvas, &ctx, content_rect),
        HubTab::PairConnect => draw_pair_connect(canvas, &ctx, content_rect),
    }
    canvas.end_region();

    // 4. Airy Frosted Glass PromptFont Footer Capsule (`hub_footer`).
    if show_footer {
        let footer_rect = [inner_x, bottom_limit + footer_gap, inner_w, footer_h];
        draw_footer_capsule(canvas, &ctx, footer_rect);
    }

    // 5. Luminous pearl halo orbiting `origin_rect` during GPU ZoomIn/ZoomOut transitions.
    draw_zoom_origin_halo(canvas, &ctx);
}

/// Draws a frosted-glass AURA surface with 1px pearl top specular rim and crisp CPU fallback.
#[expect(
    clippy::too_many_arguments,
    reason = "frosted glass helper exposes explicit top/bottom fill, border, specular rim, shadow, and corner radius"
)]
fn draw_glass_surface(
    canvas: &mut Canvas,
    rect: [f32; 4],
    radius: f32,
    fill_top: Color,
    fill_bot: Color,
    border: Color,
    border_width: f32,
    specular_alpha: u8,
    shadow: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    if canvas.is_gpu() {
        ui_kit::glass_panel(
            canvas,
            rect,
            radius,
            fill_top,
            fill_bot,
            border,
            specular_alpha,
            shadow,
        );
        if border_width > 1.0 && border.a > 0 {
            canvas.outline(rect, radius, border_width, border);
        }
    } else {
        canvas.rounded_rect(rect, radius, fill_bot);
        if specular_alpha > 0 {
            let max_inset = (rect[2] * 0.25).max(0.0);
            let inset = radius.clamp(2.0_f32.min(max_inset), max_inset);
            let line_w = (rect[2] - inset * 2.0).max(0.0);
            if line_w > 1.0 {
                canvas.hairline_h(
                    rect[0] + inset,
                    rect[1] + 1.0,
                    line_w,
                    Color::rgba(255, 255, 255, specular_alpha / 2),
                );
            }
        }
        if border.a > 0 {
            canvas.outline(rect, radius, border_width, border);
        }
    }
}

/// Draws a soft rounded frosted-glass pill button (or iridescent pearl gradient primary pill).
fn draw_glass_pill_button(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    parent_bg: Color,
    spec: AuraPillSpec<'_>,
) {
    let radius = (spec.rect[3] * 0.44).clamp(11.0, 20.0);
    let lift = ctx.card_lift(canvas, spec.id);

    let (fill_top, fill_bot, solid_bg, border, spec_a) = if spec.primary {
        let (l_col, r_col) = if ctx.tokens.dark {
            (PEARL_ROSE, PEARL_VIOLET)
        } else {
            (ctx.palette.accent, ctx.palette.focus_halo)
        };
        let mid = l_col.lerp(r_col, 0.5);
        let brd = if spec.focused {
            Color::WHITE
        } else if ctx.tokens.dark {
            Color::rgba(255, 255, 255, 118)
        } else {
            Color::rgba(255, 255, 255, 84)
        };
        (
            l_col,
            r_col,
            mid,
            brd,
            if ctx.tokens.dark { 112 } else { 88 },
        )
    } else if spec.danger {
        let base = ctx.tokens.pill_solid(parent_bg);
        let tint_a = if spec.focused { 68 } else { 32 };
        let bot = ctx.tokens.danger_tint.with_alpha(tint_a).blend_over(base);
        let top = if ctx.tokens.dark {
            bot.lerp(Color::WHITE, 0.08)
        } else {
            Color::WHITE.lerp(bot, 0.72)
        };
        let brd = if spec.focused {
            ctx.tokens.danger_tint
        } else {
            ctx.tokens.danger_tint.with_alpha(126)
        };
        (top, bot, bot, brd, if ctx.tokens.dark { 36 } else { 96 })
    } else if spec.active {
        let top = ctx.tokens.pill_active_top.blend_over(ctx.tokens.pill_top);
        let bot = ctx.tokens.pill_active_bot.blend_over(ctx.tokens.pill_bot);
        let solid = top.lerp(bot, 0.5).blend_over(parent_bg);
        let brd = if spec.focused {
            ctx.palette.focus_halo
        } else {
            ctx.tokens.pearl_border
        };
        (top, bot, solid, brd, ctx.tokens.specular_alpha)
    } else {
        let boost = lift * 0.10;
        let top = ctx.tokens.pill_top.lerp(Color::WHITE, boost);
        let bot = ctx.tokens.pill_bot.lerp(Color::WHITE, boost * 0.5);
        let solid = top.lerp(bot, 0.5).blend_over(parent_bg);
        let brd = if spec.focused {
            ctx.palette.focus_halo
        } else if lift > 0.15 {
            ctx.tokens.border_strong
        } else {
            ctx.tokens.border
        };
        (top, bot, solid, brd, if ctx.tokens.dark { 42 } else { 148 })
    };

    let ink = if spec.primary && ctx.tokens.dark && PEARL_INK.contrast_ratio(solid_bg) >= 4.5 {
        PEARL_INK
    } else {
        contrast_ink(solid_bg, ctx.palette)
    };

    if canvas.is_gpu() && (spec.focused || lift > 0.05) {
        let glow_col = if spec.danger {
            ctx.tokens.danger_tint
        } else if spec.primary || spec.active {
            PEARL_ROSE
        } else {
            PEARL_VIOLET
        };
        let glow_a = if spec.focused {
            152
        } else {
            scale_u8(94, lift)
        };
        canvas.focus_glow(
            spec.rect,
            radius,
            9.0 + lift * 3.0,
            glow_col.with_alpha(glow_a),
        );
    }

    if spec.primary && canvas.is_gpu() {
        canvas.shadow(
            spec.rect,
            radius,
            10.0,
            3.0,
            fill_top.with_alpha(if ctx.tokens.dark { 78 } else { 46 }),
        );
        canvas.grad_h(spec.rect, radius, fill_top, fill_bot);
        let inset = radius.clamp(2.0, spec.rect[2] * 0.25);
        let spec_w = (spec.rect[2] - inset * 2.0).max(0.0);
        if spec_w > 1.0 {
            canvas.hairline_h(
                spec.rect[0] + inset,
                spec.rect[1] + 1.0,
                spec_w,
                Color::rgba(255, 255, 255, spec_a),
            );
        }
        canvas.outline(
            spec.rect,
            radius,
            if spec.focused { 2.0 } else { 1.0 },
            border,
        );
    } else {
        let shadow = if spec.primary {
            Color::rgba(0, 0, 0, if ctx.tokens.dark { 92 } else { 38 })
        } else {
            Color::rgba(0, 0, 0, if ctx.tokens.dark { 52 } else { 20 })
        };
        draw_glass_surface(
            canvas,
            spec.rect,
            radius,
            fill_top,
            if spec.primary { solid_bg } else { fill_bot },
            border,
            if spec.focused { 2.0 } else { 1.0 },
            spec_a,
            shadow,
        );
    }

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
        Some(solid_bg),
    );

    let pad_x = 9.0_f32;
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
        let icon_color = if spec.danger
            && !spec.primary
            && ctx.tokens.danger_tint.contrast_ratio(solid_bg) >= 3.0
        {
            ctx.tokens.danger_tint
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

/// Renders an integrated native desktop CSD control styled as a subtle translucent glass pill.
fn draw_glass_csd_pill(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    header_bg: Color,
    rect: [f32; 4],
    kind: CsdKind,
    focused: bool,
) {
    let (id, label, is_close) = match kind {
        CsdKind::Minimize => ("hub:win_min", "Minimize Window", false),
        CsdKind::Maximize => ("hub:win_max", "Maximize Window", false),
        CsdKind::Close => ("hub:win_close", "Close Window", true),
    };
    let lift = ctx.card_lift(canvas, id);
    let base = ctx.tokens.pill_solid(header_bg);
    let fill_bot = if is_close && focused {
        ctx.palette.danger
    } else if is_close {
        ctx.tokens
            .danger_tint
            .with_alpha(if lift > 0.1 { 56 } else { 26 })
            .blend_over(base)
    } else if focused {
        ctx.palette.accent_soft.blend_over(base)
    } else {
        ctx.tokens.pill_bot.lerp(Color::WHITE, lift * 0.08)
    };
    let fill_top = if is_close && focused {
        fill_bot.lerp(Color::WHITE, 0.12)
    } else if ctx.tokens.dark {
        fill_bot.lerp(Color::WHITE, 0.08)
    } else {
        Color::WHITE.lerp(fill_bot, 0.68)
    };
    let solid_bg = fill_top.lerp(fill_bot, 0.5).blend_over(header_bg);
    let ink = contrast_ink(solid_bg, ctx.palette);
    let radius = (rect[2].min(rect[3]) * 0.5).clamp(10.0, 22.0);
    let border = if focused {
        if is_close {
            ctx.palette.danger
        } else {
            ctx.palette.focus_halo
        }
    } else if is_close {
        ctx.tokens.danger_tint.with_alpha(116)
    } else if lift > 0.15 {
        ctx.tokens.border_strong
    } else {
        ctx.tokens.border
    };

    if canvas.is_gpu() && (focused || lift > 0.05) {
        let glow_col = if is_close {
            ctx.tokens.danger_tint
        } else {
            PEARL_VIOLET
        };
        canvas.focus_glow(
            rect,
            radius,
            8.0,
            glow_col.with_alpha(if focused { 148 } else { scale_u8(90, lift) }),
        );
    }

    draw_glass_surface(
        canvas,
        rect,
        radius,
        fill_top,
        fill_bot,
        border,
        if focused { 2.0 } else { 1.0 },
        if ctx.tokens.dark { 44 } else { 144 },
        Color::TRANSPARENT,
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(ink),
        Some(solid_bg),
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
            let icon_col = if !focused && ctx.tokens.danger_tint.contrast_ratio(solid_bg) >= 4.5 {
                ctx.tokens.danger_tint
            } else {
                ink
            };
            canvas.icon(rect, 13.0, icons::ui::CLOSE, icon_col);
        }
    }
}

/// Draws AURA's floating translucent glass header capsule (`hub_header`) with 1px pearl specular
/// rim, pearl Selkies brand mark, generous center drag space, actions, and desktop CSD glass pills.
fn draw_header_capsule(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    rect: [f32; 4],
    btn_h: f32,
    pad_y: f32,
    inline_shells: bool,
    allowed_shells: &[UiShellId],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_header", rect);
    let header_r = (rect[3] * 0.44).clamp(16.0, 24.0);
    let header_solid = ctx.tokens.header_solid(ctx.palette.bg_canvas);

    draw_glass_surface(
        canvas,
        rect,
        header_r,
        ctx.tokens.header_top,
        ctx.tokens.header_bot,
        ctx.tokens.border,
        1.0,
        ctx.tokens.specular_alpha,
        ctx.tokens.shadow,
    );

    // Subtle iridescent pearl shimmer along the bottom rim of the floating header capsule on GPU.
    if canvas.is_gpu() {
        let shimmer_inset = header_r.clamp(12.0, rect[2] * 0.25);
        let shimmer_w = (rect[2] - shimmer_inset * 2.0).max(0.0);
        if shimmer_w > 16.0 {
            let shimmer_a = scale_u8(if ctx.tokens.dark { 58 } else { 42 }, ctx.enter_t);
            canvas.grad_h(
                [
                    rect[0] + shimmer_inset,
                    rect[1] + rect[3] - 1.5,
                    shimmer_w,
                    1.2,
                ],
                0.6,
                PEARL_VIOLET.with_alpha(shimmer_a),
                PEARL_AQUA.with_alpha(shimmer_a),
            );
        }
    }

    let gap = 6.0_f32;
    let btn_y = rect[1] + pad_y;
    let mut right_edge = rect[0] + rect[2] - 10.0;
    let connected = matches!(
        ctx.state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let caps = ctx.state.snapshot.capabilities;
    let show_csd = caps.is_native
        && !caps.is_mobile
        && ctx.state.snapshot.display_mode != DisplayMode::Fullscreen
        && !(ctx.metrics.touch && ctx.metrics.is_compact());

    if show_csd {
        let csd_w = if ctx.metrics.touch { 46.0 } else { 34.0 };
        let csd_gap = 4.0_f32;
        right_edge -= csd_w;
        draw_glass_csd_pill(
            canvas,
            ctx,
            header_solid,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Close,
            ctx.focused_id == Some("hub:win_close"),
        );
        right_edge -= csd_gap + csd_w;
        draw_glass_csd_pill(
            canvas,
            ctx,
            header_solid,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Maximize,
            ctx.focused_id == Some("hub:win_max"),
        );
        right_edge -= csd_gap + csd_w;
        draw_glass_csd_pill(
            canvas,
            ctx,
            header_solid,
            [right_edge, btn_y, csd_w, btn_h],
            CsdKind::Minimize,
            ctx.focused_id == Some("hub:win_min"),
        );
        right_edge -= gap + 4.0;
        canvas.hairline_v(
            right_edge + 2.0,
            btn_y + 6.0,
            (btn_h - 12.0).max(4.0),
            ctx.tokens.border,
        );
        right_edge -= 4.0;
    }

    if connected {
        let resume_w = if ctx.metrics.is_compact() {
            if ctx.metrics.touch { 88.0 } else { 82.0 }
        } else {
            116.0
        };
        right_edge -= resume_w;
        draw_glass_pill_button(
            canvas,
            ctx,
            header_solid,
            AuraPillSpec {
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

    let theme_w = if ctx.metrics.is_compact() {
        if ctx.metrics.touch { 66.0 } else { 62.0 }
    } else {
        86.0
    };
    right_edge -= theme_w;
    let (theme_label, theme_icon) = if ctx.state.theme_dark {
        ("Light", icons::ui::SUN)
    } else {
        ("Dark", icons::ui::MOON)
    };
    draw_glass_pill_button(
        canvas,
        ctx,
        header_solid,
        AuraPillSpec {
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

    let show_refresh = rect[2] >= 460.0 || !connected;
    if show_refresh {
        let refresh_w = if ctx.metrics.touch {
            if rect[2] >= 640.0 { 96.0 } else { 48.0 }
        } else if rect[2] >= 640.0 {
            88.0
        } else {
            36.0
        };
        if right_edge - refresh_w >= rect[0] + 124.0 {
            right_edge -= refresh_w;
            draw_glass_pill_button(
                canvas,
                ctx,
                header_solid,
                AuraPillSpec {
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

    // Left pearl-gradient Selkies emblem medallion + wordmark.
    let brand_sz = btn_h.min(30.0);
    let brand_x = rect[0] + 12.0;
    let brand_y = btn_y + (btn_h - brand_sz) * 0.5;
    let (mark_l, mark_r, mark_fg) = if ctx.tokens.dark {
        (PEARL_ROSE, PEARL_AQUA, PEARL_INK)
    } else {
        (ctx.palette.accent, ctx.palette.focus_halo, Color::WHITE)
    };
    ui_kit::draw_selkies_mark(
        canvas,
        [brand_x, brand_y, brand_sz, brand_sz],
        mark_l,
        mark_r,
        mark_fg,
    );

    let title_x = brand_x + brand_sz + 10.0;
    let title_w = if inline_shells {
        132.0_f32
    } else {
        (right_edge - title_x - 6.0).max(40.0)
    };
    let title_sz = if ctx.metrics.is_compact() { 13.5 } else { 15.5 };
    let fitted_title = fit_text_face(Face::Bold, "SELKIES HUB", title_w, title_sz);
    let _ = canvas.text_clipped_face(
        [title_x, btn_y, title_w, btn_h],
        title_sz,
        Face::Bold,
        ctx.palette.text_primary,
        TextAlign::Left,
        &fitted_title,
    );

    // Inline shell selector pills on roomy wide headers, leaving ample center drag space.
    if inline_shells {
        let shell_w = if rect[2] >= 1180.0 { 82.0 } else { 72.0 };
        let start_x = title_x + title_w + 10.0;
        let max_shell_x = right_edge - 60.0;
        for (idx, &sh) in allowed_shells.iter().enumerate() {
            let sx = start_x + (idx as f32) * (shell_w + gap);
            if sx + shell_w > max_shell_x {
                break;
            }
            let sh_id = format!("shell:{}", sh.as_str());
            draw_glass_pill_button(
                canvas,
                ctx,
                header_solid,
                AuraPillSpec {
                    id: &sh_id,
                    role: ElementRole::Chip,
                    label: shell_short_name(sh),
                    icon: None,
                    rect: [sx, btn_y, shell_w, btn_h],
                    focused: ctx.focused_id == Some(sh_id.as_str()),
                    active: sh == ctx.state.active_shell,
                    primary: false,
                    danger: false,
                },
            );
        }
    }

    canvas.end_region();
}

/// Draws AURA's floating frosted shell selector strip (`hub_shells`) on compact/tablet viewports.
fn draw_shell_strip(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    rect: [f32; 4],
    allowed_shells: &[UiShellId],
) {
    canvas.begin_region(RegionKind::Chrome, "hub_shells", rect);
    let gap = 6.0_f32;
    let count = allowed_shells.len();
    let sw = (rect[2] - gap * ((count.saturating_sub(1)) as f32)) / (count as f32);
    for (idx, &sh) in allowed_shells.iter().enumerate() {
        let sx = rect[0] + (idx as f32) * (sw + gap);
        let sh_id = format!("shell:{}", sh.as_str());
        draw_glass_pill_button(
            canvas,
            ctx,
            ctx.palette.bg_canvas,
            AuraPillSpec {
                id: &sh_id,
                role: ElementRole::Chip,
                label: shell_short_name(sh),
                icon: None,
                rect: [sx, rect[1], sw, rect[3]],
                focused: ctx.focused_id == Some(sh_id.as_str()),
                active: sh == ctx.state.active_shell,
                primary: false,
                danger: false,
            },
        );
    }
    canvas.end_region();
}

/// Draws AURA's airy floating pill tab rail (`hub_tabs`) with a smooth GPU spring-animated
/// frosted pearl pill indicator driven by `state.hub_tab_indicator.current`.
fn draw_pill_tab_rail(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    rect: [f32; 4],
    btn_h: f32,
    pad_y: f32,
) {
    canvas.begin_region(RegionKind::Chrome, "hub_tabs", rect);
    let rail_r = (rect[3] * 0.48).clamp(16.0, 26.0);
    let rail_solid = ctx
        .tokens
        .rail_top
        .lerp(ctx.tokens.rail_bot, 0.5)
        .blend_over(ctx.palette.bg_canvas);

    draw_glass_surface(
        canvas,
        rect,
        rail_r,
        ctx.tokens.rail_top,
        ctx.tokens.rail_bot,
        ctx.tokens.border,
        1.0,
        ctx.tokens.specular_alpha / 2,
        Color::rgba(0, 0, 0, if ctx.tokens.dark { 72 } else { 22 }),
    );

    let pad_x = 4.0_f32;
    let seg_gap = 4.0_f32;
    let inner_w = (rect[2] - pad_x * 2.0).max(80.0);
    let tab_w = (inner_w - seg_gap * 3.0) / 4.0;
    let tab_y = rect[1] + pad_y;
    let pill_r = (btn_h * 0.44).clamp(12.0, 22.0);

    // Smooth GPU spring-animated floating pearl pill sliding behind the active tab.
    let tab_pos = if canvas.is_gpu() {
        ctx.state.hub_tab_indicator.current.clamp(0.0, 3.0)
    } else {
        ctx.state.hub.active_tab.index() as f32
    };
    let ind_x = rect[0] + pad_x + tab_pos * (tab_w + seg_gap);
    let ind_rect = [ind_x, tab_y, tab_w, btn_h];
    let ind_top = ctx.tokens.pill_active_top.blend_over(ctx.tokens.pill_top);
    let ind_bot = ctx.tokens.pill_active_bot.blend_over(ctx.tokens.pill_bot);
    let ind_solid = ind_top.lerp(ind_bot, 0.5).blend_over(rail_solid);

    if canvas.is_gpu() {
        canvas.focus_glow(
            ind_rect,
            pill_r,
            8.0,
            PEARL_VIOLET.with_alpha(if ctx.tokens.dark { 104 } else { 58 }),
        );
    }
    draw_glass_surface(
        canvas,
        ind_rect,
        pill_r,
        ind_top,
        ind_bot,
        ctx.tokens.pearl_border,
        1.0,
        ctx.tokens.specular_alpha,
        Color::rgba(0, 0, 0, if ctx.tokens.dark { 78 } else { 28 }),
    );
    // Delicate iridescent underline sheen tucked into the sliding pearl pill.
    let bar_w = (tab_w * 0.42).clamp(24.0, 76.0);
    let bar_x = ind_x + (tab_w - bar_w) * 0.5;
    let bar_y = tab_y + btn_h - 3.0;
    if canvas.is_gpu() {
        canvas.grad_h([bar_x, bar_y, bar_w, 2.2], 1.1, PEARL_ROSE, PEARL_AQUA);
    } else {
        canvas.rounded_rect([bar_x, bar_y, bar_w, 2.0], 1.0, ctx.palette.accent);
    }

    let running_count = ctx
        .state
        .hub
        .sealskin
        .as_ref()
        .map_or(0, |ws| ws.running.len());
    let apps_count = ctx
        .state
        .hub
        .sealskin
        .as_ref()
        .map_or(0, |ws| ws.apps.len());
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

    let font_size: f32 = if btn_h >= 44.0 { 13.0 } else { 12.0 };
    for (idx, (tab_kind, tab_id, label, icon_glyph)) in tabs.into_iter().enumerate() {
        let tx = rect[0] + pad_x + (idx as f32) * (tab_w + seg_gap);
        let seg_rect = [tx, tab_y, tab_w, btn_h];
        let active = ctx.state.hub.active_tab == tab_kind;
        let focused = ctx.focused_id == Some(tab_id);
        let lift = ctx.card_lift(canvas, tab_id);

        if focused {
            if canvas.is_gpu() {
                canvas.focus_glow(
                    seg_rect,
                    pill_r,
                    8.0,
                    ctx.palette.focus_halo.with_alpha(144),
                );
            }
            canvas.outline(seg_rect, pill_r, 2.0, ctx.palette.focus_halo);
        } else if !active && lift > 0.08 && canvas.is_gpu() {
            canvas.rounded_rect(
                seg_rect,
                pill_r,
                Color::rgba(
                    255,
                    255,
                    255,
                    scale_u8(if ctx.tokens.dark { 18 } else { 42 }, lift),
                ),
            );
        }

        let backing = if active { ind_solid } else { rail_solid };
        let ink = if active || focused {
            contrast_ink(backing, ctx.palette)
        } else {
            ctx.palette.text_secondary
        };
        let face = if active || focused {
            Face::Bold
        } else {
            Face::Regular
        };

        canvas.tag_element(
            tab_id,
            ElementRole::Tab,
            label,
            seg_rect,
            focused,
            true,
            Some(ink),
            Some(backing),
        );

        let inner_pad = 8.0_f32;
        let text_avail = (tab_w - inner_pad * 2.0).max(0.0);
        if tab_w >= 96.0 {
            let icon_sz = (font_size + 2.0).min(15.0);
            let icon_gap = 6.0_f32;
            let max_tw = (text_avail - icon_sz - icon_gap).max(0.0);
            let fitted = fit_text_face(face, label, max_tw, font_size);
            let tw = canvas.measure_text_face(face, font_size, &fitted).0;
            let group_w = icon_sz + icon_gap + tw;
            let start_x = tx + (tab_w - group_w) * 0.5;
            let icon_col = if active {
                if ctx.tokens.dark {
                    PEARL_ROSE
                } else {
                    ctx.palette.accent
                }
            } else {
                ink
            };
            canvas.icon(
                [start_x, tab_y + (btn_h - icon_sz) * 0.5, icon_sz, icon_sz],
                icon_sz,
                icon_glyph,
                icon_col,
            );
            let _ = canvas.text_clipped_face(
                [
                    start_x + icon_sz + icon_gap,
                    tab_y + 4.0,
                    tw.min(max_tw).max(1.0),
                    (btn_h - 8.0).max(0.0),
                ],
                font_size,
                face,
                ink,
                TextAlign::Left,
                &fitted,
            );
        } else {
            let fitted = fit_text_face(face, label, text_avail, font_size);
            let _ = canvas.text_clipped_face(
                [
                    tx + inner_pad,
                    tab_y + 4.0,
                    text_avail,
                    (btn_h - 8.0).max(0.0),
                ],
                font_size,
                face,
                ink,
                TextAlign::Center,
                &fitted,
            );
        }
    }

    canvas.end_region();
}

/// Renders AURA's saved Direct Hosts tab with airy rounded-18px frosted glass cards and pearl
/// hover halos.
fn draw_direct_hosts(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, area: [f32; 4]) {
    let btn_h = if ctx.metrics.touch {
        TOUCH_HIT_PX
    } else {
        38.0
    };
    let card_solid = ctx.tokens.card_solid(ctx.palette.bg_canvas);

    if ctx.state.hub.saved_hosts.is_empty() {
        draw_glass_surface(
            canvas,
            area,
            CARD_RADIUS,
            ctx.tokens.card_top,
            ctx.tokens.card_bot,
            ctx.tokens.border,
            1.0,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        let med_rect = [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0];
        let (ifg, ibg, iborder) = tinted_badge_colors(ctx.palette.accent, card_solid, ctx.palette);
        canvas.rounded_rect(med_rect, 16.0, ibg);
        canvas.outline(med_rect, 16.0, 1.0, iborder);
        canvas.icon(med_rect, 16.0, icons::ui::PLUG, ifg);

        let title_w = (inner_w - 42.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x + 42.0, area[1] + 20.0, title_w, 24.0],
            15.5,
            Face::Bold,
            ctx.palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::Bold, "No Saved Direct Hosts", title_w, 15.5),
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 54.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Pair a Selkies server to save direct WebRTC or WebSockets endpoints.",
                inner_w,
                13.0,
            ),
        );
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
                id: "modal:pair",
                role: ElementRole::Button,
                label: "Pair Host",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 84.0, 160.0, btn_h],
                focused: ctx.focused_id == Some("modal:pair"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    }

    let mut grid_y = area[1];
    if area[3] >= 190.0 {
        let count_tag = format!("{} SAVED", ctx.state.hub.saved_hosts.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 4.0, grid_y, (area[2] - 8.0).max(0.0), 18.0],
            "DIRECT SELKIES HOSTS",
            Some((&count_tag, ctx.palette.text_muted)),
            ctx.palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    let gap = if ctx.metrics.is_compact() { 10.0 } else { 16.0 };
    let cols: usize = if area[2] >= 620.0 { 2 } else { 1 };
    let col_w = (area[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if avail_h < 220.0 { 96.0 } else { 116.0 };
    let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    let max_cards = max_rows.saturating_mul(cols);

    for (idx, host) in ctx.state.hub.saved_hosts.iter().take(max_cards).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = area[0] + (col as f32) * (col_w + gap);
        let y = grid_y + (row as f32) * (card_h + gap);
        if y + card_h > area[1] + area[3] + 0.5 {
            break;
        }
        let rect = [x, y, col_w, card_h];
        let action_id = format!("hub:connect:{}", host.id);
        let is_focused = ctx.focused_id == Some(action_id.as_str());
        let lift = ctx.card_lift(canvas, &action_id);

        let fill_top = if is_focused {
            ctx.tokens.pill_active_top.blend_over(ctx.tokens.card_top)
        } else {
            ctx.tokens.card_top.lerp(Color::WHITE, lift * 0.08)
        };
        let fill_bot = if is_focused {
            ctx.tokens.pill_active_bot.blend_over(ctx.tokens.card_bot)
        } else {
            ctx.tokens.card_bot.lerp(Color::WHITE, lift * 0.04)
        };
        let bg_solid = fill_top
            .lerp(fill_bot, 0.5)
            .blend_over(ctx.palette.bg_canvas);
        let ink = contrast_ink(bg_solid, ctx.palette);

        if canvas.is_gpu() && (is_focused || lift > 0.05) {
            let glow_col = if is_focused { PEARL_ROSE } else { PEARL_VIOLET };
            let glow_a = if is_focused { 148 } else { scale_u8(102, lift) };
            canvas.focus_glow(
                rect,
                CARD_RADIUS,
                12.0 + lift * 5.0,
                glow_col.with_alpha(glow_a),
            );
        }

        draw_glass_surface(
            canvas,
            rect,
            CARD_RADIUS,
            fill_top,
            fill_bot,
            if is_focused {
                ctx.palette.focus_halo
            } else if lift > 0.2 {
                ctx.tokens.pearl_border
            } else {
                ctx.tokens.border
            },
            if is_focused { 2.0 } else { 1.0 },
            if is_focused || lift > 0.2 {
                ctx.tokens.specular_alpha.saturating_add(24)
            } else {
                ctx.tokens.specular_alpha
            },
            ctx.tokens.shadow,
        );

        canvas.tag_element(
            &action_id,
            ElementRole::Card,
            &host.name,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg_solid),
        );

        let pad_x = 16.0_f32;
        let top_y = y + 14.0;
        let badge_h = 20.0_f32;
        let (tr_label, tr_tint) = match host.transport {
            TransportKind::WebSockets => ("WS", ctx.palette.focus_halo),
            TransportKind::WebRtc => ("WEBRTC", ctx.palette.success),
        };
        let tr_w = badge_pill_width(canvas, tr_label, badge_h);
        let tls_w = if host.tls_fingerprint.is_some() && col_w >= 340.0 {
            badge_pill_width(canvas, "TLS PINNED", badge_h)
        } else {
            0.0
        };

        let mut badge_right = x + col_w - pad_x;
        if tls_w > 0.0 {
            badge_right -= tls_w;
            let (fg, bbg, border) = tinted_badge_colors(ctx.palette.success, bg_solid, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [badge_right, top_y + 3.0, tls_w, badge_h],
                "TLS PINNED",
                fg,
                bbg,
                border,
            );
            badge_right -= 6.0;
        }
        badge_right -= tr_w;
        let (tfg, tbg, tborder) = tinted_badge_colors(tr_tint, bg_solid, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_right, top_y + 3.0, tr_w, badge_h],
            tr_label,
            tfg,
            tbg,
            tborder,
        );

        // Circular frosted host medallion.
        let med_sz = 30.0_f32;
        let med_rect = [x + pad_x, top_y, med_sz, med_sz];
        let (ifg, ibg, iborder) = tinted_badge_colors(tr_tint, bg_solid, ctx.palette);
        canvas.rounded_rect(med_rect, med_sz * 0.5, ibg);
        canvas.outline(med_rect, med_sz * 0.5, 1.0, iborder);
        canvas.icon(med_rect, 15.0, icons::ui::MONITOR, ifg);

        let title_x = x + pad_x + med_sz + 10.0;
        let title_w = (badge_right - title_x - 8.0).max(32.0);
        let _ = canvas.text_clipped_face(
            [title_x, top_y + 2.0, title_w, 24.0],
            15.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fit_text_face(Face::Bold, &host.name, title_w, 15.0),
        );

        let url_y = top_y + 34.0;
        let url_w = (col_w - pad_x * 2.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x, url_y, url_w, 18.0],
            12.0,
            Face::Mono,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text_face(Face::Mono, &host.url, url_w, 12.0),
        );

        let foot_y = y + card_h - 26.0;
        let (foot_icon, foot_col, status_str) = if host.tls_fingerprint.is_some() {
            (
                icons::ui::SHIELD,
                ctx.palette.success,
                "TLS pinned certificate",
            )
        } else {
            (
                icons::ui::PLUG,
                ctx.palette.text_muted,
                "Direct Selkies host",
            )
        };
        canvas.icon(
            [x + pad_x, foot_y + 1.0, 14.0, 14.0],
            13.0,
            foot_icon,
            foot_col,
        );

        let show_cta = col_w >= 260.0;
        let cta_w = if show_cta { 74.0 } else { 0.0 };
        let status_w = (col_w - pad_x * 2.0 - 20.0 - cta_w).max(20.0);
        let _ = canvas.text_clipped_face(
            [x + pad_x + 20.0, foot_y, status_w, 16.0],
            11.0,
            Face::Regular,
            ctx.palette.text_muted,
            TextAlign::Left,
            &fit_text(status_str, status_w, 11.0),
        );

        if show_cta {
            let cta_x = x + col_w - pad_x - cta_w;
            let cta_col = if is_focused {
                ink
            } else if ctx.tokens.dark {
                PEARL_ROSE
            } else {
                ctx.palette.accent
            };
            let _ = canvas.text_clipped_face(
                [cta_x, foot_y, cta_w - 14.0, 16.0],
                10.5,
                Face::MonoBold,
                cta_col,
                TextAlign::Right,
                "CONNECT",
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

/// Draws an iridescent violet -> rose -> aqua progress track inside AURA's frosted glass cards.
fn draw_aurora_progress_bar(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, track: [f32; 4], pct: u8) {
    let r = track[3] * 0.5;
    canvas.rounded_rect(track, r, ctx.tokens.recessed);
    let frac = f32::from(pct.min(100)) / 100.0;
    let fill_w = (track[2] * frac).max(6.0).min(track[2]);
    let fill_rect = [track[0], track[1], fill_w, track[3]];
    if canvas.is_gpu() {
        let (l_col, r_col) = if ctx.tokens.dark {
            (PEARL_VIOLET, PEARL_AQUA)
        } else {
            (ctx.palette.focus_halo, ctx.palette.accent)
        };
        canvas.focus_glow(fill_rect, r, 5.0, l_col.with_alpha(96));
        canvas.grad_h(fill_rect, r, l_col, r_col);
    } else {
        canvas.rounded_rect(fill_rect, r, ctx.palette.accent);
    }
}

/// Draws an elevated frosted pearl medallion pedestal framing `draw_app_logo_or_badge`.
fn draw_pearl_logo_medallion(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    card_bg: Color,
    app: &SealSkinAppCard,
    medallion_rect: [f32; 4],
    lifted: f32,
) {
    let outer_r = (medallion_rect[3] * 0.30).clamp(10.0, 16.0);
    if canvas.is_gpu() {
        let cx = medallion_rect[0] + medallion_rect[2] * 0.5;
        let cy = medallion_rect[1] + medallion_rect[3] * 0.5;
        let aura_col = if app.running_count > 0 {
            PEARL_AQUA
        } else if app.url_support {
            PEARL_ROSE
        } else {
            PEARL_VIOLET
        };
        let aura_a = scale_u8(if ctx.tokens.dark { 46 } else { 26 }, 0.65 + lifted * 0.35);
        canvas.radial_glow(
            [cx, cy],
            medallion_rect[2] * 0.85,
            aura_col.with_alpha(aura_a),
        );
    }

    let ped_top = if ctx.tokens.dark {
        Color::rgba(255, 255, 255, 24).blend_over(card_bg)
    } else {
        Color::WHITE
    };
    let ped_bot = if ctx.tokens.dark {
        Color::rgba(194, 176, 248, 16).blend_over(card_bg)
    } else {
        Color::hex(0xeaf0fb)
    };
    draw_glass_surface(
        canvas,
        medallion_rect,
        outer_r,
        ped_top,
        ped_bot,
        if lifted > 0.2 {
            ctx.tokens.pearl_border
        } else {
            ctx.tokens.border
        },
        1.0,
        if ctx.tokens.dark { 58 } else { 188 },
        Color::rgba(0, 0, 0, if ctx.tokens.dark { 82 } else { 28 }),
    );

    let inset = 5.0_f32;
    let logo_rect = [
        medallion_rect[0] + inset,
        medallion_rect[1] + inset,
        (medallion_rect[2] - inset * 2.0).max(16.0),
        (medallion_rect[3] - inset * 2.0).max(16.0),
    ];
    draw_app_logo_or_badge(
        canvas,
        ctx.state,
        ctx.palette,
        UiShellId::Aura,
        ped_bot,
        app,
        logo_rect,
    );
}

/// Renders AURA's SealSkin Application Catalog with frosted glass search capsule, iridescent
/// launch progress bar, and soft rounded-18px frosted glass app cards featuring centered/elevated
/// app logo medallions and pearl hover halos.
fn draw_sealskin_apps(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, area: [f32; 4]) {
    let btn_h = if ctx.metrics.touch {
        TOUCH_HIT_PX
    } else {
        38.0
    };
    let card_solid = ctx.tokens.card_solid(ctx.palette.bg_canvas);

    let Some(ws) = ctx.state.hub.sealskin.as_ref() else {
        draw_glass_surface(
            canvas,
            area,
            CARD_RADIUS,
            ctx.tokens.card_top,
            ctx.tokens.card_bot,
            ctx.tokens.border,
            1.0,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );
        let pad_x = 18.0_f32;
        let inner_w = (area[2] - pad_x * 2.0).max(0.0);
        let med_rect = [area[0] + pad_x, area[1] + 16.0, 32.0, 32.0];
        let (ifg, ibg, iborder) =
            tinted_badge_colors(ctx.palette.focus_halo, card_solid, ctx.palette);
        canvas.rounded_rect(med_rect, 16.0, ibg);
        canvas.outline(med_rect, 16.0, 1.0, iborder);
        canvas.icon(med_rect, 16.0, icons::ui::GRID, ifg);

        let title_w = (inner_w - 42.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x + 42.0, area[1] + 20.0, title_w, 24.0],
            15.5,
            Face::Bold,
            ctx.palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::Bold, "No SealSkin Workspace Linked", title_w, 15.5),
        );
        let _ = canvas.text_clipped_face(
            [area[0] + pad_x, area[1] + 54.0, inner_w, 20.0],
            13.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Open Pair to link an Application Key or Key-File E2EE v2 credential.",
                inner_w,
                13.0,
            ),
        );
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
                id: "hub:tab:3",
                role: ElementRole::Button,
                label: "Open Pair",
                icon: Some(icons::ui::QR),
                rect: [area[0] + pad_x, area[1] + 84.0, 160.0, btn_h],
                focused: ctx.focused_id == Some("hub:tab:3"),
                active: false,
                primary: true,
                danger: false,
            },
        );
        return;
    };

    let mut grid_y = area[1];
    let grid_gap = if ctx.metrics.is_compact() { 10.0 } else { 16.0 };
    let cols: usize = if area[2] >= 960.0 {
        3
    } else if area[2] >= 580.0 {
        2
    } else {
        1
    };

    // 1. Frosted Glass Search / Quick Launch URL Capsule (`hub:search`).
    let search_h = if ctx.metrics.touch { 46.0 } else { 38.0 };
    if area[3] >= search_h + 90.0 {
        let query = ctx.state.hub.search_query.as_str();
        let has_query = !query.is_empty();
        let is_url_query = looks_like_url(query);
        let clear_w = if has_query {
            if ctx.metrics.touch { 46.0 } else { 38.0 }
        } else {
            0.0
        };
        let search_gap = if has_query { 6.0 } else { 0.0 };
        // Align search capsule to column 0 width on multi-column grids for clean 4-way D-pad nav.
        let search_slot_w = if cols >= 2 {
            let col0_w = (area[2] - grid_gap * ((cols - 1) as f32)) / (cols as f32);
            (col0_w - 4.0).clamp(200.0, 440.0).min(area[2])
        } else {
            area[2]
        };
        let input_w = (search_slot_w - clear_w - search_gap).max(80.0);
        let input_rect = [area[0], grid_y, input_w, search_h];
        let search_focused = ctx.focused_id == Some("hub:search");
        let input_r = search_h * 0.5;
        let input_solid = ctx.tokens.pill_solid(ctx.palette.bg_canvas);
        let input_ink = contrast_ink(input_solid, ctx.palette);

        if canvas.is_gpu() && search_focused {
            canvas.focus_glow(
                input_rect,
                input_r,
                9.0,
                ctx.palette.focus_halo.with_alpha(140),
            );
        }
        draw_glass_surface(
            canvas,
            input_rect,
            input_r,
            ctx.tokens.pill_top,
            ctx.tokens.pill_bot,
            if search_focused {
                ctx.palette.focus_halo
            } else if is_url_query {
                ctx.palette.success
            } else {
                ctx.tokens.border
            },
            if search_focused { 2.0 } else { 1.0 },
            ctx.tokens.specular_alpha / 2,
            Color::rgba(0, 0, 0, if ctx.tokens.dark { 52 } else { 18 }),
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
            Some(input_solid),
        );

        let icon_x = input_rect[0] + 14.0;
        canvas.icon(
            [icon_x, input_rect[1] + (search_h - 16.0) * 0.5, 16.0, 16.0],
            14.0,
            if is_url_query {
                icons::ui::PLUG
            } else {
                icons::ui::SEARCH
            },
            if is_url_query {
                ctx.palette.success
            } else if search_focused {
                ctx.palette.accent
            } else {
                ctx.palette.text_muted
            },
        );

        let url_pill_w = if is_url_query && input_w >= 260.0 {
            badge_pill_width(canvas, "URL", 20.0)
        } else {
            0.0
        };
        if url_pill_w > 0.0 {
            let (fg, bbg, border) =
                tinted_badge_colors(ctx.palette.success, input_solid, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [
                    input_rect[0] + input_w - 12.0 - url_pill_w,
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
            - 48.0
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
            ctx.palette.text_muted
        };
        let display_face = if is_url_query {
            Face::Mono
        } else {
            Face::Regular
        };
        let _ = canvas.text_clipped_face(
            [text_x, input_rect[1] + 4.0, text_w, search_h - 8.0],
            12.5,
            display_face,
            display_col,
            TextAlign::Left,
            &fit_text_face(display_face, display_str, text_w, 12.5),
        );

        if has_query {
            let clear_rect = [
                input_rect[0] + input_w + search_gap,
                grid_y,
                clear_w,
                search_h,
            ];
            draw_glass_pill_button(
                canvas,
                ctx,
                ctx.palette.bg_canvas,
                AuraPillSpec {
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

        // Right-aligned SealSkin server & auth pill on multi-column headers.
        let meta_x = area[0] + search_slot_w + 12.0;
        let meta_w = (area[0] + area[2] - meta_x).max(0.0);
        if meta_w >= 120.0 {
            let auth_tag = match ws.auth_kind {
                SealSkinAuthKind::ApplicationKey => "APP KEY",
                SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
            };
            let auth_w = badge_pill_width(canvas, auth_tag, 22.0);
            let auth_x = area[0] + area[2] - auth_w;
            let (bfg, bbg, bborder) =
                tinted_badge_colors(ctx.palette.focus_halo, ctx.palette.bg_canvas, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [auth_x, grid_y + (search_h - 22.0) * 0.5, auth_w, 22.0],
                auth_tag,
                bfg,
                bbg,
                bborder,
            );
            let url_w = (auth_x - meta_x - 10.0).max(0.0);
            if url_w >= 64.0 {
                let _ = canvas.text_clipped_face(
                    [meta_x, grid_y + 4.0, url_w, search_h - 8.0],
                    11.0,
                    Face::Mono,
                    ctx.palette.text_muted,
                    TextAlign::Right,
                    &fit_text_face(Face::Mono, &ws.server_url, url_w, 11.0),
                );
            }
        }

        grid_y += search_h + if ctx.metrics.height <= 420 { 8.0 } else { 12.0 };
    }

    // 2. Iridescent frosted launch progress banner when a container is starting.
    if let Some(launch) = ws.active_launch.as_ref()
        && area[1] + area[3] - grid_y >= 144.0
    {
        let banner_h = 52.0_f32;
        let banner = [area[0], grid_y, area[2], banner_h];
        draw_glass_surface(
            canvas,
            banner,
            16.0,
            ctx.tokens.pill_active_top.blend_over(ctx.tokens.card_top),
            ctx.tokens.card_bot,
            ctx.tokens.pearl_border,
            1.0,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );

        canvas.icon(
            [area[0] + 14.0, grid_y + 9.0, 16.0, 16.0],
            14.0,
            icons::ui::PLAY,
            ctx.palette.accent,
        );
        let pct_str = format!("{}%", launch.pct.min(100));
        let pct_w = 46.0_f32;
        let label = format!("Launching {}: {}", launch.app_name, launch.stage);
        let label_w = (area[2] - 44.0 - pct_w).max(0.0);
        let _ = canvas.text_clipped_face(
            [area[0] + 36.0, grid_y + 7.0, label_w, 18.0],
            12.0,
            Face::Bold,
            ctx.palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::Bold, &label, label_w, 12.0),
        );
        let _ = canvas.text_clipped_face(
            [area[0] + area[2] - 14.0 - pct_w, grid_y + 7.0, pct_w, 18.0],
            12.0,
            Face::MonoBold,
            ctx.palette.accent,
            TextAlign::Right,
            &pct_str,
        );
        draw_aurora_progress_bar(
            canvas,
            ctx,
            [
                area[0] + 14.0,
                grid_y + 33.0,
                (area[2] - 28.0).max(10.0),
                8.0,
            ],
            launch.pct,
        );
        grid_y += banner_h + 12.0;
    }

    let (filtered_apps, url_filtered) = filter_sealskin_apps(&ws.apps, &ctx.state.hub.search_query);

    let avail_after_banner = (area[1] + area[3] - grid_y).max(0.0);
    if avail_after_banner >= 150.0 {
        let auth_tag = match ws.auth_kind {
            SealSkinAuthKind::ApplicationKey => "APP KEY",
            SealSkinAuthKind::KeyFileE2eeV2 => "E2EE V2",
        };
        let header_title = if url_filtered {
            "URL-CAPABLE SEALSKIN APPS"
        } else {
            "SEALSKIN APPLICATION CATALOG"
        };
        ui_kit::section_kicker(
            canvas,
            [area[0] + 4.0, grid_y, (area[2] - 8.0).max(0.0), 18.0],
            header_title,
            Some((auth_tag, ctx.palette.focus_halo)),
            ctx.palette.text_muted,
        );
        grid_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - grid_y).max(0.0);
    if filtered_apps.is_empty() {
        let empty_rect = [area[0], grid_y, area[2], avail_h.clamp(60.0, 128.0)];
        draw_glass_surface(
            canvas,
            empty_rect,
            CARD_RADIUS,
            ctx.tokens.card_top,
            ctx.tokens.card_bot,
            ctx.tokens.border,
            1.0,
            ctx.tokens.specular_alpha,
            Color::TRANSPARENT,
        );
        let msg = if ctx.state.hub.search_query.trim().is_empty() {
            "No applications published in this SealSkin catalog yet."
        } else {
            "No applications match your current filter."
        };
        let tw = (empty_rect[2] - 32.0).max(20.0);
        let _ = canvas.text_clipped_face(
            [empty_rect[0] + 16.0, empty_rect[1] + 18.0, tw, 22.0],
            13.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(msg, tw, 13.0),
        );
        return;
    }

    let col_w = (area[2] - grid_gap * ((cols - 1) as f32)) / (cols as f32);
    // Use AURA's signature elevated centered-medallion cards when height permits, adapting cleanly
    // to horizontal frosted medallion cards on short landscape viewports.
    let elevated_medallion_cards = avail_h >= 164.0 && col_w >= 210.0;
    let card_h = if elevated_medallion_cards {
        avail_h.clamp(154.0, 168.0)
    } else {
        avail_h.clamp(84.0, 104.0)
    };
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
        let rect = [x, y, col_w, card_h];
        let action_id = format!("hub:launch:{}", app.id);
        let is_focused = ctx.focused_id == Some(action_id.as_str());
        let lift = ctx.card_lift(canvas, &action_id);
        let card_launch = ws
            .active_launch
            .as_ref()
            .filter(|l| l.app_name.eq_ignore_ascii_case(&app.name));

        let fill_top = if is_focused {
            ctx.tokens.pill_active_top.blend_over(ctx.tokens.card_top)
        } else {
            ctx.tokens.card_top.lerp(Color::WHITE, lift * 0.09)
        };
        let fill_bot = if is_focused {
            ctx.tokens.pill_active_bot.blend_over(ctx.tokens.card_bot)
        } else {
            ctx.tokens.card_bot.lerp(Color::WHITE, lift * 0.04)
        };
        let bg_solid = fill_top
            .lerp(fill_bot, 0.5)
            .blend_over(ctx.palette.bg_canvas);
        let ink = contrast_ink(bg_solid, ctx.palette);

        if canvas.is_gpu() && (is_focused || lift > 0.05) {
            let glow_col = if app.running_count > 0 {
                PEARL_AQUA
            } else if is_focused {
                PEARL_ROSE
            } else {
                PEARL_VIOLET
            };
            let glow_a = if is_focused { 154 } else { scale_u8(112, lift) };
            canvas.focus_glow(
                rect,
                CARD_RADIUS,
                13.0 + lift * 5.0,
                glow_col.with_alpha(glow_a),
            );
        }

        draw_glass_surface(
            canvas,
            rect,
            CARD_RADIUS,
            fill_top,
            fill_bot,
            if is_focused {
                ctx.palette.focus_halo
            } else if card_launch.is_some() || lift > 0.2 {
                ctx.tokens.pearl_border
            } else {
                ctx.tokens.border
            },
            if is_focused { 2.0 } else { 1.0 },
            if is_focused || lift > 0.2 {
                ctx.tokens.specular_alpha.saturating_add(26)
            } else {
                ctx.tokens.specular_alpha
            },
            ctx.tokens.shadow,
        );

        canvas.tag_element(
            &action_id,
            ElementRole::Card,
            &app.name,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg_solid),
        );

        if elevated_medallion_cards {
            draw_app_card_centered_medallion(
                canvas,
                ctx,
                rect,
                app,
                bg_solid,
                ink,
                is_focused,
                lift,
                card_launch.map(|l| l.pct),
            );
        } else {
            draw_app_card_compact_horizontal(
                canvas,
                ctx,
                rect,
                app,
                bg_solid,
                ink,
                is_focused,
                lift,
                card_launch.map(|l| l.pct),
            );
        }
    }
}

/// Paints AURA's signature centered/elevated logo medallion SealSkin app card layout.
#[expect(
    clippy::too_many_arguments,
    reason = "app card content painter passes canvas, context, card bounds, app metadata, composited colors, state flags, and optional launch percent"
)]
fn draw_app_card_centered_medallion(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    rect: [f32; 4],
    app: &SealSkinAppCard,
    bg_solid: Color,
    ink: Color,
    is_focused: bool,
    lift: f32,
    launch_pct: Option<u8>,
) {
    let [x, y, col_w, card_h] = rect;
    let pad_x = 14.0_f32;

    // Top-right status pill (`N LIVE` in aqua or subtle `READY`).
    let status_lbl = if app.running_count > 0 {
        format!("{} LIVE", app.running_count)
    } else {
        "READY".to_owned()
    };
    let pill_h = 20.0_f32;
    let pill_w = badge_pill_width(canvas, &status_lbl, pill_h);
    if col_w >= 190.0 {
        let px = x + col_w - pad_x - pill_w;
        let py = y + 12.0;
        if app.running_count > 0 {
            let (bfg, bbg, bborder) =
                tinted_badge_colors(ctx.palette.success, bg_solid, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [px, py, pill_w, pill_h],
                &status_lbl,
                bfg,
                bbg,
                bborder,
            );
        } else {
            let bbg = ctx.tokens.pill_solid(bg_solid);
            ui_kit::badge_pill(
                canvas,
                [px, py, pill_w, pill_h],
                &status_lbl,
                ctx.palette.text_secondary,
                bbg,
                ctx.tokens.border,
            );
        }
    }

    // Centered floating frosted pearl logo medallion.
    let med_sz = 52.0_f32;
    let med_rect = [x + (col_w - med_sz) * 0.5, y + 14.0, med_sz, med_sz];
    draw_pearl_logo_medallion(canvas, ctx, bg_solid, app, med_rect, lift);

    // Centered bold app name + muted category below medallion.
    let text_w = (col_w - pad_x * 2.0).max(24.0);
    let name_y = y + 72.0;
    let _ = canvas.text_clipped_face(
        [x + pad_x, name_y, text_w, 22.0],
        15.0,
        Face::Bold,
        ink,
        TextAlign::Center,
        &fit_text_face(Face::Bold, &app.name, text_w, 15.0),
    );
    let _ = canvas.text_clipped_face(
        [x + pad_x, name_y + 22.0, text_w, 16.0],
        11.5,
        Face::Regular,
        ctx.palette.text_secondary,
        TextAlign::Center,
        &fit_text(&app.category, text_w, 11.5),
    );

    // Bottom capability chips or inline aurora launch bar.
    if let Some(pct) = launch_pct {
        let track = [
            x + pad_x,
            y + card_h - 19.0,
            (col_w - pad_x * 2.0).max(20.0),
            7.0,
        ];
        draw_aurora_progress_bar(canvas, ctx, track, pct);
    } else {
        let chip_y = y + card_h - 29.0;
        let chip_h = 18.0_f32;
        let mut chip_x = x + pad_x;
        let chip_limit = x + col_w - pad_x - 24.0;
        let mut chips: Vec<(&str, Color)> = Vec::with_capacity(2);
        if app.nvidia_support || app.dri3_support {
            chips.push(("GPU", ctx.palette.success));
        }
        if app.url_support {
            chips.push(("URL", ctx.palette.accent));
        }
        for (label, tint) in chips {
            let cw = badge_pill_width(canvas, label, chip_h);
            if chip_x + cw > chip_limit {
                break;
            }
            let (fg, cbg, border) = tinted_badge_colors(tint, bg_solid, ctx.palette);
            ui_kit::badge_pill(canvas, [chip_x, chip_y, cw, chip_h], label, fg, cbg, border);
            chip_x += cw + 5.0;
        }
        let play_col = if is_focused {
            ink
        } else if ctx.tokens.dark {
            PEARL_ROSE
        } else {
            ctx.palette.accent
        };
        canvas.icon(
            [x + col_w - pad_x - 16.0, chip_y + 2.0, 14.0, 14.0],
            13.0,
            icons::ui::PLAY,
            play_col,
        );
    }
}

/// Paints a compact horizontal frosted-medallion SealSkin app card for short landscape viewports.
#[expect(
    clippy::too_many_arguments,
    reason = "compact app card helper mirrors centered medallion parameters for short viewports"
)]
fn draw_app_card_compact_horizontal(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    rect: [f32; 4],
    app: &SealSkinAppCard,
    bg_solid: Color,
    ink: Color,
    is_focused: bool,
    lift: f32,
    launch_pct: Option<u8>,
) {
    let [x, y, col_w, card_h] = rect;
    let pad_x = 12.0_f32;
    let top_y = y + 10.0;
    let med_sz = if card_h >= 96.0 { 42.0 } else { 36.0 };
    draw_pearl_logo_medallion(
        canvas,
        ctx,
        bg_solid,
        app,
        [x + pad_x, top_y, med_sz, med_sz],
        lift,
    );

    let status_lbl = if app.running_count > 0 {
        format!("{} LIVE", app.running_count)
    } else {
        "READY".to_owned()
    };
    let badge_h = 18.0_f32;
    let mut right_cursor = x + col_w - pad_x;
    if col_w >= 220.0 {
        let bw = badge_pill_width(canvas, &status_lbl, badge_h);
        right_cursor -= bw;
        if app.running_count > 0 {
            let (bfg, bbg, bborder) =
                tinted_badge_colors(ctx.palette.success, bg_solid, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [right_cursor, top_y + 1.0, bw, badge_h],
                &status_lbl,
                bfg,
                bbg,
                bborder,
            );
        } else {
            let bbg = ctx.tokens.pill_solid(bg_solid);
            ui_kit::badge_pill(
                canvas,
                [right_cursor, top_y + 1.0, bw, badge_h],
                &status_lbl,
                ctx.palette.text_secondary,
                bbg,
                ctx.tokens.border,
            );
        }
        right_cursor -= 6.0;
    }

    let title_x = x + pad_x + med_sz + 10.0;
    let title_w = (right_cursor - title_x).max(24.0);
    let _ = canvas.text_clipped_face(
        [title_x, top_y, title_w, 20.0],
        14.0,
        Face::Bold,
        ink,
        TextAlign::Left,
        &fit_text_face(Face::Bold, &app.name, title_w, 14.0),
    );
    let cat_w = (x + col_w - pad_x - title_x).max(24.0);
    let _ = canvas.text_clipped_face(
        [title_x, top_y + 20.0, cat_w, 16.0],
        11.0,
        Face::Regular,
        ctx.palette.text_secondary,
        TextAlign::Left,
        &fit_text(&app.category, cat_w, 11.0),
    );

    if let Some(pct) = launch_pct {
        draw_aurora_progress_bar(
            canvas,
            ctx,
            [
                x + pad_x,
                y + card_h - 16.0,
                (col_w - pad_x * 2.0).max(20.0),
                6.0,
            ],
            pct,
        );
    } else {
        let chip_y = y + card_h - 24.0;
        let chip_h = 16.0_f32;
        let mut chip_x = x + pad_x;
        let chip_limit = x + col_w - pad_x - 20.0;
        if app.nvidia_support || app.dri3_support {
            let cw = badge_pill_width(canvas, "GPU", chip_h);
            if chip_x + cw <= chip_limit {
                let (fg, cbg, border) =
                    tinted_badge_colors(ctx.palette.success, bg_solid, ctx.palette);
                ui_kit::badge_pill(canvas, [chip_x, chip_y, cw, chip_h], "GPU", fg, cbg, border);
                chip_x += cw + 5.0;
            }
        }
        if app.url_support {
            let cw = badge_pill_width(canvas, "URL", chip_h);
            if chip_x + cw <= chip_limit {
                let (fg, cbg, border) =
                    tinted_badge_colors(ctx.palette.accent, bg_solid, ctx.palette);
                ui_kit::badge_pill(canvas, [chip_x, chip_y, cw, chip_h], "URL", fg, cbg, border);
            }
        }
        canvas.icon(
            [x + col_w - pad_x - 14.0, chip_y + 1.0, 14.0, 14.0],
            12.5,
            icons::ui::PLAY,
            if is_focused { ink } else { ctx.palette.accent },
        );
    }
}

/// Renders AURA's Running Sessions tab with an airy live background banner and floating glass
/// 16:9 live session preview cards featuring luminous bottom glass overlay bars and soft
/// `[Resume]` / `[Stop]` glass pills.
fn draw_running_sessions(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, area: [f32; 4]) {
    let btn_h = if ctx.metrics.touch {
        TOUCH_HIT_PX
    } else {
        34.0
    };
    let card_solid = ctx.tokens.card_solid(ctx.palette.bg_canvas);
    let connected = matches!(
        ctx.state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    );
    let running = ctx
        .state
        .hub
        .sealskin
        .as_ref()
        .map(|ws| ws.running.as_slice())
        .unwrap_or(&[]);

    let mut cursor_y = area[1];

    // Airy floating glass active background session capsule banner.
    let banner_h = btn_h + 18.0;
    if connected && area[3] >= banner_h + 150.0 {
        let banner_rect = [area[0], cursor_y, area[2], banner_h];
        let banner_top = ctx
            .palette
            .success
            .with_alpha(if ctx.tokens.dark { 28 } else { 22 })
            .blend_over(ctx.tokens.card_top);
        let banner_bot = ctx.tokens.card_bot;
        let banner_solid = banner_top
            .lerp(banner_bot, 0.5)
            .blend_over(ctx.palette.bg_canvas);

        if canvas.is_gpu() {
            canvas.focus_glow(
                banner_rect,
                CARD_RADIUS,
                10.0,
                PEARL_AQUA.with_alpha(if ctx.tokens.dark { 58 } else { 34 }),
            );
        }
        draw_glass_surface(
            canvas,
            banner_rect,
            CARD_RADIUS,
            banner_top,
            banner_bot,
            ctx.palette.success.with_alpha(152),
            1.2,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );

        let resume_w = if ctx.metrics.is_compact() {
            114.0
        } else {
            154.0
        };
        let resume_x = banner_rect[0] + banner_rect[2] - 12.0 - resume_w;
        let resume_y = banner_rect[1] + (banner_h - btn_h) * 0.5;
        draw_glass_pill_button(
            canvas,
            ctx,
            banner_solid,
            AuraPillSpec {
                id: "hub:resume_session",
                role: ElementRole::Button,
                label: if ctx.metrics.is_compact() {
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

        draw_live_led_dot(
            canvas,
            [banner_rect[0] + 22.0, banner_rect[1] + banner_h * 0.5],
            ctx.tokens.emerald,
            ctx.state,
        );
        let text_x = banner_rect[0] + 38.0;
        let text_w = (resume_x - text_x - 10.0).max(32.0);
        let title_ink = contrast_ink(banner_solid, ctx.palette);
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 9.0, text_w, 18.0],
            13.5,
            Face::Bold,
            title_ink,
            TextAlign::Left,
            &fit_text_face(
                Face::Bold,
                "Active Session Live in Background",
                text_w,
                13.5,
            ),
        );
        let _ = canvas.text_clipped_face(
            [text_x, banner_rect[1] + 28.0, text_w, 16.0],
            11.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Stream stays connected while you manage sessions or launch apps.",
                text_w,
                11.0,
            ),
        );
        cursor_y += banner_h + 12.0;
    }

    if running.is_empty() {
        let empty_h = (area[1] + area[3] - cursor_y).max(60.0);
        let empty_rect = [area[0], cursor_y, area[2], empty_h];
        draw_glass_surface(
            canvas,
            empty_rect,
            CARD_RADIUS,
            ctx.tokens.card_top,
            ctx.tokens.card_bot,
            ctx.tokens.border,
            1.0,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );
        let pad_x = 18.0_f32;
        let inner_w = (empty_rect[2] - pad_x * 2.0).max(0.0);
        canvas.icon(
            [empty_rect[0] + pad_x, empty_rect[1] + 18.0, 18.0, 18.0],
            16.0,
            icons::ui::MONITOR,
            ctx.palette.text_muted,
        );
        let _ = canvas.text_clipped_face(
            [
                empty_rect[0] + pad_x + 26.0,
                empty_rect[1] + 17.0,
                (inner_w - 26.0).max(0.0),
                22.0,
            ],
            13.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "No active SealSkin sessions running.",
                (inner_w - 26.0).max(0.0),
                13.0,
            ),
        );
        return;
    }

    let remaining_h = (area[1] + area[3] - cursor_y).max(0.0);
    if remaining_h >= 170.0 {
        let count_tag = format!("{} ACTIVE", running.len());
        ui_kit::section_kicker(
            canvas,
            [area[0] + 4.0, cursor_y, (area[2] - 8.0).max(0.0), 18.0],
            "RUNNING SEALSKIN SESSIONS",
            Some((&count_tag, ctx.palette.success)),
            ctx.palette.text_muted,
        );
        cursor_y += 24.0;
    }

    let avail_h = (area[1] + area[3] - cursor_y).max(0.0);
    let gap = if ctx.metrics.is_compact() { 10.0 } else { 16.0 };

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
        let ideal_preview_h = ((col_w - 18.0) * 9.0 / 16.0).clamp(100.0, 192.0);
        let max_card_h = avail_h.min(ideal_preview_h + foot_h + 14.0);
        let preview_h = (max_card_h - foot_h - 14.0).max(86.0);
        let card_h = preview_h + foot_h + 14.0;
        let max_rows = ((avail_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
        let max_cards = max_rows.saturating_mul(cols);

        for sess in running.iter().take(max_cards) {
            let idx = running
                .iter()
                .position(|item| item.session_id == sess.session_id)
                .unwrap_or(0);
            let col = idx % cols;
            let row = idx / cols;
            let x = area[0] + (col as f32) * (col_w + gap);
            let y = cursor_y + (row as f32) * (card_h + gap);
            if y + card_h > area[1] + area[3] + 0.5 {
                break;
            }
            draw_session_glass_preview_card(
                canvas,
                ctx,
                sess,
                [x, y, col_w, card_h],
                preview_h,
                btn_h,
                card_solid,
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
            draw_session_compact_glass_row(
                canvas,
                ctx,
                sess,
                [area[0], y, area[2], row_h],
                btn_h,
                card_solid,
            );
        }
    }
}

/// Draws a floating frosted-glass 16:9 live session preview card with luminous bottom glass
/// overlay bar and soft `[Resume]` / `[Stop]` pills.
fn draw_session_glass_preview_card(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    sess: &RunningSessionCard,
    rect: [f32; 4],
    preview_h: f32,
    btn_h: f32,
    card_solid: Color,
) {
    let attach_id = format!("hub:reattach:{}", sess.session_id);
    let stop_id = format!("hub:stop:{}", sess.session_id);
    let card_focused =
        ctx.focused_id == Some(attach_id.as_str()) || ctx.focused_id == Some(stop_id.as_str());
    let lift = ctx
        .card_lift(canvas, &attach_id)
        .max(ctx.card_lift(canvas, &stop_id));

    if canvas.is_gpu() && (card_focused || lift > 0.05) {
        let glow_a = if card_focused {
            138
        } else {
            scale_u8(94, lift)
        };
        canvas.focus_glow(
            rect,
            CARD_RADIUS,
            12.0 + lift * 4.0,
            PEARL_AQUA.with_alpha(glow_a),
        );
    }

    draw_glass_surface(
        canvas,
        rect,
        CARD_RADIUS,
        ctx.tokens.card_top,
        ctx.tokens.card_bot,
        if card_focused {
            ctx.palette.focus_halo
        } else if lift > 0.2 {
            ctx.tokens.pearl_border
        } else {
            ctx.tokens.border
        },
        if card_focused { 1.5 } else { 1.0 },
        ctx.tokens.specular_alpha,
        ctx.tokens.shadow,
    );

    // 16:9 Live Desktop Preview viewport inside the floating glass frame.
    let pad = 9.0_f32;
    let preview_rect = [
        rect[0] + pad,
        rect[1] + pad,
        (rect[2] - pad * 2.0).max(40.0),
        preview_h,
    ];
    let preview_r = 13.0_f32;
    let stage_bg = if ctx.tokens.dark {
        Color::hex(0x0b0f19)
    } else {
        Color::hex(0x141b2a)
    };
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
        let logo_sz = (preview_h * 0.44).clamp(32.0, 56.0);
        let lr = [
            preview_rect[0] + (preview_rect[2] - logo_sz) * 0.5,
            preview_rect[1] + (preview_rect[3] - logo_sz) * 0.38,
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
        let icon_sz = (preview_h * 0.36).clamp(24.0, 42.0);
        canvas.icon(
            [
                preview_rect[0],
                preview_rect[1],
                preview_rect[2],
                preview_rect[3] * 0.68,
            ],
            icon_sz,
            icons::ui::MONITOR,
            PEARL_VIOLET.with_alpha(104),
        );
    }

    // Luminous bottom glass overlay bar across the lower edge of the 16:9 preview.
    let overlay_h = (preview_h * 0.42).clamp(38.0, 52.0);
    let overlay_rect = [
        preview_rect[0],
        preview_rect[1] + preview_rect[3] - overlay_h,
        preview_rect[2],
        overlay_h,
    ];
    canvas.grad_v(
        overlay_rect,
        preview_r.min(11.0),
        Color::rgba(14, 18, 32, 168),
        Color::rgba(10, 14, 26, 232),
    );
    // Crisp 1px pearl luminous rim along the top edge of the bottom glass overlay bar.
    let rim_w = (overlay_rect[2] - 12.0).max(0.0);
    if rim_w > 4.0 {
        canvas.hairline_h(
            overlay_rect[0] + 6.0,
            overlay_rect[1] + 0.5,
            rim_w,
            Color::rgba(235, 228, 255, 76),
        );
    }

    // Top-left floating frosted LIVE / STARTING glass badge.
    let is_starting = sess.status.eq_ignore_ascii_case("starting");
    let led_col = if is_starting {
        ctx.palette.warning
    } else {
        Color::hex(0x22e58b)
    };
    let live_lbl = if is_starting { "STARTING" } else { "LIVE" };
    let pill_w = badge_pill_width(canvas, live_lbl, 20.0) + 12.0;
    let pill_rect = [preview_rect[0] + 8.0, preview_rect[1] + 8.0, pill_w, 20.0];
    canvas.rounded_rect(pill_rect, 10.0, Color::rgba(12, 16, 28, 212));
    canvas.outline(pill_rect, 10.0, 1.0, led_col.with_alpha(152));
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

    // Overlaid session title & ID inside the luminous glass overlay bar.
    let name_w = (overlay_rect[2] - 20.0).max(24.0);
    let _ = canvas.text_clipped_face(
        [overlay_rect[0] + 10.0, overlay_rect[1] + 5.0, name_w, 18.0],
        13.5,
        Face::Bold,
        Color::WHITE,
        TextAlign::Left,
        &fit_text_face(Face::Bold, &sess.app_name, name_w, 13.5),
    );
    let _ = canvas.text_clipped_face(
        [
            overlay_rect[0] + 10.0,
            overlay_rect[1] + overlay_h - 17.0,
            name_w,
            14.0,
        ],
        10.5,
        Face::Mono,
        Color::rgba(218, 228, 246, 232),
        TextAlign::Left,
        &fit_text_face(Face::Mono, &sess.session_id, name_w, 10.5),
    );

    // Subtle frosted outer hairline framing the 16:9 preview.
    canvas.outline(preview_rect, preview_r, 1.0, ctx.tokens.border);

    // Soft glass [Resume] and [Stop] action pills beneath the preview.
    let foot_y = preview_rect[1] + preview_rect[3] + 9.0;
    let inner_w = (rect[2] - pad * 2.0).max(80.0);
    let btn_gap = 8.0_f32;
    let stop_w = (if ctx.metrics.touch {
        90.0_f32
    } else {
        82.0_f32
    })
    .min(inner_w * 0.42);
    let stop_x = rect[0] + rect[2] - pad - stop_w;

    if sess.can_reattach {
        let resume_w = (inner_w - stop_w - btn_gap).max(48.0);
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
                id: &attach_id,
                role: ElementRole::Button,
                label: "Resume",
                icon: Some(icons::ui::PLAY),
                rect: [rect[0] + pad, foot_y, resume_w, btn_h],
                focused: ctx.focused_id == Some(attach_id.as_str()),
                active: false,
                primary: true,
                danger: false,
            },
        );
    }
    draw_glass_pill_button(
        canvas,
        ctx,
        card_solid,
        AuraPillSpec {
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

/// Draws a compact frosted-glass 16:9 session row for short landscape viewports.
fn draw_session_compact_glass_row(
    canvas: &mut Canvas,
    ctx: &AuraHubCtx<'_>,
    sess: &RunningSessionCard,
    row_rect: [f32; 4],
    btn_h: f32,
    card_solid: Color,
) {
    draw_glass_surface(
        canvas,
        row_rect,
        16.0,
        ctx.tokens.card_top,
        ctx.tokens.card_bot,
        ctx.tokens.border,
        1.0,
        ctx.tokens.specular_alpha,
        ctx.tokens.shadow,
    );

    let stop_w = if ctx.metrics.is_compact() { 76.0 } else { 88.0 };
    let attach_w = if ctx.metrics.is_compact() {
        88.0
    } else {
        104.0
    };
    let btn_y = row_rect[1] + (row_rect[3] - btn_h) * 0.5;
    let stop_x = row_rect[0] + row_rect[2] - 10.0 - stop_w;
    let stop_id = format!("hub:stop:{}", sess.session_id);

    let mut text_right = stop_x - 8.0;
    if sess.can_reattach {
        let attach_x = stop_x - 8.0 - attach_w;
        let attach_id = format!("hub:reattach:{}", sess.session_id);
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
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

    draw_glass_pill_button(
        canvas,
        ctx,
        card_solid,
        AuraPillSpec {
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

    let thumb_h = (row_rect[3] - 14.0).max(28.0);
    let thumb_w = (thumb_h * 16.0 / 9.0).min(96.0);
    let thumb_rect = [
        row_rect[0] + 12.0,
        row_rect[1] + (row_rect[3] - thumb_h) * 0.5,
        thumb_w,
        thumb_h,
    ];
    let tr = 8.0_f32;
    canvas.rounded_rect(thumb_rect, tr, Color::hex(0x0c101b));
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
    } else {
        canvas.icon(thumb_rect, 16.0, icons::ui::MONITOR, PEARL_AQUA);
    }
    canvas.outline(thumb_rect, tr, 1.0, ctx.tokens.border);
    draw_live_led_dot(
        canvas,
        [thumb_rect[0] + 8.0, thumb_rect[1] + 8.0],
        ctx.tokens.emerald,
        ctx.state,
    );

    let text_x = thumb_rect[0] + thumb_rect[2] + 10.0;
    let avail_text_w = (text_right - text_x).max(36.0);
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 10.0, avail_text_w, 20.0],
        14.0,
        Face::Bold,
        ctx.palette.text_primary,
        TextAlign::Left,
        &fit_text_face(Face::Bold, &sess.app_name, avail_text_w, 14.0),
    );
    let _ = canvas.text_clipped_face(
        [text_x, row_rect[1] + 32.0, avail_text_w, 16.0],
        11.0,
        Face::Mono,
        ctx.palette.text_secondary,
        TextAlign::Left,
        &fit_text_face(Face::Mono, &sess.session_id, avail_text_w, 11.0),
    );
}

/// Renders AURA's Pair & Connect tab with paired frosted-glass bento cards for SealSkin
/// Application Key / E2EE v2 linking and TOFU TLS certificate diagnostics.
fn draw_pair_connect(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, area: [f32; 4]) {
    let btn_h = if ctx.metrics.touch {
        TOUCH_HIT_PX
    } else {
        36.0
    };
    let gap = if ctx.metrics.is_compact() { 10.0 } else { 16.0 };
    let card_solid = ctx.tokens.card_solid(ctx.palette.bg_canvas);

    let (left_rect, right_rect) = if area[2] >= 600.0 {
        let half_w = (area[2] - gap) * 0.5;
        let card_h = area[3].min(224.0);
        (
            [area[0], area[1], half_w, card_h],
            [area[0] + half_w + gap, area[1], half_w, card_h],
        )
    } else {
        let half_h = ((area[3] - gap) * 0.5).clamp(118.0, 184.0);
        (
            [area[0], area[1], area[2], half_h],
            [area[0], area[1] + half_h + gap, area[2], half_h],
        )
    };

    // Card 1: SealSkin Workspace pairing.
    draw_glass_surface(
        canvas,
        left_rect,
        CARD_RADIUS,
        ctx.tokens.card_top,
        ctx.tokens.card_bot,
        ctx.tokens.border,
        1.0,
        ctx.tokens.specular_alpha,
        ctx.tokens.shadow,
    );
    let (ws_url, auth_badge, auth_tint, conn_label, conn_col) =
        match ctx.state.hub.sealskin.as_ref() {
            Some(ws) => {
                let (badge, tint) = match ws.auth_kind {
                    SealSkinAuthKind::ApplicationKey => ("APP KEY", ctx.palette.accent),
                    SealSkinAuthKind::KeyFileE2eeV2 => ("E2EE V2", ctx.palette.focus_halo),
                };
                let (status, scol) = if ws.connected {
                    ("Linked workspace", ctx.palette.success)
                } else {
                    ("Workspace offline", ctx.palette.warning)
                };
                (ws.server_url.as_str(), badge, tint, status, scol)
            }
            None => (
                "No SealSkin server configured",
                "UNLINKED",
                ctx.palette.text_muted,
                "Ready for Application Key or E2EE v2",
                ctx.palette.text_muted,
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

    let lmed = [left_rect[0] + pad_x, left_rect[1] + 12.0, 26.0, 26.0];
    let (lfg, lbg, lborder) = tinted_badge_colors(auth_tint, card_solid, ctx.palette);
    canvas.rounded_rect(lmed, 13.0, lbg);
    canvas.outline(lmed, 13.0, 1.0, lborder);
    canvas.icon(lmed, 14.0, icons::ui::LOCK, lfg);

    let ltitle_w = (lw - 34.0 - if auth_w > 0.0 { auth_w + 8.0 } else { 0.0 }).max(32.0);
    let _ = canvas.text_clipped_face(
        [
            left_rect[0] + pad_x + 34.0,
            left_rect[1] + 14.0,
            ltitle_w,
            22.0,
        ],
        15.0,
        Face::Bold,
        ctx.palette.text_primary,
        TextAlign::Left,
        &fit_text_face(Face::Bold, "SealSkin Workspace", ltitle_w, 15.0),
    );
    if auth_w > 0.0 {
        let (bfg, bbg, bborder) = tinted_badge_colors(auth_tint, card_solid, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [
                left_rect[0] + left_rect[2] - pad_x - auth_w,
                left_rect[1] + 14.0,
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
        [left_rect[0] + pad_x, left_rect[1] + 44.0, lw, 18.0],
        12.0,
        Face::Mono,
        ctx.palette.text_secondary,
        TextAlign::Left,
        &fit_text_face(Face::Mono, ws_url, lw, 12.0),
    );
    let qr_btn_y = left_rect[1] + left_rect[3] - btn_h - 12.0;
    if qr_btn_y >= left_rect[1] + 84.0 {
        canvas.icon(
            [left_rect[0] + pad_x, left_rect[1] + 67.0, 14.0, 14.0],
            13.0,
            icons::ui::CHECK_CIRCLE,
            conn_col,
        );
        let status_w = (lw - 20.0).max(0.0);
        let _ = canvas.text_clipped_face(
            [
                left_rect[0] + pad_x + 20.0,
                left_rect[1] + 66.0,
                status_w,
                16.0,
            ],
            11.0,
            Face::Regular,
            ctx.palette.text_muted,
            TextAlign::Left,
            &fit_text(conn_label, status_w, 11.0),
        );
    }

    if lw >= 296.0 {
        let pair_gap = 8.0_f32;
        let pair_w = ((lw - pair_gap) * 0.5).min(176.0);
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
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
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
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
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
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
        draw_glass_surface(
            canvas,
            right_rect,
            CARD_RADIUS,
            ctx.tokens.card_top,
            ctx.tokens.card_bot,
            ctx.tokens.border,
            1.0,
            ctx.tokens.specular_alpha,
            ctx.tokens.shadow,
        );
        let rw = (right_rect[2] - pad_x * 2.0).max(0.0);
        let pinned_count = ctx
            .state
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

        let rmed = [right_rect[0] + pad_x, right_rect[1] + 12.0, 26.0, 26.0];
        let (rfg, rbg, rborder) = tinted_badge_colors(ctx.palette.success, card_solid, ctx.palette);
        canvas.rounded_rect(rmed, 13.0, rbg);
        canvas.outline(rmed, 13.0, 1.0, rborder);
        canvas.icon(rmed, 14.0, icons::ui::SHIELD, rfg);

        let rtitle_w = (rw - 34.0 - if tls_w > 0.0 { tls_w + 8.0 } else { 0.0 }).max(32.0);
        let _ = canvas.text_clipped_face(
            [
                right_rect[0] + pad_x + 34.0,
                right_rect[1] + 14.0,
                rtitle_w,
                22.0,
            ],
            15.0,
            Face::Bold,
            ctx.palette.text_primary,
            TextAlign::Left,
            &fit_text_face(Face::Bold, "TOFU TLS & Diagnostics", rtitle_w, 15.0),
        );
        if tls_w > 0.0 {
            let (bfg, bbg, bborder) =
                tinted_badge_colors(ctx.palette.success, card_solid, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [
                    right_rect[0] + right_rect[2] - pad_x - tls_w,
                    right_rect[1] + 14.0,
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
            [right_rect[0] + pad_x, right_rect[1] + 44.0, rw, 18.0],
            12.0,
            Face::Regular,
            ctx.palette.text_secondary,
            TextAlign::Left,
            &fit_text(
                "Verify pinned TLS fingerprints and inspect transport.",
                rw,
                12.0,
            ),
        );
        let diag_btn_y = right_rect[1] + right_rect[3] - btn_h - 12.0;
        if diag_btn_y >= right_rect[1] + 84.0 {
            let fp_preview = ctx
                .state
                .hub
                .saved_hosts
                .iter()
                .find_map(|h| h.tls_fingerprint.as_deref())
                .unwrap_or("No pinned certificate yet");
            let _ = canvas.text_clipped_face(
                [right_rect[0] + pad_x, right_rect[1] + 66.0, rw, 16.0],
                11.0,
                Face::Mono,
                ctx.palette.text_muted,
                TextAlign::Left,
                &fit_text_face(Face::Mono, fp_preview, rw, 11.0),
            );
        }
        let diag_btn_w = rw.clamp(136.0, 196.0);
        draw_glass_pill_button(
            canvas,
            ctx,
            card_solid,
            AuraPillSpec {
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

/// Draws AURA's airy frosted-glass PromptFont footer capsule (`hub_footer`).
fn draw_footer_capsule(canvas: &mut Canvas, ctx: &AuraHubCtx<'_>, rect: [f32; 4]) {
    canvas.begin_region(RegionKind::Chrome, "hub_footer", rect);
    let r = rect[3] * 0.5;
    draw_glass_surface(
        canvas,
        rect,
        r,
        ctx.tokens.rail_top,
        ctx.tokens.rail_bot,
        ctx.tokens.border,
        1.0,
        ctx.tokens.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let items = [
        (icons::prompt::DPAD, "Navigate"),
        (icons::prompt::A, "Select"),
        (icons::prompt::LB, "Prev Tab"),
        (icons::prompt::RB, "Next Tab"),
        (icons::prompt::B, "Back"),
    ];
    let mut x = rect[0] + 14.0;
    let right_limit = rect[0] + rect[2] - 14.0;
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
            ctx.palette.text_secondary,
        );
        let _ = canvas.text_clipped_face(
            [x + 20.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
            11.0,
            Face::Mono,
            ctx.palette.text_muted,
            TextAlign::Left,
            label,
        );
        x += item_w + 14.0;
    }

    let tag = "AURA GLASS";
    let tag_w = canvas.measure_text_face(Face::MonoBold, 10.0, tag).0 + 8.0;
    if right_limit - x >= tag_w + 12.0 {
        let _ = canvas.text_clipped_face(
            [right_limit - tag_w, rect[1] + 2.0, tag_w, rect[3] - 4.0],
            10.0,
            Face::MonoBold,
            if ctx.tokens.dark {
                PEARL_VIOLET
            } else {
                ctx.palette.focus_halo
            },
            TextAlign::Right,
            tag,
        );
    }

    canvas.end_region();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::batch::UiCmd;
    use crate::contract::{ClientCapabilities, InputOwnership, Rect, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;
    use crate::state::{LaunchProgress, SavedHost, SealSkinWorkspace};

    fn sample_aura_state(tab: HubTab) -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Aura;
        state.snapshot.active_shell = UiShellId::Aura;
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::Hub;
        state.hub.active_tab = tab;
        state.hub_transition.snap(1.0);
        state.hub_tab_indicator.snap(tab.index() as f32);
        state.hub.saved_hosts = vec![
            SavedHost {
                id: "nordic-ws".to_owned(),
                name: "Nordic Workstation".to_owned(),
                url: "https://nordic.lan:8080".to_owned(),
                transport: TransportKind::WebRtc,
                tls_fingerprint: Some("sha256:9f86d081884c".to_owned()),
                last_connected_ms: Some(1_700_000_000_000),
            },
            SavedHost {
                id: "studio-node".to_owned(),
                name: "Studio Glass Node".to_owned(),
                url: "https://studio.lan:8443".to_owned(),
                transport: TransportKind::WebSockets,
                tls_fingerprint: None,
                last_connected_ms: None,
            },
        ];
        state.hub.sealskin = Some(SealSkinWorkspace {
            server_url: "https://sealskin.aura.local".to_owned(),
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
            running: vec![RunningSessionCard {
                session_id: "aura-sess-1".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            }],
            active_launch: Some(LaunchProgress {
                launch_id: "launch-blender".to_owned(),
                app_name: "Blender".to_owned(),
                stage: "Allocating GPU".to_owned(),
                pct: 64,
                error: None,
            }),
        });
        state
    }

    #[test]
    fn aura_hub_renders_cleanly_on_gpu_and_cpu_with_logos_previews_and_zoom_choreography() {
        let mut state = sample_aura_state(HubTab::SealSkinApps);
        let logo_rgba = [243_u8, 164, 207, 255].repeat(16 * 16);
        let preview_rgba = [32_u8, 210, 198, 255].repeat(32 * 18);
        let logo_tex = state.set_hub_app_logo("firefox", 16, 16, logo_rgba);
        let preview_tex = state.set_hub_session_preview("aura-sess-1", 32, 18, preview_rgba);
        state.motion.pulse_secs = 2.2;
        state.set_hub_elevated_card(Some("hub:launch:firefox"));

        for dark in [true, false] {
            state.theme_dark = dark;
            for tab in [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ] {
                state.hub.active_tab = tab;
                state.hub_tab_indicator.snap(tab.index() as f32);
                for preset in ViewportPreset::ALL {
                    let mut metrics = preset.metrics();
                    metrics.dark_mode = dark;
                    let mut inspect_canvas = Canvas::new_inspect(metrics);
                    draw(&mut inspect_canvas, &state, &metrics, Some("hub:tab:1"));
                    let tree = inspect_canvas.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "AURA hub dark={dark} tab={tab:?} preset={preset:?} lints: {:?}",
                        tree.lints()
                    );

                    let mut rt = SelkiesUi::new(state.clone(), metrics);
                    let nav = rt.audit_nav();
                    assert_eq!(nav.reachable, nav.total_interactive);
                    assert!(nav.mouse_only.is_empty());
                    assert!(nav.dead_ends.is_empty());
                    assert_eq!(nav.direction_mismatches, 0);
                }
            }
        }

        // Verify uploaded app logo and mid-ZoomIn GPU pearl halo choreography.
        state.theme_dark = true;
        state.hub.active_tab = HubTab::SealSkinApps;
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let mut rt = SelkiesUi::new(state, metrics);
        let card_rect = rt
            .inspect()
            .find_id("hub:launch:firefox")
            .expect("firefox card")
            .rect;
        rt.state
            .hub
            .transition
            .start_zoom_in(Rect::from_f32(card_rect), "firefox");
        let _ = rt.tick(140, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomIn);
        let zoom_in_frame = rt.draw_gpu();
        assert!(
            zoom_in_frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == logo_tex)),
            "GPU Apps tab must draw uploaded logo texture"
        );
        let zoom_in_glows = zoom_in_frame
            .commands
            .iter()
            .filter(|c| matches!(c, UiCmd::RadialGlow { .. }))
            .count();
        assert!(
            zoom_in_glows >= 6,
            "GPU mid-ZoomIn must emit aurora blooms plus pearl origin halo radial glows (got {zoom_in_glows})"
        );
        assert!(
            zoom_in_frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Shadow { .. })),
            "GPU mid-ZoomIn must emit analytic glass shadows and pearl halo focus glow"
        );
        assert!(rt.inspect().lints().is_empty());

        // Switch to RunningSessions mid-ZoomOut and verify GPU preview + crisp CPU fallback blit.
        rt.state.hub.active_tab = HubTab::RunningSessions;
        rt.state
            .hub
            .transition
            .start_zoom_out(Rect::from_f32(card_rect), "aura-sess-1");
        let _ = rt.tick(140, true);
        assert_eq!(rt.state.hub.transition.kind, HubTransitionKind::ZoomOut);
        let zoom_out_frame = rt.draw_gpu();
        assert!(
            zoom_out_frame
                .commands
                .iter()
                .any(|c| matches!(c, UiCmd::Image { tex_id, .. } if *tex_id == preview_tex)),
            "GPU RunningSessions tab must draw live 16:9 session preview texture"
        );
        assert!(
            zoom_out_frame
                .commands
                .iter()
                .filter(|c| matches!(c, UiCmd::RadialGlow { .. }))
                .count()
                >= 6,
            "GPU mid-ZoomOut must emit aurora blooms plus pearl origin halo radial glows"
        );
        assert!(rt.inspect().lints().is_empty());

        // CPU fallback blits real preview pixels cleanly with zero lints.
        let cpu = rt.draw_cpu();
        let has_preview_aqua = cpu
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[1] > 180 && px[2] > 170 && px[0] < 60 && px[3] == 255);
        assert!(
            has_preview_aqua,
            "CPU fallback must blit real 16:9 session preview pixels"
        );
        assert!(rt.inspect().lints().is_empty());

        // Verify active search query and empty/unlinked states emit zero lints on all viewports.
        let mut empty_state = UiState::new();
        empty_state.active_shell = UiShellId::Aura;
        empty_state.snapshot.active_shell = UiShellId::Aura;
        empty_state.snapshot.capabilities = ClientCapabilities::desktop_native();
        empty_state.snapshot.input_ownership = InputOwnership::Hub;
        empty_state.hub_transition.snap(1.0);
        for tab in [
            HubTab::DirectHosts,
            HubTab::SealSkinApps,
            HubTab::RunningSessions,
            HubTab::PairConnect,
        ] {
            empty_state.hub.active_tab = tab;
            empty_state.hub_tab_indicator.snap(tab.index() as f32);
            for preset in ViewportPreset::ALL {
                let metrics = preset.metrics();
                let mut canvas = Canvas::new_inspect(metrics);
                draw(&mut canvas, &empty_state, &metrics, None);
                let tree = canvas.into_inspect_tree();
                assert!(
                    tree.lints().is_empty(),
                    "empty AURA hub tab={tab:?} preset={preset:?} lints: {:?}",
                    tree.lints()
                );
            }
        }
    }

    #[test]
    fn aura_hub_respects_csd_drag_space_and_locked_shell_policy() {
        let mut state = sample_aura_state(HubTab::DirectHosts);
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut rt = SelkiesUi::new(state.clone(), metrics);
        let tree = rt.inspect();
        assert!(tree.lints().is_empty());
        assert!(tree.find_id("hub:win_min").is_some());
        assert!(tree.find_id("hub:win_max").is_some());
        assert!(tree.find_id("hub:win_close").is_some());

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
            "AURA glass header must preserve open center drag space"
        );

        state.shell_policy = ShellPolicy::locked(UiShellId::Aura);
        let mut locked_rt = SelkiesUi::new(state, metrics);
        let locked_tree = locked_rt.inspect();
        assert!(locked_tree.lints().is_empty());
        assert!(
            locked_tree
                .elements
                .iter()
                .all(|el| !el.id.starts_with("shell:")),
            "locked shell policy must hide shell switcher pills"
        );
    }
}
