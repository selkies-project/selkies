/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 02 (`AURA`): Scandinavian spatial glass Selkies UI shell.
//!
//! AURA pairs Midnight Glass (dark) or Daylight Frost (light) translucent surfaces with iridescent
//! pearl-rose, lavender, and aqua accents across a progressive two-tier layout:
//! - **Idle (`!state.dashboard_open`)**: a calm top-center iridescent Edge Beacon (`idle_beacon`)
//!   strictly inside the top safe-area inset showing a pearl gradient bar, ambient GPU glow,
//!   status dot, and terse stream health readout.
//! - **Tier-1 Spatial Bento Capsule (`state.dashboard_open`)**: a centered frosted glass capsule
//!   combining the brand lockup and `Tune Manually` CTA header, a recessed Hero Health Card with a
//!   smooth antialiased [`Canvas::arc_ring`] FPS gauge and glowing stream toggle pills, 4 vertical
//!   file-driven Experience Profile bento cards, a 3-column Quick Controls bento grid (Audio &
//!   Volume slider, Capture & Focus, Glass & Theme with 4-way translucency and policy-gated Shell
//!   Switcher), a Touch & Gamepad plus MPRIS media row, and a Workspace Dock.
//! - **Tier-2 Slide-Over Glass Drawer (`state.drawer_open`)**: a right-side frosted glass drawer
//!   beside Tier-1 on desktop and tablet viewports (or a full safe-area replacement sheet on
//!   compact mobile viewports `< 780px` wide or `< 500px` tall) featuring four tabs (`Video`,
//!   `Display`, `Input`, and `Stats`), categorized `CONTROL_CATALOG` rows with real
//!   [`ui_kit::toggle_switch`] and [`ui_kit::slider_bar`] widgets, precedence badges, Viewer
//!   Grants, and live [`Canvas::area_sparkline`] plus pipeline waterfall and dynamic WS/WebRTC
//!   telemetry tiles.

use crate::contract::{ConnectionStatus, DisplayMode, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::i18n::{Locale, Translator};
use crate::icons::ui as icon;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::presets::QualityPreset;
use crate::settings::ConditionalContext;
use crate::state::{TouchGamepadProfile, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;

/// Minimum touch target dimension in logical pixels when `metrics.touch` is `true`.
const TOUCH_HIT_PX: f32 = 48.0;
/// Standard horizontal gutter between interactive elements in a row.
const GAP: f32 = 8.0;
/// Tight horizontal gutter inside dense bento cards.
const TIGHT_GAP: f32 = 6.0;

/// Iridescent pearl-rose primary accent (`#f3a4cf`).
const PEARL_ROSE: Color = Color::hex(0xf3a4cf);
/// Iridescent lavender mid-stop accent (`#c2b0f8`).
const PEARL_VIOLET: Color = Color::hex(0xc2b0f8);
/// Iridescent nordic aqua end-stop accent (`#89e3e8`).
const PEARL_AQUA: Color = Color::hex(0x89e3e8);
/// Dark ink paired with luminous pearl-gradient surfaces for > 10:1 contrast.
const PEARL_INK: Color = Color::hex(0x111522);

/// Mode-aware visual tokens extending [`ShellPalette`] with AURA's Midnight Glass and Daylight
/// Frost layered surfaces, specular highlights, and iridescent accents.
#[derive(Clone, Copy)]
struct AuraTheme {
    dark: bool,
    capsule_top: Color,
    capsule_bot: Color,
    card_top: Color,
    card_bot: Color,
    chip_bg: Color,
    chip_active_top: Color,
    chip_active_bot: Color,
    recessed: Color,
    border: Color,
    border_strong: Color,
    active_border: Color,
    specular_alpha: u8,
    shadow: Color,
    accent_ink: Color,
    emerald: Color,
    amber: Color,
    rose_danger: Color,
    text_muted: Color,
    kicker: Color,
}

impl AuraTheme {
    /// Builds AURA's mode- and translucency-aware visual tokens.
    fn build(dark: bool, tier: Translucency) -> Self {
        let ga = tier.glass_alpha();
        let card_a = ga.saturating_sub(14).max(168);
        let chip_a = ga.saturating_add(14);
        if dark {
            Self {
                dark: true,
                capsule_top: Color::hex(0x131826).with_alpha(ga),
                capsule_bot: Color::hex(0x0d111a).with_alpha(ga),
                card_top: Color::hex(0x171d2e).with_alpha(card_a),
                card_bot: Color::hex(0x121726).with_alpha(card_a),
                chip_bg: Color::hex(0x1e263a).with_alpha(chip_a),
                chip_active_top: Color::rgba(243, 164, 207, 46),
                chip_active_bot: Color::rgba(194, 176, 248, 34),
                recessed: Color::rgba(9, 12, 20, 175),
                border: Color::rgba(255, 255, 255, 30),
                border_strong: Color::rgba(255, 255, 255, 58),
                active_border: Color::rgba(243, 164, 207, 165),
                specular_alpha: 42,
                shadow: Color::rgba(3, 6, 14, 175),
                accent_ink: PEARL_ROSE,
                emerald: Color::hex(0x34d399),
                amber: Color::hex(0xf59e0b),
                rose_danger: Color::hex(0xfb7185),
                text_muted: Color::hex(0x9fa9c0),
                kicker: Color::hex(0x98a4bd),
            }
        } else {
            Self {
                dark: false,
                capsule_top: Color::hex(0xf8fafe).with_alpha(ga),
                capsule_bot: Color::hex(0xf1f5fc).with_alpha(ga),
                card_top: Color::hex(0xffffff).with_alpha(card_a),
                card_bot: Color::hex(0xf5f7fd).with_alpha(card_a),
                chip_bg: Color::hex(0xe9eef9).with_alpha(chip_a),
                chip_active_top: Color::rgba(196, 63, 136, 30),
                chip_active_bot: Color::rgba(111, 92, 224, 24),
                recessed: Color::rgba(222, 229, 243, 195),
                border: Color::rgba(20, 30, 52, 28),
                border_strong: Color::rgba(20, 30, 52, 58),
                active_border: Color::rgba(180, 46, 119, 145),
                specular_alpha: 210,
                shadow: Color::rgba(17, 26, 46, 42),
                accent_ink: Color::hex(0xb42e77),
                emerald: Color::hex(0x059669),
                amber: Color::hex(0xb45309),
                rose_danger: Color::hex(0xbe123c),
                text_muted: Color::hex(0x4b5875),
                kicker: Color::hex(0x4f5d7a),
            }
        }
    }

    /// Returns the opaque composited base capsule color over `bg_canvas` for contrast checks.
    fn capsule_bg_solid(&self, bg_canvas: Color) -> Color {
        self.capsule_top
            .lerp(self.capsule_bot, 0.5)
            .blend_over(bg_canvas)
    }

    /// Returns the opaque composited card color over `parent_bg` for contrast checks.
    fn card_bg_solid(&self, parent_bg: Color) -> Color {
        self.card_top.lerp(self.card_bot, 0.5).blend_over(parent_bg)
    }
}

/// Shared per-frame drawing context passed across AURA layout helpers.
struct AuraCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    theme: AuraTheme,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
}

/// Draws one complete AURA shell frame onto `canvas`.
///
/// Renders either the top-center translucent iridescent Edge Beacon when idle or the progressive
/// Tier-1 Spatial Bento Capsule and optional Tier-2 Slide-Over Glass Drawer strictly inside
/// `metrics.safe_rect()`.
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
    let theme = AuraTheme::build(state.theme_dark, tier);
    let translator = state.translator();
    let safe = metrics.safe_rect();
    if safe[2] <= 0.0 || safe[3] <= 0.0 {
        return;
    }

    let ctx = AuraCtx {
        state,
        metrics,
        palette: &palette,
        theme,
        translator: &translator,
        focused_id,
    };

    if !state.dashboard_open {
        draw_idle_beacon(canvas, &ctx, safe);
        return;
    }

    let compact = metrics.width < 780 || safe[3] < 500.0;
    if compact {
        let pad_x = if safe[2] < 420.0 { 8.0 } else { 6.0 };
        let sheet_rect = [
            safe[0] + pad_x,
            safe[1] + 6.0,
            (safe[2] - pad_x * 2.0).max(200.0),
            (safe[3] - 12.0).max(160.0),
        ];
        if state.drawer_open {
            draw_tier2_drawer(canvas, &ctx, sheet_rect, true);
        } else if safe[3] < 500.0 && safe[2] >= 540.0 {
            draw_mobile_landscape_capsule(canvas, &ctx, sheet_rect);
        } else {
            draw_mobile_portrait_capsule(canvas, &ctx, sheet_rect);
        }
        return;
    }

    if state.drawer_open {
        let drawer_w = (safe[2] * 0.30).clamp(356.0, 412.0);
        let drawer_h = (safe[3] - 28.0).min(744.0);
        let drawer_x = safe[0] + safe[2] - drawer_w - 16.0;
        let drawer_y = safe[1] + (safe[3] - drawer_h) * 0.5;
        let drawer_rect = [drawer_x, drawer_y, drawer_w, drawer_h];

        let avail_left_w = drawer_x - (safe[0] + 16.0) - 14.0;
        let cap_w = avail_left_w.min(860.0);
        let cap_h = (safe[3] - 28.0).min(if metrics.touch { 744.0 } else { 684.0 });
        let cap_x = safe[0] + 16.0 + ((avail_left_w - cap_w) * 0.5).max(0.0);
        let cap_y = safe[1] + (safe[3] - cap_h) * 0.5;
        let cap_rect = [cap_x, cap_y, cap_w, cap_h];

        draw_tier1_desktop_capsule(canvas, &ctx, cap_rect);
        draw_tier2_drawer(canvas, &ctx, drawer_rect, false);
    } else {
        let cap_w = (safe[2] - 40.0).min(860.0);
        let cap_h = (safe[3] - 28.0).min(if metrics.touch { 744.0 } else { 684.0 });
        let cap_x = safe[0] + (safe[2] - cap_w) * 0.5;
        let cap_y = safe[1] + (safe[3] - cap_h) * 0.5;
        draw_tier1_desktop_capsule(canvas, &ctx, [cap_x, cap_y, cap_w, cap_h]);
    }
}

/// Draws the calm top-center iridescent Edge Beacon strictly inside the top safe-area inset.
fn draw_idle_beacon(canvas: &mut Canvas, aura: &AuraCtx<'_>, safe: [f32; 4]) {
    let beacon_h = if aura.metrics.touch {
        TOUCH_HIT_PX
    } else {
        28.0
    };
    let beacon_w = (if aura.metrics.touch {
        228.0_f32
    } else {
        204.0_f32
    })
    .min((safe[2] - 24.0).max(TOUCH_HIT_PX));
    let beacon_x = safe[0] + (safe[2] - beacon_w) * 0.5;
    let beacon_y = safe[1] + 6.0;
    let beacon_rect = [beacon_x, beacon_y, beacon_w, beacon_h];
    let radius = beacon_h * 0.5;

    canvas.begin_region(RegionKind::IdleIndicator, "Aura Edge Beacon", beacon_rect);
    let focused = aura.focused_id == Some("idle_beacon");
    let bg_solid = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    let fg = best_ink(bg_solid, aura.palette);

    if canvas.is_gpu() {
        canvas.radial_glow(
            [beacon_x + beacon_w * 0.5, beacon_y + 4.0],
            beacon_w * 0.45,
            PEARL_VIOLET.with_alpha(58),
        );
        if focused {
            canvas.focus_glow(beacon_rect, radius, 9.0, PEARL_VIOLET.with_alpha(150));
        }
    }

    ui_kit::glass_panel(
        canvas,
        beacon_rect,
        radius,
        aura.theme.capsule_top,
        aura.theme.capsule_bot,
        if focused {
            aura.palette.focus_halo
        } else {
            aura.theme.border_strong
        },
        aura.theme.specular_alpha,
        if canvas.is_gpu() {
            aura.theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    // Sleek iridescent pearl gradient bar along the upper rim (#f3a4cf -> #c2b0f8 -> #89e3e8).
    let bar_w = (beacon_w * 0.48).clamp(56.0, 112.0);
    let bar_h = 4.0;
    let bar_x = beacon_x + (beacon_w - bar_w) * 0.5;
    let bar_y = beacon_y + 3.0;
    draw_pearl_gradient_bar(canvas, [bar_x, bar_y, bar_w, bar_h], bar_h * 0.5);

    // Status dot + terse mono telemetry readout inside the pill.
    let dot_r = 3.5;
    let status_col = status_color(aura.state.snapshot.status, &aura.theme);
    let label = idle_beacon_label(aura.state);
    let font_sz = if aura.metrics.touch { 12.0 } else { 11.0 };
    let text_top = beacon_y + bar_h + 4.0;
    let text_h = (beacon_h - bar_h - 6.0).max(font_sz);
    let avail_w = (beacon_w - 28.0).max(16.0);
    let fitted = canvas.fit_text_face(Face::Mono, font_sz, &label, avail_w);
    let (tw, _) = canvas.measure_text_face(Face::Mono, font_sz, &fitted);
    let total_w = dot_r * 2.0 + 6.0 + tw;
    let start_x = beacon_x + ((beacon_w - total_w) * 0.5).max(8.0);
    let dot_cy = text_top + text_h * 0.5;
    if canvas.is_gpu() {
        canvas.radial_glow([start_x + dot_r, dot_cy], 9.0, status_col.with_alpha(105));
    }
    canvas.circle([start_x + dot_r, dot_cy], dot_r, status_col);

    let text_rect = [
        start_x + dot_r * 2.0 + 6.0,
        text_top,
        (beacon_x + beacon_w - (start_x + dot_r * 2.0 + 6.0) - 6.0).max(8.0),
        text_h,
    ];
    let _ = canvas.text_clipped_face(text_rect, font_sz, Face::Mono, fg, TextAlign::Left, &fitted);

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

/// Draws the Tier-1 Spatial Bento Capsule for desktop, handheld, and tablet viewports.
fn draw_tier1_desktop_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let touch = aura.metrics.touch;
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);

    draw_capsule_shell(canvas, aura, rect, 22.0);

    let pad_x = if rect[2] < 680.0 { 12.0 } else { 18.0 };
    let pad_y = if touch { 12.0 } else { 14.0 };
    let inner_x = rect[0] + pad_x;
    let inner_w = (rect[2] - pad_x * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad_y;
    let mut y = rect[1] + pad_y;

    // 1. Header Chrome Region.
    let hdr_h = if touch { TOUCH_HIT_PX } else { 46.0 };
    let chrome_rect = [
        rect[0],
        rect[1],
        rect[2],
        (pad_y + hdr_h + 10.0).min(rect[3]),
    ];
    canvas.begin_region(RegionKind::Chrome, "Aura Capsule Header", chrome_rect);
    draw_desktop_header(canvas, aura, glass_bg, [inner_x, y, inner_w, hdr_h]);
    y += hdr_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 10.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < 48.0 {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Aura Spatial Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);
    let tight_w = inner_w < 680.0;

    // 2. Hero Connection Health Card.
    let hero_h = if touch && tight_w {
        118.0
    } else if touch {
        76.0
    } else {
        82.0
    };
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            touch && tight_w,
        );
        y += hero_h + 11.0;
    }

    // 3. EXPERIENCE PROFILES (Kicker + 4 Vertical Bento Preset Cards).
    if !aura.state.presets.presets.is_empty() {
        let kicker_h = 16.0;
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let active_tag = active_preset_kicker_tag(aura.state);
        let card_h = if touch {
            if tight_w { 92.0 } else { 112.0 }
        } else {
            124.0
        };
        if y + kicker_h + 6.0 + card_h <= bottom {
            ui_kit::section_kicker(
                canvas,
                [inner_x, y, inner_w, kicker_h],
                "EXPERIENCE PROFILES",
                active_tag
                    .as_deref()
                    .map(|tag| (tag, aura.theme.accent_ink)),
                aura.theme.kicker,
            );
            y += kicker_h + 6.0;

            let cols = presets.len().max(1);
            let card_w = (inner_w - GAP * ((cols - 1) as f32)) / (cols as f32);
            for (idx, preset) in presets.iter().enumerate() {
                let cx = inner_x + (idx as f32) * (card_w + GAP);
                draw_vertical_preset_card(
                    canvas,
                    aura,
                    glass_bg,
                    preset,
                    idx,
                    [cx, y, card_w, card_h],
                );
            }
            y += card_h + 11.0;
        }
    }

    // 4. QUICK CONTROLS (Kicker + 3-Column Bento Grid).
    let kicker_h = 16.0;
    let show_shells_inline = aura.state.shell_policy.can_switch() && !touch && !tight_w;
    let show_shells_row = aura.state.shell_policy.can_switch() && !show_shells_inline;
    let bento_h = if touch {
        148.0
    } else if show_shells_inline {
        142.0
    } else {
        132.0
    };
    if y + kicker_h + 6.0 + bento_h <= bottom {
        ui_kit::section_kicker(
            canvas,
            [inner_x, y, inner_w, kicker_h],
            "QUICK CONTROLS",
            None,
            aura.theme.kicker,
        );
        y += kicker_h + 6.0;

        if tight_w && touch {
            // Narrow side-by-side tablet: 2-column bento so every button stays >= 48px wide.
            let col_w = (inner_w - GAP) * 0.5;
            draw_audio_bento_card(canvas, aura, &ctx, glass_bg, [inner_x, y, col_w, bento_h]);
            draw_capture_and_theme_compact_card(
                canvas,
                aura,
                glass_bg,
                [inner_x + col_w + GAP, y, col_w, bento_h],
            );
        } else {
            let col_w = (inner_w - GAP * 2.0) / 3.0;
            draw_audio_bento_card(canvas, aura, &ctx, glass_bg, [inner_x, y, col_w, bento_h]);
            draw_capture_bento_card(
                canvas,
                aura,
                &ctx,
                glass_bg,
                [inner_x + col_w + GAP, y, col_w, bento_h],
            );
            draw_glass_theme_bento_card(
                canvas,
                aura,
                glass_bg,
                [inner_x + (col_w + GAP) * 2.0, y, col_w, bento_h],
                show_shells_inline,
            );
        }
        y += bento_h + 10.0;
    }

    // Optional policy-gated Shell Switcher row when touch or narrow tablet keeps it out of Card 3.
    let shell_row_h = if touch { TOUCH_HIT_PX } else { 34.0 };
    if show_shells_row && y + shell_row_h <= bottom {
        draw_shell_switcher_strip(canvas, aura, glass_bg, [inner_x, y, inner_w, shell_row_h]);
        y += shell_row_h + 10.0;
    }

    // 5. Bottom Bento Row: Touch & Gamepad (left) + MPRIS Media (right) + Workspace Dock.
    let dock_h = if touch { 54.0 } else { 56.0 };
    let mid_h = if touch { 76.0 } else { 78.0 };
    let can_fit_mid_and_dock = y + mid_h + 10.0 + dock_h <= bottom;
    if can_fit_mid_and_dock {
        let left_w = (inner_w * 0.31).max(if touch { 196.0 } else { 190.0 });
        let right_w = (inner_w - left_w - GAP).max(200.0);
        draw_touch_gamepad_card(canvas, aura, glass_bg, [inner_x, y, left_w, mid_h]);
        draw_mpris_media_card(
            canvas,
            aura,
            glass_bg,
            [inner_x + left_w + GAP, y, right_w, mid_h],
        );
        y += mid_h + 10.0;
    }

    if y + dock_h <= bottom {
        draw_workspace_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, dock_h]);
    }

    canvas.end_region();
}

/// Draws the mobile portrait Tier-1 sheet matching `aura_ref_mobile.png` with >= 48px touch hits.
fn draw_mobile_portrait_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    draw_capsule_shell(canvas, aura, rect, 20.0);

    let pad = 12.0;
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    // Two-row mobile header: brand lockup above Tune Manually + Close (48px tall).
    let brand_h = 34.0;
    let act_h = TOUCH_HIT_PX;
    let chrome_h = pad + brand_h + 8.0 + act_h + 8.0;
    canvas.begin_region(
        RegionKind::Chrome,
        "Aura Mobile Header",
        [rect[0], rect[1], rect[2], chrome_h.min(rect[3])],
    );
    draw_brand_lockup(canvas, aura, glass_bg, [inner_x, y, inner_w, brand_h], true);
    y += brand_h + 8.0;

    let close_w = TOUCH_HIT_PX;
    let tune_w = (inner_w - close_w - GAP).max(120.0);
    draw_pearl_cta_button(
        canvas,
        aura,
        [inner_x, y, tune_w, act_h],
        "drawer:toggle",
        "Tune Manually",
        aura.state.drawer_open,
    );
    draw_icon_close_button(
        canvas,
        aura,
        glass_bg,
        [inner_x + tune_w + GAP, y, close_w, act_h],
        "close_dashboard",
    );
    y += act_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 8.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < TOUCH_HIT_PX {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Aura Mobile Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);

    // 1. Stacked Hero Health Card (ring + status above 5 stream pills).
    let hero_h = 116.0;
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            true,
        );
        y += hero_h + 10.0;
    }

    // 2. EXPERIENCE PROFILES (2x2 Bento Grid matching aura_ref_mobile.png).
    if !aura.state.presets.presets.is_empty() {
        let kicker_h = 15.0;
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let active_tag = active_preset_kicker_tag(aura.state);
        let card_h = 100.0;
        let rows = presets.len().div_ceil(2);
        let grid_h = (rows as f32) * card_h + ((rows.saturating_sub(1)) as f32) * GAP;
        if y + kicker_h + 5.0 + grid_h <= bottom {
            ui_kit::section_kicker(
                canvas,
                [inner_x, y, inner_w, kicker_h],
                "EXPERIENCE PROFILES",
                active_tag
                    .as_deref()
                    .map(|tag| (tag, aura.theme.accent_ink)),
                aura.theme.kicker,
            );
            y += kicker_h + 5.0;

            let col_w = (inner_w - GAP) * 0.5;
            for (idx, preset) in presets.iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let cx = inner_x + (col as f32) * (col_w + GAP);
                let cy = y + (row as f32) * (card_h + GAP);
                draw_vertical_preset_card(
                    canvas,
                    aura,
                    glass_bg,
                    preset,
                    idx,
                    [cx, cy, col_w, card_h],
                );
            }
            y += grid_h + 10.0;
        }
    }

    // 3. QUICK CONTROLS (Audio slider card + compact action row + Shell Switcher + Dock).
    let kicker_h = 15.0;
    if y + kicker_h + 5.0 + TOUCH_HIT_PX <= bottom {
        ui_kit::section_kicker(
            canvas,
            [inner_x, y, inner_w, kicker_h],
            "QUICK CONTROLS",
            None,
            aura.theme.kicker,
        );
        y += kicker_h + 5.0;
    }

    // Audio Volume Slider strip (touch-friendly 54px card with 48px slider hitbox).
    let audio_h = 56.0;
    if y + audio_h <= bottom {
        draw_compact_audio_strip(canvas, aura, &ctx, glass_bg, [inner_x, y, inner_w, audio_h]);
        y += audio_h + 8.0;
    }

    // Compact Quick Actions Row (Rec, Theme, Translucency, Display Mode).
    if y + TOUCH_HIT_PX <= bottom {
        let mut quick = Vec::new();
        if aura.state.snapshot.capabilities.supports_recording {
            quick.push(ChipSpec {
                id: "recording:toggle",
                role: ElementRole::Toggle,
                label: if aura.state.recording.active {
                    "REC".to_owned()
                } else {
                    "Rec".to_owned()
                },
                icon_glyph: Some(icon::RECORD),
                active: aura.state.recording.active,
                danger: aura.state.recording.active,
                dot_color: None,
            });
        }
        quick.push(ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Midnight".to_owned()
            } else {
                "Frost".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        });
        quick.push(ChipSpec {
            id: "translucency:cycle",
            role: ElementRole::Button,
            label: translucency_name(aura.state.translucency).to_owned(),
            icon_glyph: None,
            active: false,
            danger: false,
            dot_color: None,
        });
        let is_fs = aura.state.snapshot.display_mode == DisplayMode::Fullscreen;
        quick.push(ChipSpec {
            id: if is_fs {
                "mode:windowed"
            } else {
                "mode:fullscreen"
            },
            role: ElementRole::Chip,
            label: if is_fs {
                "Window".to_owned()
            } else {
                "Full".to_owned()
            },
            icon_glyph: Some(if is_fs {
                icon::EXIT_FULLSCREEN
            } else {
                icon::FULLSCREEN
            }),
            active: is_fs,
            danger: false,
            dot_color: None,
        });
        draw_chip_row(
            canvas,
            aura,
            glass_bg,
            [inner_x, y, inner_w, TOUCH_HIT_PX],
            TIGHT_GAP,
            &quick,
        );
        y += TOUCH_HIT_PX + 8.0;
    }

    // Optional policy-gated Shell Switcher row.
    if aura.state.shell_policy.can_switch() && y + TOUCH_HIT_PX <= bottom {
        draw_shell_switcher_strip(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
        y += TOUCH_HIT_PX + 8.0;
    }

    // Compact Workspace Dock row (fits 5 crisp touch tiles cleanly across 350px).
    if y + TOUCH_HIT_PX <= bottom {
        draw_compact_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
    }

    canvas.end_region();
}

/// Draws the compact landscape phone Tier-1 sheet (`844x390`, `touch = true`, `safe = 756x369`).
fn draw_mobile_landscape_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    draw_capsule_shell(canvas, aura, rect, 18.0);

    let pad = 8.0;
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    // Header row (48px touch height).
    canvas.begin_region(
        RegionKind::Chrome,
        "Aura Landscape Header",
        [
            rect[0],
            rect[1],
            rect[2],
            (pad + TOUCH_HIT_PX + 6.0).min(rect[3]),
        ],
    );
    let close_w = TOUCH_HIT_PX;
    let tune_w = 128.0;
    let theme_w = 80.0;
    let glass_w = 78.0;
    let right_w = theme_w + glass_w + tune_w + close_w + TIGHT_GAP * 3.0;
    let brand_w = (inner_w - right_w - GAP).max(96.0);
    draw_brand_lockup(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, brand_w, TOUCH_HIT_PX],
        true,
    );

    let mut bx = inner_x + inner_w - right_w;
    draw_glass_chip(
        canvas,
        aura,
        glass_bg,
        [bx, y, theme_w, TOUCH_HIT_PX],
        &ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Dark".to_owned()
            } else {
                "Light".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        },
    );
    bx += theme_w + TIGHT_GAP;
    draw_glass_chip(
        canvas,
        aura,
        glass_bg,
        [bx, y, glass_w, TOUCH_HIT_PX],
        &ChipSpec {
            id: "translucency:cycle",
            role: ElementRole::Button,
            label: translucency_name(aura.state.translucency).to_owned(),
            icon_glyph: None,
            active: false,
            danger: false,
            dot_color: None,
        },
    );
    bx += glass_w + TIGHT_GAP;
    draw_pearl_cta_button(
        canvas,
        aura,
        [bx, y, tune_w, TOUCH_HIT_PX],
        "drawer:toggle",
        "Tune Manually",
        aura.state.drawer_open,
    );
    bx += tune_w + TIGHT_GAP;
    draw_icon_close_button(
        canvas,
        aura,
        glass_bg,
        [bx, y, close_w, TOUCH_HIT_PX],
        "close_dashboard",
    );
    y += TOUCH_HIT_PX + 8.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < TOUCH_HIT_PX {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Aura Landscape Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);

    // Row 1: Compact Hero Health + 5 Stream Toggles (54px).
    let hero_h = 54.0;
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            false,
        );
        y += hero_h + 8.0;
    }

    // Row 2: 4 Presets inline (50px).
    if !aura.state.presets.presets.is_empty() && y + 50.0 <= bottom {
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let cols = presets.len().max(1);
        let card_w = (inner_w - TIGHT_GAP * ((cols - 1) as f32)) / (cols as f32);
        for (idx, preset) in presets.iter().enumerate() {
            let cx = inner_x + (idx as f32) * (card_w + TIGHT_GAP);
            draw_compact_preset_pill(canvas, aura, glass_bg, preset, idx, [cx, y, card_w, 50.0]);
        }
        y += 50.0 + 8.0;
    }

    // Row 3: Display Modes + Recording + Shell Switcher (or dedicated Shell Switcher row).
    if y + TOUCH_HIT_PX <= bottom {
        if aura.state.shell_policy.can_switch() {
            let mode_w = (inner_w * 0.44).max(200.0);
            let shell_w = (inner_w - mode_w - GAP).max(200.0);
            draw_display_modes_strip(canvas, aura, glass_bg, [inner_x, y, mode_w, TOUCH_HIT_PX]);
            draw_shell_switcher_strip(
                canvas,
                aura,
                glass_bg,
                [inner_x + mode_w + GAP, y, shell_w, TOUCH_HIT_PX],
            );
        } else {
            draw_display_modes_strip(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
        }
        y += TOUCH_HIT_PX + 8.0;
    }

    // Row 4: Workspace Dock (48px).
    if y + TOUCH_HIT_PX <= bottom {
        draw_workspace_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
    }

    canvas.end_region();
}

/// Paints the frosted glass outer capsule shell and optional subtle GPU aurora ambient glows.
fn draw_capsule_shell(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4], radius: f32) {
    if canvas.is_gpu() {
        let glow_a = if aura.theme.dark { 34 } else { 22 };
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.22, rect[1] + rect[3] * 0.14],
            rect[2] * 0.36,
            PEARL_VIOLET.with_alpha(glow_a),
        );
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.80, rect[1] + rect[3] * 0.22],
            rect[2] * 0.32,
            PEARL_ROSE.with_alpha(glow_a),
        );
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.55, rect[1] + rect[3] * 0.88],
            rect[2] * 0.30,
            PEARL_AQUA.with_alpha(glow_a.saturating_sub(8)),
        );
    }

    ui_kit::glass_panel(
        canvas,
        rect,
        radius,
        aura.theme.capsule_top,
        aura.theme.capsule_bot,
        aura.theme.border_strong,
        aura.theme.specular_alpha,
        if canvas.is_gpu() {
            aura.theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
}

/// Draws the desktop/tablet Tier-1 capsule header with iridescent emblem, `AURA` title, `Selkies`
/// pill, mono session subtitle, iridescent `Tune Manually` CTA, and circular Close button.
fn draw_desktop_header(canvas: &mut Canvas, aura: &AuraCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let touch = aura.metrics.touch;
    let btn_h = if touch { TOUCH_HIT_PX } else { 34.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let close_w = if touch { TOUCH_HIT_PX } else { 34.0 };
    let tune_label = if aura.state.drawer_open {
        "Hide Controls"
    } else {
        "Tune Manually"
    };
    let tune_w = if touch { 148.0 } else { 132.0 };
    let right_w = tune_w + GAP + close_w;
    let brand_w = (rect[2] - right_w - 12.0).max(120.0);

    draw_brand_lockup(
        canvas,
        aura,
        parent_bg,
        [rect[0], rect[1], brand_w, rect[3]],
        false,
    );

    let tune_x = rect[0] + rect[2] - right_w;
    draw_pearl_cta_button(
        canvas,
        aura,
        [tune_x, btn_y, tune_w, btn_h],
        "drawer:toggle",
        tune_label,
        aura.state.drawer_open,
    );

    let close_x = tune_x + tune_w + GAP;
    draw_icon_close_button(
        canvas,
        aura,
        parent_bg,
        [close_x, btn_y, close_w, btn_h],
        "close_dashboard",
    );
}

/// Draws the iridescent emblem, `AURA` title, `Selkies` badge pill, and mono session subtitle.
fn draw_brand_lockup(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact: bool,
) {
    let emblem_sz = if compact { 30.0 } else { 34.0 };
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    let emblem_rect = [rect[0], emblem_y, emblem_sz, emblem_sz];
    if canvas.is_gpu() {
        canvas.radial_glow(
            [rect[0] + emblem_sz * 0.5, emblem_y + emblem_sz * 0.5],
            emblem_sz * 0.9,
            PEARL_VIOLET.with_alpha(78),
        );
    }
    canvas.grad_h(emblem_rect, emblem_sz * 0.34, PEARL_ROSE, PEARL_AQUA);
    canvas.icon(emblem_rect, emblem_sz * 0.56, icon::SPARKLE, PEARL_INK);

    let tx = rect[0] + emblem_sz + 10.0;
    let tw = (rect[0] + rect[2] - tx).max(36.0);
    let title_col = if aura.theme.dark {
        PEARL_VIOLET
    } else {
        aura.theme.accent_ink
    };
    let fg_title = if title_col.contrast_ratio(parent_bg) >= 4.5 {
        title_col
    } else {
        best_ink(parent_bg, aura.palette)
    };

    let title_sz: f32 = if compact { 14.0 } else { 15.0 };
    let top_h = (title_sz + 4.0).min(rect[3] * 0.56);
    let top_y = rect[1] + if rect[3] >= 34.0 { 2.0 } else { 0.0 };
    let (aura_w, _) = canvas.measure_text_face(Face::Bold, title_sz, "AURA");
    let aura_box = [tx, top_y, aura_w.min(tw), top_h];
    let fit_aura = canvas.fit_text_face(Face::Bold, title_sz, "AURA", aura_box[2]);
    let _ = canvas.text_clipped_face(
        aura_box,
        title_sz,
        Face::Bold,
        fg_title,
        TextAlign::Left,
        &fit_aura,
    );

    // Subtle "Selkies" pill right beside AURA when horizontal space permits.
    let pill_x = tx + aura_w + 8.0;
    let pill_w = 54.0;
    if pill_x + pill_w <= rect[0] + rect[2] {
        let pill_h = 18.0;
        let pill_y = top_y + (top_h - pill_h) * 0.5;
        let pill_bg = aura.theme.chip_bg.blend_over(parent_bg);
        let pill_fg = best_muted_ink(pill_bg, &aura.theme, aura.palette);
        ui_kit::badge_pill(
            canvas,
            [pill_x, pill_y, pill_w, pill_h],
            "Selkies",
            pill_fg,
            aura.theme.chip_bg,
            aura.theme.border,
        );
    }

    // Mono subtitle underneath ("Display 1 · Wayland · Zero-Copy · WebRTC").
    let sub_y = top_y + top_h + 1.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 11.0 {
        let proto = match aura.state.snapshot.transport {
            TransportKind::WebSockets => "WebSockets",
            TransportKind::WebRtc => "WebRTC",
        };
        let sub_text = if tw >= 220.0 {
            format!("Display 1 · Wayland · Zero-Copy · {proto}")
        } else {
            format!("Display 1 · {proto}")
        };
        let sub_sz = 10.5_f32.min(sub_h);
        let fit_sub = canvas.fit_text_face(Face::Mono, sub_sz, &sub_text, tw);
        let sub_fg = best_muted_ink(parent_bg, &aura.theme, aura.palette);
        let _ = canvas.text_clipped_face(
            [tx, sub_y, tw, sub_h],
            sub_sz,
            Face::Mono,
            sub_fg,
            TextAlign::Left,
            &fit_sub,
        );
    }

    canvas.tag_element(
        "aura_title",
        ElementRole::Label,
        "AURA",
        rect,
        false,
        false,
        Some(fg_title),
        Some(parent_bg),
    );
}

/// Draws the recessed Hero Health Card with smooth [`Canvas::arc_ring`] FPS gauge, connection
/// status headline, mono telemetry metadata, glowing stream toggle pills, and Detailed Stats CTA.
fn draw_hero_health_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
    stacked: bool,
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);

    ui_kit::glass_panel(
        canvas,
        rect,
        16.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad_x = if stacked { 10.0 } else { 14.0 };
    let pad_y = if rect[3] < 60.0 { 4.0 } else { 10.0 };
    let inner_x = rect[0] + pad_x;
    let inner_w = (rect[2] - pad_x * 2.0).max(120.0);

    let latest = aura.state.telemetry.latest();
    let fps = latest.map_or(aura.state.snapshot.telemetry.fps, |s| s.fps);
    let rtt = latest.map_or(aura.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
    let kbps = latest.map_or(aura.state.snapshot.telemetry.video_bitrate_kbps, |s| {
        s.video_bitrate_kbps
    });
    let mbps = (kbps as f32) / 1000.0;
    let ring_col = status_color(aura.state.snapshot.status, &aura.theme);
    let ring_end = if matches!(aura.state.snapshot.status, ConnectionStatus::Connected) {
        PEARL_AQUA
    } else {
        ring_col
    };
    let health_frac = if matches!(aura.state.snapshot.status, ConnectionStatus::Connected) {
        (fps / 60.0).clamp(0.18, 1.0)
    } else {
        0.2
    };

    let streams = stream_toggle_specs(aura.state, ctx, &aura.theme);

    if stacked {
        // Portrait phone / narrow touch tablet: ring + status on top, 5 stream pills below.
        let top_h = (rect[3] - TOUCH_HIT_PX - pad_y * 2.0 - 6.0).max(40.0);
        let ring_r = ((top_h - 4.0) * 0.5).clamp(16.0, 24.0);
        let ring_cx = inner_x + ring_r + 2.0;
        let ring_cy = rect[1] + pad_y + top_h * 0.5;
        draw_health_ring_with_fps(
            canvas,
            aura,
            [ring_cx, ring_cy],
            ring_r,
            health_frac,
            ring_col,
            ring_end,
            fps,
            fg,
        );

        let info_x = ring_cx + ring_r + 12.0;
        let info_w = (inner_x + inner_w - info_x).max(40.0);
        draw_health_copy(
            canvas,
            aura,
            [info_x, rect[1] + pad_y, info_w, top_h],
            ring_col,
            fps,
            rtt,
            mbps,
            fg,
            muted,
        );

        let pills_y = rect[1] + rect[3] - pad_y - TOUCH_HIT_PX;
        draw_chip_row(
            canvas,
            aura,
            card_bg,
            [inner_x, pills_y, inner_w, TOUCH_HIT_PX],
            TIGHT_GAP,
            &streams,
        );
    } else {
        // Wide desktop / tablet / landscape phone: left ring + status, right stream pills (+ stats CTA).
        let touch = aura.metrics.touch;
        let ring_r = if rect[3] < 60.0 {
            19.0
        } else if touch {
            24.0
        } else {
            27.0
        };
        let ring_cx = inner_x + ring_r + 2.0;
        let ring_cy = rect[1] + rect[3] * 0.5;
        draw_health_ring_with_fps(
            canvas,
            aura,
            [ring_cx, ring_cy],
            ring_r,
            health_frac,
            ring_col,
            ring_end,
            fps,
            fg,
        );

        let show_stats_btn = !touch && rect[3] >= 78.0 && inner_w >= 620.0;
        let pills_h = if touch { TOUCH_HIT_PX } else { 30.0 };
        let pills_w = if touch {
            (inner_w * 0.56).clamp(276.0, 460.0)
        } else {
            (inner_w * 0.48).clamp(290.0, 380.0)
        };
        let pills_x = inner_x + inner_w - pills_w;
        let info_x = ring_cx + ring_r + 14.0;
        let info_w = (pills_x - info_x - 10.0).max(80.0);
        draw_health_copy(
            canvas,
            aura,
            [info_x, rect[1] + pad_y, info_w, rect[3] - pad_y * 2.0],
            ring_col,
            fps,
            rtt,
            mbps,
            fg,
            muted,
        );

        if show_stats_btn {
            let top_y = rect[1] + 9.0;
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [pills_x, top_y, pills_w, pills_h],
                TIGHT_GAP,
                &streams,
            );

            let stats_w = 172.0_f32.min(pills_w);
            let stats_h = 26.0;
            let stats_x = inner_x + inner_w - stats_w;
            let stats_y = rect[1] + rect[3] - 9.0 - stats_h;
            draw_glass_chip(
                canvas,
                aura,
                card_bg,
                [stats_x, stats_y, stats_w, stats_h],
                &ChipSpec {
                    id: "modal:diagnostics",
                    role: ElementRole::Button,
                    label: "Detailed Stats".to_owned(),
                    icon_glyph: Some(icon::ACTIVITY),
                    active: false,
                    danger: false,
                    dot_color: None,
                },
            );
        } else {
            let pills_y = rect[1] + (rect[3] - pills_h) * 0.5;
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [pills_x, pills_y, pills_w, pills_h],
                TIGHT_GAP,
                &streams,
            );
        }
    }

    canvas.tag_element(
        "aura_health_ring",
        ElementRole::Chart,
        &format!("{fps:.0} FPS {rtt:.0} ms"),
        [rect[0], rect[1], 140.0_f32.min(rect[2]), rect[3]],
        false,
        false,
        Some(fg),
        Some(card_bg),
    );
}

/// Draws the antialiased circular FPS health ring and centered bold FPS numeral.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper groups circular gauge geometry, angular gradient colors, and FPS readout"
)]
fn draw_health_ring_with_fps(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    center: [f32; 2],
    radius: f32,
    frac: f32,
    start_col: Color,
    end_col: Color,
    fps: f32,
    fg: Color,
) {
    if canvas.is_gpu() {
        canvas.radial_glow(center, radius * 1.45, start_col.with_alpha(52));
    }
    let track = if aura.theme.dark {
        Color::rgba(255, 255, 255, 24)
    } else {
        Color::rgba(20, 30, 52, 26)
    };
    canvas.arc_ring(center, radius, 4.5, frac, track, start_col, end_col);

    let fps_str = format!("{fps:.0}");
    let sz = (radius * 0.56).clamp(11.0, 14.0);
    let inner_box = [
        center[0] - radius * 0.72,
        center[1] - sz * 0.6,
        radius * 1.44,
        sz * 1.2,
    ];
    let fitted = canvas.fit_text_face(Face::MonoBold, sz, &fps_str, inner_box[2]);
    let _ = canvas.text_clipped_face(
        inner_box,
        sz,
        Face::MonoBold,
        fg,
        TextAlign::Center,
        &fitted,
    );
}

/// Draws the connection quality headline (`Crystal Clear`) and mono stream metadata line.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper formats connection health headline and live telemetry readout"
)]
fn draw_health_copy(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    rect: [f32; 4],
    dot_col: Color,
    fps: f32,
    rtt: f32,
    mbps: f32,
    fg: Color,
    muted: Color,
) {
    let headline = connection_headline(aura.state, fps);
    let title_sz: f32 = if rect[3] < 44.0 { 13.0 } else { 15.0 };
    let title_h = (title_sz + 4.0).min(rect[3] * 0.56);
    let top_y = rect[1] + ((rect[3] - (title_h + 16.0)) * 0.5).max(0.0);

    let dot_r = 4.0;
    let dot_cx = rect[0] + dot_r;
    let dot_cy = top_y + title_h * 0.5;
    if canvas.is_gpu() {
        canvas.radial_glow([dot_cx, dot_cy], 10.0, dot_col.with_alpha(115));
    }
    canvas.circle([dot_cx, dot_cy], dot_r, dot_col);

    let text_x = rect[0] + dot_r * 2.0 + 7.0;
    let text_w = (rect[0] + rect[2] - text_x).max(20.0);
    let fit_title = canvas.fit_text_face(Face::Bold, title_sz, headline, text_w);
    let _ = canvas.text_clipped_face(
        [text_x, top_y, text_w, title_h],
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );

    let sub_y = top_y + title_h + 2.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 11.0 {
        let sub_sz = 11.0_f32.min(sub_h);
        let meta = if rect[2] >= 220.0 {
            format!("{fps:.0} fps · {rtt:.0} ms · {mbps:.1} Mbps · H265 HW")
        } else {
            format!("{fps:.0} fps · {rtt:.0} ms · {mbps:.1}M")
        };
        let fit_meta = canvas.fit_text_face(Face::Mono, sub_sz, &meta, rect[2]);
        let _ = canvas.text_clipped_face(
            [rect[0], sub_y, rect[2], sub_h],
            sub_sz,
            Face::Mono,
            muted,
            TextAlign::Left,
            &fit_meta,
        );
    }
}

/// Draws one vertical Experience Profile bento card with rounded icon square, bold label, 1-2 line
/// summary, and mono technical spec footer.
fn draw_vertical_preset_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    idx: usize,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = aura.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = aura.focused_id == Some(id.as_str());

    let (top_fill, bot_fill) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() {
        if active {
            canvas.radial_glow(
                [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.35],
                rect[2] * 0.62,
                PEARL_VIOLET.with_alpha(46),
            );
        }
        if focused {
            canvas.focus_glow(rect, 14.0, 9.0, aura.palette.focus_halo.with_alpha(150));
        }
    }

    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        aura.theme.border
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        top_fill,
        bot_fill,
        border,
        if active {
            aura.theme.specular_alpha
        } else {
            aura.theme.specular_alpha / 2
        },
        Color::TRANSPARENT,
    );
    if focused || active {
        canvas.outline(rect, 14.0, if focused { 2.0 } else { 1.5 }, border);
    }

    let pad = if rect[3] < 106.0 { 9.0 } else { 11.0 };
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(20.0);
    let mut cy = rect[1] + pad;

    // Top-left icon square (iridescent gradient when active).
    let ico_sz = if rect[3] < 106.0 { 24.0 } else { 28.0 };
    let ico_rect = [ix, cy, ico_sz, ico_sz];
    let glyph = preset_icon(preset, idx);
    if active {
        canvas.grad_h(ico_rect, 8.0, PEARL_ROSE, PEARL_AQUA);
        canvas.icon(ico_rect, ico_sz * 0.58, glyph, PEARL_INK);
    } else {
        canvas.rounded_rect(ico_rect, 8.0, aura.theme.chip_bg);
        canvas.outline(ico_rect, 8.0, 1.0, aura.theme.border);
        canvas.icon(ico_rect, ico_sz * 0.56, glyph, fg);
    }
    cy += ico_sz + 7.0;

    // Bold preset label.
    let name_sz = if rect[3] < 106.0 { 12.0 } else { 13.0 };
    let name_h = name_sz + 3.0;
    let fit_name = canvas.fit_text_face(Face::Bold, name_sz, &preset.label, iw);
    let _ = canvas.text_clipped_face(
        [ix, cy, iw, name_h],
        name_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_name,
    );
    cy += name_h + 3.0;

    // Footer spec line pinned to bottom of card.
    let spec_sz = 10.0;
    let spec_h = 13.0;
    let spec_y = rect[1] + rect[3] - pad - spec_h;
    let spec_text = preset_spec_footer(preset);
    let spec_col = if active && aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        muted
    };
    let fit_spec = canvas.fit_text_face(Face::Mono, spec_sz, &spec_text, iw);
    let _ = canvas.text_clipped_face(
        [ix, spec_y, iw, spec_h],
        spec_sz,
        Face::Mono,
        spec_col,
        TextAlign::Left,
        &fit_spec,
    );

    // 1-2 line summary between name and footer when vertical room allows.
    let summary_avail = spec_y - cy - 3.0;
    if summary_avail >= 12.0 {
        let sum_sz = 10.5;
        let line_h: f32 = 13.0;
        let clean_sum = clean_preset_summary(&preset.summary);
        if summary_avail >= line_h * 2.0 {
            let (l1, l2) = wrap_two_lines(canvas, Face::Regular, sum_sz, &clean_sum, iw);
            let _ = canvas.text_clipped_face(
                [ix, cy, iw, line_h],
                sum_sz,
                Face::Regular,
                muted,
                TextAlign::Left,
                &l1,
            );
            if let Some(second) = l2 {
                let _ = canvas.text_clipped_face(
                    [ix, cy + line_h, iw, line_h],
                    sum_sz,
                    Face::Regular,
                    muted,
                    TextAlign::Left,
                    &second,
                );
            }
        } else {
            let single = canvas.fit_text_face(Face::Regular, sum_sz, &clean_sum, iw);
            let _ = canvas.text_clipped_face(
                [ix, cy, iw, line_h.min(summary_avail)],
                sum_sz,
                Face::Regular,
                muted,
                TextAlign::Left,
                &single,
            );
        }
    }

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &preset.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a compact horizontal preset pill for short landscape mobile screens.
fn draw_compact_preset_pill(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    idx: usize,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = aura.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = aura.focused_id == Some(id.as_str());
    let (top_fill, bot_fill) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 12.0, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        aura.theme.border
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let ico_sz = 24.0;
    let ico_rect = [
        rect[0] + 8.0,
        rect[1] + (rect[3] - ico_sz) * 0.5,
        ico_sz,
        ico_sz,
    ];
    let glyph = preset_icon(preset, idx);
    if active {
        canvas.grad_h(ico_rect, 7.0, PEARL_ROSE, PEARL_AQUA);
        canvas.icon(ico_rect, 14.0, glyph, PEARL_INK);
    } else {
        canvas.rounded_rect(ico_rect, 7.0, aura.theme.chip_bg);
        canvas.icon(ico_rect, 14.0, glyph, fg);
    }

    let tx = ico_rect[0] + ico_sz + 8.0;
    let tw = (rect[0] + rect[2] - tx - 8.0).max(20.0);
    let fit_name = canvas.fit_text_face(Face::Bold, 12.0, &preset.label, tw);
    let _ = canvas.text_clipped_face(
        [tx, rect[1] + 8.0, tw, 16.0],
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_name,
    );
    let spec = preset_spec_footer(preset);
    let fit_spec = canvas.fit_text_face(Face::Mono, 9.5, &spec, tw);
    let _ = canvas.text_clipped_face(
        [tx, rect[1] + 27.0, tw, 13.0],
        9.5,
        Face::Mono,
        muted,
        TextAlign::Left,
        &fit_spec,
    );

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &preset.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws Quick Controls Card 1 (`Audio & Volume`): speaker icon, real `ui_kit::slider_bar`, and
/// quick Mic / Webcam toggle pills.
fn draw_audio_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 11.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;

    let audio_on = setting_bool(aura.state, ctx, "audio_enabled", true);
    let vol_pct = setting_f32(aura.state, ctx, "audio.volume", 85.0).clamp(0.0, 100.0);
    let vol_label = if audio_on {
        format!("{vol_pct:.0}%")
    } else {
        "Muted".to_owned()
    };

    // Card header.
    let hdr_h = 18.0;
    let val_w = 48.0;
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Audio & Volume", iw - val_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw - val_w - 4.0, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let fit_val = canvas.fit_text_face(Face::Mono, 11.0, &vol_label, val_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - val_w, rect[1] + pad, val_w, hdr_h],
        11.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_val,
    );

    // Interactive volume slider row.
    let slider_hit_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let slider_y = rect[1] + pad + hdr_h + 8.0;
    let slider_hit = [ix, slider_y, iw, slider_hit_h];
    let slider_focused = aura.focused_id == Some("control:audio.volume");
    if slider_focused {
        if canvas.is_gpu() {
            canvas.focus_glow(
                slider_hit,
                10.0,
                7.0,
                aura.palette.focus_halo.with_alpha(140),
            );
        }
        canvas.outline(slider_hit, 10.0, 1.5, aura.palette.focus_halo);
    }

    let ico_sz = 26.0;
    let ico_rect = [
        ix + 2.0,
        slider_y + (slider_hit_h - ico_sz) * 0.5,
        ico_sz,
        ico_sz,
    ];
    canvas.rounded_rect(ico_rect, 8.0, aura.theme.chip_bg);
    canvas.icon(
        ico_rect,
        15.0,
        if audio_on {
            icon::SPEAKER
        } else {
            icon::SPEAKER_SLASH
        },
        if audio_on { fg } else { muted },
    );

    let bar_x = ico_rect[0] + ico_sz + 8.0;
    let bar_w = (ix + iw - bar_x - 4.0).max(24.0);
    let bar_h = 20.0;
    let bar_y = slider_y + (slider_hit_h - bar_h) * 0.5;
    ui_kit::slider_bar(
        canvas,
        [bar_x, bar_y, bar_w, bar_h],
        if audio_on { vol_pct / 100.0 } else { 0.0 },
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        Color::WHITE,
        slider_focused,
    );
    canvas.tag_element(
        "control:audio.volume",
        ElementRole::Slider,
        "Volume",
        slider_hit,
        slider_focused,
        true,
        Some(fg),
        Some(card_bg),
    );

    // Bottom Mic & Webcam pills.
    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + rect[3] - pad - btn_h;
    if btn_y >= slider_y + slider_hit_h + 4.0 {
        let mic_on = setting_bool(aura.state, ctx, "microphone_enabled", false);
        let cam_on = setting_bool(aura.state, ctx, "webcam_enabled", false);
        let pills = [
            ChipSpec {
                id: "control:audio.microphone_toggle",
                role: ElementRole::Toggle,
                label: if mic_on {
                    "Mic On".to_owned()
                } else {
                    "Mic Off".to_owned()
                },
                icon_glyph: Some(if mic_on { icon::MIC } else { icon::MIC_SLASH }),
                active: mic_on,
                danger: false,
                dot_color: None,
            },
            ChipSpec {
                id: "control:media.webcam_toggle",
                role: ElementRole::Toggle,
                label: if cam_on {
                    "Webcam On".to_owned()
                } else {
                    "Webcam Off".to_owned()
                },
                icon_glyph: Some(icon::CAMERA),
                active: cam_on,
                danger: false,
                dot_color: None,
            },
        ];
        draw_chip_row(
            canvas,
            aura,
            card_bg,
            [ix, btn_y, iw, btn_h],
            TIGHT_GAP,
            &pills,
        );
    }
}

/// Draws a single compact audio slider strip for mobile portrait screens.
fn draw_compact_audio_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    let focused = aura.focused_id == Some("control:audio.volume");

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 12.0, 7.0, aura.palette.focus_halo.with_alpha(140));
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        if focused {
            aura.palette.focus_halo
        } else {
            aura.theme.border
        },
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let audio_on = setting_bool(aura.state, ctx, "audio_enabled", true);
    let vol_pct = setting_f32(aura.state, ctx, "audio.volume", 85.0).clamp(0.0, 100.0);
    let ico_rect = [rect[0] + 10.0, rect[1] + (rect[3] - 28.0) * 0.5, 28.0, 28.0];
    canvas.rounded_rect(ico_rect, 8.0, aura.theme.chip_bg);
    canvas.icon(
        ico_rect,
        15.0,
        if audio_on {
            icon::SPEAKER
        } else {
            icon::SPEAKER_SLASH
        },
        if audio_on { fg } else { muted },
    );

    let val_w = 42.0;
    let val_x = rect[0] + rect[2] - 10.0 - val_w;
    let val_str = if audio_on {
        format!("{vol_pct:.0}%")
    } else {
        "Mute".to_owned()
    };
    let fit_val = canvas.fit_text_face(Face::Mono, 11.0, &val_str, val_w);
    let _ = canvas.text_clipped_face(
        [val_x, rect[1] + (rect[3] - 16.0) * 0.5, val_w, 16.0],
        11.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_val,
    );

    let bar_x = ico_rect[0] + 36.0;
    let bar_w = (val_x - bar_x - 8.0).max(32.0);
    ui_kit::slider_bar(
        canvas,
        [bar_x, rect[1] + (rect[3] - 20.0) * 0.5, bar_w, 20.0],
        if audio_on { vol_pct / 100.0 } else { 0.0 },
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        Color::WHITE,
        focused,
    );
    canvas.tag_element(
        "control:audio.volume",
        ElementRole::Slider,
        "Volume",
        rect,
        focused,
        true,
        Some(fg),
        Some(card_bg),
    );
}

/// Draws Quick Controls Card 2 (`Capture & Focus`): Record MP4, Windowed/Fullscreen,
/// capability-gated Seamless, and Gaming Mode.
fn draw_capture_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 11.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;
    let hdr_h = 18.0;
    let status_txt = if aura.state.recording.active {
        "REC"
    } else {
        "Ready"
    };
    let status_w = 46.0;
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Capture & Focus", iw - status_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw - status_w - 4.0, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let status_col = if aura.state.recording.active {
        aura.theme.rose_danger
    } else {
        muted
    };
    let fit_st = canvas.fit_text_face(Face::Mono, 10.5, status_txt, status_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - status_w, rect[1] + pad, status_w, hdr_h],
        10.5,
        Face::Mono,
        status_col,
        TextAlign::Right,
        &fit_st,
    );

    let row_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let r1_y = rect[1] + pad + hdr_h + 8.0;
    let r2_y = r1_y + row_h + 7.0;

    let mut row1 = Vec::new();
    if aura.state.snapshot.capabilities.supports_recording {
        row1.push(ChipSpec {
            id: "recording:toggle",
            role: ElementRole::Toggle,
            label: if aura.state.recording.active {
                "Stop REC".to_owned()
            } else {
                "Record MP4".to_owned()
            },
            icon_glyph: None,
            active: aura.state.recording.active,
            danger: aura.state.recording.active,
            dot_color: Some(if aura.state.recording.active {
                aura.theme.rose_danger
            } else {
                muted
            }),
        });
    }
    row1.push(ChipSpec {
        id: "mode:windowed",
        role: ElementRole::Chip,
        label: aura.translator.tl("display.windowed"),
        icon_glyph: None,
        active: aura.state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        dot_color: None,
    });
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, r1_y, iw, row_h],
        TIGHT_GAP,
        &row1,
    );

    if r2_y + row_h <= rect[1] + rect[3] - pad + 2.0 {
        let gaming_on = setting_bool(aura.state, ctx, "input.gaming_mode", false);
        let mut row2 = vec![ChipSpec {
            id: "mode:fullscreen",
            role: ElementRole::Chip,
            label: aura.translator.tl("display.fullscreen"),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            dot_color: None,
        }];
        if aura.state.snapshot.capabilities.supports_seamless {
            row2.push(ChipSpec {
                id: "mode:seamless",
                role: ElementRole::Chip,
                label: "Seamless".to_owned(),
                icon_glyph: None,
                active: aura.state.snapshot.display_mode == DisplayMode::Seamless,
                danger: false,
                dot_color: None,
            });
        }
        if !touch || row2.len() < 2 {
            row2.push(ChipSpec {
                id: "control:input.gaming_mode",
                role: ElementRole::Toggle,
                label: if row2.len() >= 2 {
                    "Gaming".to_owned()
                } else {
                    "Gaming Mode".to_owned()
                },
                icon_glyph: None,
                active: gaming_on,
                danger: false,
                dot_color: None,
            });
        }
        draw_chip_row(
            canvas,
            aura,
            card_bg,
            [ix, r2_y, iw, row_h],
            TIGHT_GAP,
            &row2,
        );
    }
}

/// Draws a combined Capture & Glass Theme card when narrow touch tablet splits Quick Controls into
/// two wide columns so every button stays >= 48px wide.
fn draw_capture_and_theme_compact_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let hdr_h = 18.0;
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Display & Glass", iw);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );

    let r1_y = rect[1] + pad + hdr_h + 6.0;
    let mut row1 = Vec::new();
    if aura.state.snapshot.capabilities.supports_recording {
        row1.push(ChipSpec {
            id: "recording:toggle",
            role: ElementRole::Toggle,
            label: if aura.state.recording.active {
                "REC".to_owned()
            } else {
                "Rec".to_owned()
            },
            icon_glyph: Some(icon::RECORD),
            active: aura.state.recording.active,
            danger: aura.state.recording.active,
            dot_color: None,
        });
    }
    row1.push(ChipSpec {
        id: "mode:windowed",
        role: ElementRole::Chip,
        label: "Window".to_owned(),
        icon_glyph: None,
        active: aura.state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        dot_color: None,
    });
    row1.push(ChipSpec {
        id: "mode:fullscreen",
        role: ElementRole::Chip,
        label: "Full".to_owned(),
        icon_glyph: None,
        active: aura.state.snapshot.display_mode == DisplayMode::Fullscreen,
        danger: false,
        dot_color: None,
    });
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, r1_y, iw, TOUCH_HIT_PX],
        TIGHT_GAP,
        &row1,
    );

    let r2_y = r1_y + TOUCH_HIT_PX + 6.0;
    if r2_y + TOUCH_HIT_PX <= rect[1] + rect[3] - pad + 2.0 {
        let row2 = [
            ChipSpec {
                id: "theme:toggle",
                role: ElementRole::Button,
                label: if aura.state.theme_dark {
                    "Midnight".to_owned()
                } else {
                    "Frost".to_owned()
                },
                icon_glyph: Some(if aura.state.theme_dark {
                    icon::MOON
                } else {
                    icon::SUN
                }),
                active: false,
                danger: false,
                dot_color: None,
            },
            ChipSpec {
                id: "translucency:cycle",
                role: ElementRole::Button,
                label: translucency_name(aura.state.translucency).to_owned(),
                icon_glyph: None,
                active: false,
                danger: false,
                dot_color: None,
            },
        ];
        draw_chip_row(
            canvas,
            aura,
            card_bg,
            [ix, r2_y, iw, TOUCH_HIT_PX],
            TIGHT_GAP,
            &row2,
        );
    }
}

/// Draws Quick Controls Card 3 (`Glass & Theme`): Midnight Glass / Daylight Frost toggle, 4-way
/// translucency segmented bar (`Solid | Whisper | Frosted | Crystal`), and optional policy-gated
/// inline Shell Switcher pills.
fn draw_glass_theme_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    show_shells_inline: bool,
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 11.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;

    if touch {
        // Touch tablet: header + 48px theme button + 48px 4-way translucency bar.
        let hdr_h = 18.0;
        let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Glass & Theme", iw);
        let _ = canvas.text_clipped_face(
            [ix, rect[1] + pad, iw, hdr_h],
            12.5,
            Face::Bold,
            fg,
            TextAlign::Left,
            &fit_title,
        );
        let theme_y = rect[1] + pad + hdr_h + 6.0;
        draw_glass_chip(
            canvas,
            aura,
            card_bg,
            [ix, theme_y, iw, TOUCH_HIT_PX],
            &ChipSpec {
                id: "theme:toggle",
                role: ElementRole::Button,
                label: if aura.state.theme_dark {
                    "Midnight Glass".to_owned()
                } else {
                    "Daylight Frost".to_owned()
                },
                icon_glyph: Some(if aura.state.theme_dark {
                    icon::MOON
                } else {
                    icon::SUN
                }),
                active: false,
                danger: false,
                dot_color: None,
            },
        );
        let seg_y = theme_y + TOUCH_HIT_PX + 6.0;
        if seg_y + TOUCH_HIT_PX <= rect[1] + rect[3] - pad + 2.0 {
            draw_translucency_seg_bar(canvas, aura, card_bg, [ix, seg_y, iw, TOUCH_HIT_PX]);
        }
        return;
    }

    // Desktop: title + right Theme pill on row 1, 4-way translucency bar on row 2, optional shell
    // pills on row 3.
    let theme_h = 26.0;
    let theme_w = 118.0_f32.min(iw * 0.56);
    let title_w = (iw - theme_w - 6.0).max(40.0);
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Glass & Theme", title_w);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, title_w, theme_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    draw_glass_chip(
        canvas,
        aura,
        card_bg,
        [ix + iw - theme_w, rect[1] + pad, theme_w, theme_h],
        &ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Midnight Glass".to_owned()
            } else {
                "Daylight Frost".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        },
    );

    let lbl_y = rect[1] + pad + theme_h + 6.0;
    let fit_sub = canvas.fit_text_face(Face::Regular, 10.5, "Translucency Depth (0 to 3)", iw);
    let _ = canvas.text_clipped_face(
        [ix, lbl_y, iw, 13.0],
        10.5,
        Face::Regular,
        muted,
        TextAlign::Left,
        &fit_sub,
    );

    let seg_y = lbl_y + 16.0;
    let seg_h = 28.0;
    draw_translucency_seg_bar(canvas, aura, card_bg, [ix, seg_y, iw, seg_h]);

    if show_shells_inline {
        let sh_y = seg_y + seg_h + 7.0;
        let sh_h = (rect[1] + rect[3] - pad - sh_y).clamp(24.0, 28.0);
        if sh_y + sh_h <= rect[1] + rect[3] - pad + 2.0 {
            draw_shell_switcher_strip(canvas, aura, card_bg, [ix, sh_y, iw, sh_h]);
        }
    }
}

/// Draws the 4-way translucency pill bar (`Solid | Whisper | Frosted | Crystal`) bound to
/// `translucency:cycle`.
fn draw_translucency_seg_bar(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let focused = aura.focused_id == Some("translucency:cycle");
    let bar_bg = aura.theme.recessed.blend_over(parent_bg);
    let fg = best_ink(bar_bg, aura.palette);
    let muted = best_muted_ink(bar_bg, &aura.theme, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 10.0, 7.0, aura.palette.focus_halo.with_alpha(145));
    }
    canvas.rounded_rect(rect, 10.0, aura.theme.recessed);
    canvas.outline(
        rect,
        10.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            aura.palette.focus_halo
        } else {
            aura.theme.border
        },
    );

    let labels = ["Solid", "Whisper", "Frosted", "Crystal"];
    let active_idx = usize::from(translucency_tier(aura.state.translucency).level());
    let inner_pad = 3.0;
    let seg_w = (rect[2] - inner_pad * 2.0) / 4.0;
    let seg_h = (rect[3] - inner_pad * 2.0).max(14.0);
    let sz = if rect[3] >= 40.0 { 11.0 } else { 10.0 };

    for (idx, &name) in labels.iter().enumerate() {
        let sx = rect[0] + inner_pad + (idx as f32) * seg_w;
        let sy = rect[1] + inner_pad;
        let is_active = idx == active_idx;
        let ink = if is_active {
            let act_bg = aura.theme.chip_bg.blend_over(bar_bg);
            canvas.rounded_rect([sx, sy, seg_w, seg_h], 7.0, aura.theme.chip_bg);
            canvas.outline([sx, sy, seg_w, seg_h], 7.0, 1.0, aura.theme.border_strong);
            best_ink(act_bg, aura.palette)
        } else {
            muted
        };
        let fit = canvas.fit_text_face(
            if is_active { Face::Bold } else { Face::Regular },
            sz,
            name,
            (seg_w - 4.0).max(8.0),
        );
        let _ = canvas.text_clipped_face(
            [sx + 2.0, sy, (seg_w - 4.0).max(8.0), seg_h],
            sz,
            if is_active { Face::Bold } else { Face::Regular },
            ink,
            TextAlign::Center,
            &fit,
        );
    }

    canvas.tag_element(
        "translucency:cycle",
        ElementRole::Button,
        translucency_name(aura.state.translucency),
        rect,
        focused,
        true,
        Some(fg),
        Some(bar_bg),
    );
}

/// Draws the policy-gated live Shell Switcher row (`shell:*`), ONLY invoked when
/// `state.shell_policy.can_switch()` is `true`.
fn draw_shell_switcher_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let policy = aura.state.shell_policy.normalized();
    let compact = rect[2] < 270.0;
    let items: Vec<ChipSpec> = policy
        .allowed
        .iter()
        .map(|&shell| ChipSpec {
            id: shell_button_id(shell),
            role: ElementRole::Chip,
            label: if compact {
                shell_short_name(shell).to_owned()
            } else {
                shell_display_name(shell, aura.translator)
            },
            icon_glyph: None,
            active: aura.state.active_shell == shell,
            danger: false,
            dot_color: None,
        })
        .collect();
    draw_chip_row(canvas, aura, parent_bg, rect, 4.0, &items);
}

/// Draws a single row of display mode chips (`Windowed`, `Fullscreen`, optional `Seamless`).
fn draw_display_modes_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut modes = vec![
        ChipSpec {
            id: "mode:windowed",
            role: ElementRole::Chip,
            label: aura.translator.tl("display.windowed"),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Windowed,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "mode:fullscreen",
            role: ElementRole::Chip,
            label: aura.translator.tl("display.fullscreen"),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            dot_color: None,
        },
    ];
    if aura.state.snapshot.capabilities.supports_seamless {
        modes.push(ChipSpec {
            id: "mode:seamless",
            role: ElementRole::Chip,
            label: "Seamless".to_owned(),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
            dot_color: None,
        });
    }
    draw_chip_row(canvas, aura, parent_bg, rect, TIGHT_GAP, &modes);
}

/// Draws the bottom-left `Touch & Gamepad` bento card (`Touch Pad` + `Soft Keys`).
fn draw_touch_gamepad_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;
    let hdr_h = if touch { 14.0 } else { 18.0 };

    let pad_state = match aura.state.touch_gamepad {
        TouchGamepadProfile::Off => "Off",
        TouchGamepadProfile::EightBit => "8-Bit",
        TouchGamepadProfile::SixteenBit => "16-Bit",
        TouchGamepadProfile::Modern => "Modern",
    };
    let st_w = 50.0;
    let fit_t = canvas.fit_text_face(Face::Bold, 12.0, "Touch & Gamepad", iw - st_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad - 2.0, iw - st_w - 4.0, hdr_h],
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );
    let fit_s = canvas.fit_text_face(Face::Mono, 10.0, pad_state, st_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - st_w, rect[1] + pad - 2.0, st_w, hdr_h],
        10.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_s,
    );

    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + rect[3] - pad - btn_h + if touch { 4.0 } else { 0.0 };
    let buttons = [
        ChipSpec {
            id: "pad_overlay:cycle",
            role: ElementRole::Toggle,
            label: "Touch Pad".to_owned(),
            icon_glyph: Some(icon::GAMEPAD),
            active: aura.state.touch_gamepad != TouchGamepadProfile::Off,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "control:input.soft_keys",
            role: ElementRole::Button,
            label: "Soft Keys".to_owned(),
            icon_glyph: Some(icon::KEYBOARD),
            active: false,
            danger: false,
            dot_color: None,
        },
    ];
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, btn_y, iw, btn_h],
        TIGHT_GAP,
        &buttons,
    );
}

/// Draws the sleek bottom-right MPRIS Now Playing Media card with iridescent album art, track
/// title, transport buttons, and glowing progress bar.
fn draw_mpris_media_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let touch = aura.metrics.touch;
    let btn_sz = if touch { TOUCH_HIT_PX } else { 32.0 };
    let ctrl_w = btn_sz * 3.0 + TIGHT_GAP * 2.0;
    let top_h = if touch { TOUCH_HIT_PX } else { 38.0 };
    let top_y = rect[1] + if touch { (rect[3] - top_h) * 0.5 } else { pad };

    // Iridescent album artwork tile.
    let art_sz = 36.0;
    let art_rect = [
        rect[0] + pad,
        top_y + (top_h - art_sz) * 0.5,
        art_sz,
        art_sz,
    ];
    if canvas.is_gpu() {
        canvas.radial_glow(
            [art_rect[0] + art_sz * 0.5, art_rect[1] + art_sz * 0.5],
            art_sz * 0.85,
            PEARL_VIOLET.with_alpha(64),
        );
    }
    canvas.grad_v(art_rect, 9.0, PEARL_VIOLET, PEARL_AQUA);
    canvas.icon(art_rect, 18.0, icon::PLAY, PEARL_INK);

    // Track metadata between artwork and transport controls.
    let info_x = art_rect[0] + art_sz + 10.0;
    let ctrl_x = rect[0] + rect[2] - pad - ctrl_w;
    let info_w = (ctrl_x - info_x - 10.0).max(40.0);
    let fit_track = canvas.fit_text_face(Face::Bold, 12.5, "Remote MPRIS Media", info_w);
    let _ = canvas.text_clipped_face(
        [info_x, top_y + 2.0, info_w, 16.0],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_track,
    );
    let fit_artist =
        canvas.fit_text_face(Face::Regular, 10.5, "Session Audio · MPRIS Bridge", info_w);
    let _ = canvas.text_clipped_face(
        [info_x, top_y + 20.0, info_w, 14.0],
        10.5,
        Face::Regular,
        muted,
        TextAlign::Left,
        &fit_artist,
    );

    // Media transport buttons (Prev, Play/Pause, Next).
    let btn_y = top_y + (top_h - btn_sz) * 0.5;
    let ctrls = [
        (
            "control:media.mpris_previous",
            icon::SKIP_BACK,
            false,
            "Prev",
        ),
        ("control:media.mpris_play_pause", icon::PAUSE, true, "Play"),
        ("control:media.mpris_next", icon::SKIP_FWD, false, "Next"),
    ];
    for (idx, (id, glyph, primary, label)) in ctrls.iter().enumerate() {
        let bx = ctrl_x + (idx as f32) * (btn_sz + TIGHT_GAP);
        let b_rect = [bx, btn_y, btn_sz, btn_sz];
        let focused = aura.focused_id == Some(*id);
        if canvas.is_gpu() && focused {
            canvas.focus_glow(b_rect, 10.0, 7.0, aura.palette.focus_halo.with_alpha(150));
        }
        let (icon_ink, bg_solid) = if *primary {
            canvas.grad_h(b_rect, 10.0, PEARL_ROSE, PEARL_VIOLET);
            if focused {
                canvas.outline(b_rect, 10.0, 2.0, aura.palette.focus_halo);
            }
            (PEARL_INK, PEARL_ROSE.lerp(PEARL_VIOLET, 0.5))
        } else {
            let fill = aura.theme.chip_bg;
            canvas.rounded_rect(b_rect, 10.0, fill);
            canvas.outline(
                b_rect,
                10.0,
                if focused { 2.0 } else { 1.0 },
                if focused {
                    aura.palette.focus_halo
                } else {
                    aura.theme.border
                },
            );
            let solid = fill.blend_over(card_bg);
            (best_ink(solid, aura.palette), solid)
        };
        canvas.icon(b_rect, 15.0, glyph, icon_ink);
        canvas.tag_element(
            id,
            ElementRole::Button,
            label,
            b_rect,
            focused,
            true,
            Some(icon_ink),
            Some(bg_solid),
        );
    }

    // Subtle media progress bar underneath on desktop.
    if !touch && rect[3] >= 70.0 {
        let bar_y = rect[1] + rect[3] - 18.0;
        let bar_x = rect[0] + pad + 34.0;
        let bar_w = (rect[2] - pad * 2.0 - 68.0).max(40.0);
        let _ = canvas.text_clipped_face(
            [rect[0] + pad, bar_y - 2.0, 30.0, 12.0],
            9.5,
            Face::Mono,
            muted,
            TextAlign::Left,
            "LIVE",
        );
        ui_kit::slider_bar(
            canvas,
            [bar_x, bar_y - 4.0, bar_w, 16.0],
            0.38,
            PEARL_ROSE,
            PEARL_VIOLET,
            aura.theme.recessed,
            Color::WHITE,
            false,
        );
        let _ = canvas.text_clipped_face(
            [rect[0] + rect[2] - pad - 30.0, bar_y - 2.0, 30.0, 12.0],
            9.5,
            Face::Mono,
            muted,
            TextAlign::Right,
            "SYNC",
        );
    }
}

/// Draws the bottom Workspace Dock row with Phosphor icons (`Files`, `Apps`, `Presets`, `Pelorus`,
/// `Pair`, capability-gated `Hub`, and `Disconnect`).
fn draw_workspace_dock_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut items = vec![
        DockSpec {
            id: "modal:files",
            label: aura.translator.tl("sections.files.title"),
            glyph: icon::FOLDER,
            danger: false,
        },
        DockSpec {
            id: "modal:apps",
            label: aura.translator.tl("sections.apps.title"),
            glyph: icon::GRID,
            danger: false,
        },
        DockSpec {
            id: "modal:presets",
            label: aura.translator.tl("presets.title"),
            glyph: icon::SPARKLE,
            danger: false,
        },
        DockSpec {
            id: "modal:pelorus",
            label: aura.translator.tl("pelorus.title"),
            glyph: icon::TERMINAL,
            danger: false,
        },
        DockSpec {
            id: "modal:pair",
            label: "Pair".to_owned(),
            glyph: icon::QR,
            danger: false,
        },
    ];
    if aura.state.snapshot.capabilities.supports_sealskin_hub {
        items.push(DockSpec {
            id: "hub:open",
            label: "Hub".to_owned(),
            glyph: icon::LAYERS,
            danger: false,
        });
    }
    items.push(DockSpec {
        id: "disconnect",
        label: if rect[2] < 600.0 {
            "Leave".to_owned()
        } else {
            aura.translator.tl("hub.disconnect")
        },
        glyph: icon::POWER,
        danger: true,
    });

    let count = items.len().max(1);
    let tile_w = (rect[2] - GAP * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tile_w + GAP);
        draw_dock_tile(
            canvas,
            aura,
            parent_bg,
            [tx, rect[1], tile_w, rect[3]],
            item,
        );
    }
}

/// Draws a 5-tile compact Workspace Dock row tailored for narrow portrait phones (`350px` wide).
fn draw_compact_dock_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut items = vec![
        DockSpec {
            id: "modal:files",
            label: "Files".to_owned(),
            glyph: icon::FOLDER,
            danger: false,
        },
        DockSpec {
            id: "modal:apps",
            label: "Apps".to_owned(),
            glyph: icon::GRID,
            danger: false,
        },
        DockSpec {
            id: "modal:pair",
            label: "Pair".to_owned(),
            glyph: icon::QR,
            danger: false,
        },
    ];
    if aura.state.snapshot.capabilities.supports_sealskin_hub {
        items.push(DockSpec {
            id: "hub:open",
            label: "Hub".to_owned(),
            glyph: icon::LAYERS,
            danger: false,
        });
    } else {
        items.push(DockSpec {
            id: "modal:presets",
            label: "Presets".to_owned(),
            glyph: icon::SPARKLE,
            danger: false,
        });
    }
    items.push(DockSpec {
        id: "disconnect",
        label: "Leave".to_owned(),
        glyph: icon::POWER,
        danger: true,
    });

    let count = items.len();
    let tile_w = (rect[2] - TIGHT_GAP * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tile_w + TIGHT_GAP);
        draw_dock_tile(
            canvas,
            aura,
            parent_bg,
            [tx, rect[1], tile_w, rect[3]],
            item,
        );
    }
}

/// Draws one icon-over-label Workspace Dock button tile.
fn draw_dock_tile(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    item: &DockSpec,
) {
    let focused = aura.focused_id == Some(item.id);
    let (top_fill, bot_fill, border_col) = if item.danger {
        let base = aura.theme.rose_danger.with_alpha(44);
        (
            base.blend_over(aura.theme.card_top),
            base.blend_over(aura.theme.card_bot),
            aura.theme.rose_danger.with_alpha(150),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot, aura.theme.border)
    };
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = if item.danger && aura.theme.rose_danger.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.rose_danger
    } else {
        best_ink(bg_solid, aura.palette)
    };

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 12.0, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else {
        border_col
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 12.0, 2.0, border);
    }

    let ico_h = (rect[3] * 0.44).clamp(16.0, 22.0);
    let ico_rect = [rect[0], rect[1] + 6.0, rect[2], ico_h];
    canvas.icon(ico_rect, 16.0, item.glyph, fg);

    let lbl_sz = 10.5;
    let lbl_y = rect[1] + rect[3] - 18.0;
    let lbl_w = (rect[2] - 8.0).max(10.0);
    let fit = canvas.fit_text_face(Face::Regular, lbl_sz, &item.label, lbl_w);
    let _ = canvas.text_clipped_face(
        [rect[0] + 4.0, lbl_y, lbl_w, 14.0],
        lbl_sz,
        Face::Regular,
        fg,
        TextAlign::Center,
        &fit,
    );

    canvas.tag_element(
        item.id,
        ElementRole::Button,
        &item.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the Tier-2 Slide-Over Glass Drawer (`All Controls & Telemetry`) with 4 pill tabs,
/// categorized `CONTROL_CATALOG` rows using real `ui_kit::toggle_switch` & `slider_bar` widgets,
/// Viewer Grants, and live telemetry sparkline, pipeline waterfall, and WS/WebRTC tiles.
fn draw_tier2_drawer(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4], standalone: bool) {
    let touch = aura.metrics.touch;
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);

    draw_capsule_shell(canvas, aura, rect, 20.0);

    let pad = if rect[3] < 420.0 { 10.0 } else { 14.0 };
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(160.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    let hdr_h = if touch && standalone {
        TOUCH_HIT_PX
    } else if standalone {
        42.0
    } else {
        40.0
    };
    let tab_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let chrome_h = pad + hdr_h + 10.0 + tab_h + 10.0;
    canvas.begin_region(
        RegionKind::Chrome,
        "Aura Drawer Header and Tabs",
        [rect[0], rect[1], rect[2], chrome_h.min(rect[3])],
    );

    draw_drawer_header(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, inner_w, hdr_h],
        standalone,
    );
    y += hdr_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 8.0;

    // 4 clean pill tabs (tab:0..3).
    let tab_specs = [
        ("tab:0", "Video", "sections.video.title"),
        ("tab:1", "Display", "sections.screen.title"),
        ("tab:2", "Input", "category.input"),
        ("tab:3", "Stats", "sections.stats.title"),
    ];
    let active_tab = aura.state.active_tab % 4;
    let tabs: Vec<ChipSpec> = tab_specs
        .iter()
        .enumerate()
        .map(|(idx, (id, en, key))| ChipSpec {
            id,
            role: ElementRole::Tab,
            label: terse_tab_label(aura.translator, en, key),
            icon_glyph: None,
            active: idx == active_tab,
            danger: false,
            dot_color: None,
        })
        .collect();
    draw_chip_row(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, inner_w, tab_h],
        TIGHT_GAP,
        &tabs,
    );
    y += tab_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 10.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < 40.0 {
        return;
    }
    let content_rect = [inner_x, y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "Aura Drawer Content", content_rect);

    match active_tab {
        0 => {
            let controls: Vec<&'static ControlSpec> = filter_controls(
                Some(ControlCategory::Video),
                "",
                aura.state.snapshot.transport,
                aura.state.snapshot.capabilities,
                false,
            )
            .into_iter()
            .filter(|spec| spec.id != "video.stream_toggle")
            .collect();
            draw_drawer_controls_list(
                canvas,
                aura,
                glass_bg,
                content_rect,
                "TRANSPORT & VIDEO QUALITY",
                &controls,
            );
        }
        1 => {
            let controls: Vec<&'static ControlSpec> = filter_controls(
                Some(ControlCategory::Display),
                "",
                aura.state.snapshot.transport,
                aura.state.snapshot.capabilities,
                false,
            )
            .into_iter()
            .filter(|spec| !matches!(spec.id, "display.fullscreen" | "display.seamless_mode"))
            .collect();
            draw_drawer_controls_list(
                canvas,
                aura,
                glass_bg,
                content_rect,
                "DISPLAY & SCALING",
                &controls,
            );
        }
        2 => draw_drawer_input_and_grants(canvas, aura, glass_bg, content_rect, standalone),
        _ => draw_drawer_stats(canvas, aura, glass_bg, content_rect),
    }

    canvas.end_region();
}

/// Draws the Tier-2 Drawer header (`All Controls & Telemetry` + subtitle + Back/Close when
/// standalone).
fn draw_drawer_header(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    standalone: bool,
) {
    let touch = aura.metrics.touch;
    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let fg = best_ink(parent_bg, aura.palette);
    let muted = best_muted_ink(parent_bg, &aura.theme, aura.palette);

    let right_w = if standalone {
        let back_w = if touch { 68.0 } else { 62.0 };
        let close_w = if touch { TOUCH_HIT_PX } else { 32.0 };
        let rec_w = if aura.state.snapshot.capabilities.supports_recording {
            if touch { 62.0 } else { 56.0 }
        } else {
            0.0
        };
        let extra = if rec_w > 0.0 { rec_w + TIGHT_GAP } else { 0.0 };
        let total = extra + back_w + TIGHT_GAP + close_w;
        let mut bx = rect[0] + rect[2] - total;
        if rec_w > 0.0 {
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [bx, btn_y, rec_w, btn_h],
                &ChipSpec {
                    id: "recording:toggle",
                    role: ElementRole::Toggle,
                    label: if aura.state.recording.active {
                        "REC".to_owned()
                    } else {
                        "Rec".to_owned()
                    },
                    icon_glyph: None,
                    active: aura.state.recording.active,
                    danger: aura.state.recording.active,
                    dot_color: Some(if aura.state.recording.active {
                        aura.theme.rose_danger
                    } else {
                        muted
                    }),
                },
            );
            bx += rec_w + TIGHT_GAP;
        }
        draw_glass_chip(
            canvas,
            aura,
            parent_bg,
            [bx, btn_y, back_w, btn_h],
            &ChipSpec {
                id: "drawer:toggle",
                role: ElementRole::Button,
                label: "Back".to_owned(),
                icon_glyph: Some(icon::ARROW_LEFT),
                active: false,
                danger: false,
                dot_color: None,
            },
        );
        bx += back_w + TIGHT_GAP;
        draw_icon_close_button(
            canvas,
            aura,
            parent_bg,
            [bx, btn_y, close_w, btn_h],
            "close_dashboard",
        );
        total + GAP
    } else {
        0.0
    };

    let title_w = (rect[2] - right_w).max(60.0);
    let title_str = if title_w >= 210.0 {
        "All Controls & Telemetry"
    } else {
        "Controls"
    };
    let fit_t = canvas.fit_text_face(Face::Bold, 14.0, title_str, title_w);
    let _ = canvas.text_clipped_face(
        [rect[0], rect[1] + 2.0, title_w, 18.0],
        14.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );

    let sub_y = rect[1] + 22.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 12.0 {
        let fit_s = canvas.fit_text_face(
            Face::Regular,
            10.5,
            "Every Selkies knob with plain-English guidance",
            title_w,
        );
        let _ = canvas.text_clipped_face(
            [rect[0], sub_y, title_w, sub_h],
            10.5,
            Face::Regular,
            muted,
            TextAlign::Left,
            &fit_s,
        );
    }

    canvas.tag_element(
        "aura_drawer_title",
        ElementRole::Label,
        title_str,
        [rect[0], rect[1], title_w, rect[3]],
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );
}

/// Draws a categorized list of `CONTROL_CATALOG` rows with real `ui_kit::toggle_switch` and
/// `ui_kit::slider_bar` widgets plus precedence badges.
fn draw_drawer_controls_list(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    kicker_title: &str,
    specs: &[&'static ControlSpec],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;

    let kicker_h = 15.0;
    if y + kicker_h + 6.0 <= bottom {
        ui_kit::section_kicker(
            canvas,
            [rect[0], y, rect[2], kicker_h],
            kicker_title,
            None,
            aura.theme.accent_ink,
        );
        y += kicker_h + 6.0;
    }

    let ctx = conditional_ctx(aura.state);
    let cols: usize = if rect[2] >= 560.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);
    let row_h = if touch { TOUCH_HIT_PX } else { 44.0 };
    let row_gap = 7.0;

    for (idx, spec) in specs.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ry = y + (row as f32) * (row_h + row_gap);
        if ry + row_h > bottom {
            break;
        }
        let rx = rect[0] + (col as f32) * (col_w + GAP);
        draw_drawer_control_row(canvas, aura, &ctx, parent_bg, [rx, ry, col_w, row_h], spec);
    }
}

/// Draws a single `CONTROL_CATALOG` row inside the Tier-2 Drawer.
fn draw_drawer_control_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &'static ControlSpec,
) {
    let id = format!("control:{}", spec.id);
    let focused = aura.focused_id == Some(id.as_str());
    let (val_text, prec_tag, active, locked, slider_frac) = control_row_info(aura.state, ctx, spec);
    let role = control_role(spec.widget);
    let interactive = !locked && !matches!(spec.widget, ControlWidgetKind::Readout);

    let (top_fill, bot_fill) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 11.0, 7.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        aura.theme.border
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        11.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 3,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 11.0, 2.0, border);
    }

    let raw_lbl = clean_control_label(aura.translator.tl(spec.label_key));
    let pad_x = 10.0;
    let prec_w = 38.0;
    let prec_h = 18.0;
    let prec_x = rect[0] + rect[2] - pad_x - prec_w;

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let sw_w = 40.0;
            let sw_h = 22.0;
            let sw_x = prec_x - sw_w - 8.0;
            let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;
            ui_kit::toggle_switch(
                canvas,
                [sw_x, sw_y, sw_w, sw_h],
                active,
                PEARL_ROSE,
                PEARL_VIOLET,
                aura.theme.recessed,
                focused,
            );

            let lbl_w = (sw_x - (rect[0] + pad_x) - 8.0).max(24.0);
            let fit_lbl = canvas.fit_text_face(Face::Regular, 12.0, &raw_lbl, lbl_w);
            let _ = canvas.text_clipped_face(
                [
                    rect[0] + pad_x,
                    rect[1] + (rect[3] - 16.0) * 0.5,
                    lbl_w,
                    16.0,
                ],
                12.0,
                Face::Regular,
                fg,
                TextAlign::Left,
                &fit_lbl,
            );
            draw_precedence_pill(
                canvas,
                aura,
                bg_solid,
                [prec_x, rect[1] + (rect[3] - prec_h) * 0.5, prec_w, prec_h],
                prec_tag,
                locked,
            );
        }
        ControlWidgetKind::Slider { .. } => {
            // Top half: label + rose mono value + precedence badge; bottom half: slider bar.
            let top_y = rect[1] + 5.0;
            let val_w = 74.0;
            let val_x = prec_x - val_w - 6.0;
            let lbl_w = (val_x - (rect[0] + pad_x) - 6.0).max(24.0);
            let fit_lbl = canvas.fit_text_face(Face::Regular, 11.5, &raw_lbl, lbl_w);
            let _ = canvas.text_clipped_face(
                [rect[0] + pad_x, top_y, lbl_w, 15.0],
                11.5,
                Face::Regular,
                fg,
                TextAlign::Left,
                &fit_lbl,
            );
            let val_col = if aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
                aura.theme.accent_ink
            } else {
                fg
            };
            let fit_val = canvas.fit_text_face(Face::MonoBold, 11.0, &val_text, val_w);
            let _ = canvas.text_clipped_face(
                [val_x, top_y, val_w, 15.0],
                11.0,
                Face::MonoBold,
                val_col,
                TextAlign::Right,
                &fit_val,
            );
            draw_precedence_pill(
                canvas,
                aura,
                bg_solid,
                [prec_x, top_y - 1.0, prec_w, 16.0],
                prec_tag,
                locked,
            );

            let bar_y = rect[1] + rect[3] - 18.0;
            ui_kit::slider_bar(
                canvas,
                [
                    rect[0] + pad_x,
                    bar_y,
                    (rect[2] - pad_x * 2.0).max(24.0),
                    15.0,
                ],
                slider_frac.unwrap_or(0.5),
                PEARL_ROSE,
                PEARL_VIOLET,
                aura.theme.recessed,
                Color::WHITE,
                focused,
            );
        }
        _ => {
            let pill_w = 72.0_f32.min(rect[2] * 0.28);
            let pill_h = 22.0;
            let pill_x = prec_x - pill_w - 6.0;
            let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
            let pill_bg = aura.theme.recessed.blend_over(bg_solid);
            let pill_fg = best_ink(pill_bg, aura.palette);
            canvas.rounded_rect([pill_x, pill_y, pill_w, pill_h], 7.0, aura.theme.recessed);
            canvas.outline(
                [pill_x, pill_y, pill_w, pill_h],
                7.0,
                1.0,
                aura.theme.border,
            );
            let fit_val = canvas.fit_text_face(Face::Mono, 10.5, &val_text, pill_w - 8.0);
            let _ = canvas.text_clipped_face(
                [pill_x + 4.0, pill_y, pill_w - 8.0, pill_h],
                10.5,
                Face::Mono,
                pill_fg,
                TextAlign::Center,
                &fit_val,
            );

            let lbl_w = (pill_x - (rect[0] + pad_x) - 8.0).max(24.0);
            let fit_lbl = canvas.fit_text_face(Face::Regular, 12.0, &raw_lbl, lbl_w);
            let _ = canvas.text_clipped_face(
                [
                    rect[0] + pad_x,
                    rect[1] + (rect[3] - 16.0) * 0.5,
                    lbl_w,
                    16.0,
                ],
                12.0,
                Face::Regular,
                if locked { muted } else { fg },
                TextAlign::Left,
                &fit_lbl,
            );
            draw_precedence_pill(
                canvas,
                aura,
                bg_solid,
                [prec_x, rect[1] + (rect[3] - prec_h) * 0.5, prec_w, prec_h],
                prec_tag,
                locked,
            );
        }
    }

    canvas.tag_element(
        &id,
        role,
        &raw_lbl,
        rect,
        focused,
        interactive,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws Tab 2 (`Input`) inside the Tier-2 Drawer: Viewer Grants followed by Input controls.
fn draw_drawer_input_and_grants(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    standalone: bool,
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;
    let row_h = if touch { TOUCH_HIT_PX } else { 38.0 };

    if !aura.state.viewer_grants.is_empty() && y + 15.0 + 6.0 + row_h <= bottom {
        ui_kit::section_kicker(
            canvas,
            [rect[0], y, rect[2], 15.0],
            "VIEWER GRANTS",
            None,
            aura.theme.accent_ink,
        );
        y += 21.0;

        for entry in &aura.state.viewer_grants {
            if y + row_h > bottom {
                break;
            }
            let btn_w = if touch { 68.0 } else { 66.0 };
            let label_w = (rect[2] - btn_w * 2.0 - TIGHT_GAP * 2.0).max(60.0);
            let row_rect = [rect[0], y, label_w, row_h];
            let row_bg = aura.theme.card_bg_solid(parent_bg);
            let fg = best_ink(row_bg, aura.palette);
            ui_kit::glass_panel(
                canvas,
                row_rect,
                10.0,
                aura.theme.card_top,
                aura.theme.card_bot,
                aura.theme.border,
                aura.theme.specular_alpha / 3,
                Color::TRANSPARENT,
            );
            let fit_name = canvas.fit_text_face(Face::Regular, 11.5, &entry.label, label_w - 16.0);
            let _ = canvas.text_clipped_face(
                [
                    row_rect[0] + 8.0,
                    row_rect[1] + (row_h - 15.0) * 0.5,
                    label_w - 16.0,
                    15.0,
                ],
                11.5,
                Face::Regular,
                fg,
                TextAlign::Left,
                &fit_name,
            );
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
            let input_x = rect[0] + label_w + TIGHT_GAP;
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [input_x, y, btn_w, row_h],
                &ChipSpec {
                    id: &input_id,
                    role: ElementRole::Toggle,
                    label: if entry.has_input {
                        "In:ON".to_owned()
                    } else {
                        "In:OFF".to_owned()
                    },
                    icon_glyph: None,
                    active: entry.has_input,
                    danger: false,
                    dot_color: Some(if entry.has_input {
                        aura.theme.emerald
                    } else {
                        aura.theme.text_muted
                    }),
                },
            );

            let pad_id = format!("grant_pad:{}", entry.client_id);
            let pad_x = input_x + btn_w + TIGHT_GAP;
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [pad_x, y, btn_w, row_h],
                &ChipSpec {
                    id: &pad_id,
                    role: ElementRole::Toggle,
                    label: if entry.has_pad {
                        "Pad:ON".to_owned()
                    } else {
                        "Pad:OFF".to_owned()
                    },
                    icon_glyph: None,
                    active: entry.has_pad,
                    danger: false,
                    dot_color: Some(if entry.has_pad {
                        aura.theme.emerald
                    } else {
                        aura.theme.text_muted
                    }),
                },
            );

            y += row_h + 7.0;
        }
        y += 4.0;
    }

    let controls: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Input),
        "",
        aura.state.snapshot.transport,
        aura.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| standalone || !matches!(spec.id, "input.gaming_mode" | "input.soft_keys"))
    .collect();

    if bottom - y >= 48.0 {
        draw_drawer_controls_list(
            canvas,
            aura,
            parent_bg,
            [rect[0], y, rect[2], (bottom - y).max(0.0)],
            "INPUT & POINTER",
            &controls,
        );
    }
}

/// Draws Tab 3 (`Stats`) inside the Tier-2 Drawer: live [`Canvas::area_sparkline`], 5-stage
/// pipeline latency waterfall, and dynamic WS/WebRTC telemetry tiles.
fn draw_drawer_stats(canvas: &mut Canvas, aura: &AuraCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];

    // 1. Live FPS Area Sparkline Card.
    let chart_h = if rect[3] < 240.0 { 66.0 } else { 90.0 };
    if y + chart_h <= bottom {
        let chart_rect = [rect[0], y, rect[2], chart_h];
        let card_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(card_bg, aura.palette);
        let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
        ui_kit::glass_panel(
            canvas,
            chart_rect,
            12.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            aura.theme.border,
            aura.theme.specular_alpha / 2,
            Color::TRANSPARENT,
        );

        let latest = aura.state.telemetry.latest();
        let fps = latest.map_or(aura.state.snapshot.telemetry.fps, |s| s.fps);
        let rtt = latest.map_or(aura.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
        let proto = match aura.state.snapshot.transport {
            TransportKind::WebSockets => "WebSockets",
            TransportKind::WebRtc => "WebRTC",
        };
        let hdr = format!("{fps:.0} FPS · {rtt:.1} ms · {proto}");
        let fit_hdr = canvas.fit_text_face(Face::MonoBold, 11.0, &hdr, chart_rect[2] - 20.0);
        let _ = canvas.text_clipped_face(
            [
                chart_rect[0] + 10.0,
                chart_rect[1] + 6.0,
                chart_rect[2] - 20.0,
                15.0,
            ],
            11.0,
            Face::MonoBold,
            fg,
            TextAlign::Left,
            &fit_hdr,
        );

        let series = aura.state.telemetry.fps_series();
        let spark_rect = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 24.0,
            (chart_rect[2] - 20.0).max(16.0),
            (chart_h - 32.0).max(14.0),
        ];
        let stroke = if aura.theme.dark {
            PEARL_ROSE
        } else {
            aura.theme.accent_ink
        };
        let fill_top = stroke.with_alpha(96);
        if !series.is_empty() {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(30.0);
            canvas.area_sparkline(spark_rect, &series, max_fps, stroke, fill_top);
        } else {
            let fallback = [aura.state.snapshot.telemetry.fps.max(1.0)];
            canvas.area_sparkline(spark_rect, &fallback, 60.0, stroke, fill_top);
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
        let _ = muted;
        y += chart_h + 10.0;
    }

    // 2. End-to-End Latency Waterfall Bar.
    let wf_card_h = 46.0;
    if y + wf_card_h <= bottom {
        let wf_rect = [rect[0], y, rect[2], wf_card_h];
        let card_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(card_bg, aura.palette);
        ui_kit::glass_panel(
            canvas,
            wf_rect,
            12.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            aura.theme.border,
            aura.theme.specular_alpha / 3,
            Color::TRANSPARENT,
        );
        let stages = aura.state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms).sum();
        let total_tag = format!("{total_ms:.1} ms");
        ui_kit::section_kicker(
            canvas,
            [wf_rect[0] + 10.0, wf_rect[1] + 5.0, wf_rect[2] - 20.0, 14.0],
            "LATENCY PIPELINE",
            Some((&total_tag, aura.theme.emerald)),
            aura.theme.kicker,
        );
        let segs = [
            (stages[0].duration_ms, PEARL_AQUA),
            (stages[1].duration_ms, PEARL_VIOLET),
            (stages[2].duration_ms, PEARL_ROSE),
            (stages[3].duration_ms, aura.theme.emerald),
            (stages[4].duration_ms, aura.theme.amber),
        ];
        ui_kit::stacked_waterfall_bar(
            canvas,
            [
                wf_rect[0] + 10.0,
                wf_rect[1] + 24.0,
                (wf_rect[2] - 20.0).max(20.0),
                12.0,
            ],
            &segs,
            6.0,
        );
        canvas.tag_element(
            "aura_stats_waterfall",
            ElementRole::Chart,
            &format!("Pipeline {total_tag}"),
            wf_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += wf_card_h + 10.0;
    }

    // 3. Dynamic WS (12) or WebRTC (16) Telemetry Tiles Grid.
    let tiles = aura
        .state
        .telemetry
        .tiles_for_transport(aura.state.snapshot.transport);
    let cols: usize = if rect[2] >= 540.0 {
        4
    } else if rect[2] >= 310.0 {
        3
    } else {
        2
    };
    let tile_h = if rect[3] < 240.0 { 38.0 } else { 44.0 };
    let tile_w = (rect[2] - TIGHT_GAP * ((cols - 1) as f32)) / (cols as f32);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ty = y + (row as f32) * (tile_h + TIGHT_GAP);
        if ty + tile_h > bottom {
            break;
        }
        let tx = rect[0] + (col as f32) * (tile_w + TIGHT_GAP);
        let tile_rect = [tx, ty, tile_w, tile_h];
        let tile_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(tile_bg, aura.palette);
        let muted = best_muted_ink(tile_bg, &aura.theme, aura.palette);
        ui_kit::glass_panel(
            canvas,
            tile_rect,
            10.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            if tile.warn {
                aura.theme.amber
            } else {
                aura.theme.border
            },
            aura.theme.specular_alpha / 3,
            Color::TRANSPARENT,
        );

        let lbl = aura.translator.tl(tile.label_key);
        let val = if tile.unit.is_empty() {
            tile.value.clone()
        } else {
            format!("{} {}", tile.value, tile.unit)
        };
        let iw = (tile_w - 14.0).max(12.0);
        let fit_lbl = canvas.fit_text_face(Face::Regular, 9.5, &lbl, iw);
        let fit_val = canvas.fit_text_face(Face::MonoBold, 11.5, &val, iw);
        let _ = canvas.text_clipped_face(
            [tx + 7.0, ty + 4.0, iw, 13.0],
            9.5,
            Face::Regular,
            muted,
            TextAlign::Left,
            &fit_lbl,
        );
        let _ = canvas.text_clipped_face(
            [tx + 7.0, ty + tile_h - 19.0, iw, 15.0],
            11.5,
            Face::MonoBold,
            if tile.warn { aura.theme.amber } else { fg },
            TextAlign::Left,
            &fit_val,
        );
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

/// Draws the iridescent pearl-gradient CTA pill button (`Tune Manually` / `Hide Controls`).
fn draw_pearl_cta_button(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    rect: [f32; 4],
    id: &str,
    label: &str,
    active: bool,
) {
    let focused = aura.focused_id == Some(id);
    let radius = if rect[3] >= 44.0 { 12.0 } else { 10.0 };
    if canvas.is_gpu() {
        canvas.focus_glow(
            rect,
            radius,
            if focused { 10.0 } else { 6.0 },
            PEARL_ROSE.with_alpha(if focused { 155 } else { 78 }),
        );
    }
    canvas.grad_h(rect, radius, PEARL_ROSE, PEARL_AQUA);
    if focused || active {
        canvas.outline(
            rect,
            radius,
            if focused { 2.0 } else { 1.5 },
            if focused {
                aura.palette.focus_halo
            } else {
                Color::WHITE.with_alpha(180)
            },
        );
    }

    let font_sz = if rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let tw = (rect[2] - 14.0).max(16.0);
    let fit = canvas.fit_text_face(Face::Bold, font_sz, label, tw);
    let _ = canvas.text_clipped_face(
        [rect[0] + 7.0, rect[1], tw, rect[3]],
        font_sz,
        Face::Bold,
        PEARL_INK,
        TextAlign::Center,
        &fit,
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(PEARL_INK),
        Some(PEARL_ROSE.lerp(PEARL_AQUA, 0.5)),
    );
}

/// Draws a circular/rounded close (`X`) icon button with crisp Phosphor `CLOSE` glyph.
fn draw_icon_close_button(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
) {
    let focused = aura.focused_id == Some(id);
    let radius = (rect[3] * 0.34).clamp(9.0, 14.0);
    let bg_solid = aura.theme.chip_bg.blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, radius, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    canvas.rounded_rect(rect, radius, aura.theme.chip_bg);
    canvas.outline(
        rect,
        radius,
        if focused { 2.0 } else { 1.0 },
        if focused {
            aura.palette.focus_halo
        } else {
            aura.theme.border
        },
    );
    canvas.icon(rect, 15.0, icon::CLOSE, fg);
    canvas.tag_element(
        id,
        ElementRole::Button,
        "Close",
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a sleek horizontal iridescent gradient bar (`#f3a4cf` -> `#c2b0f8` -> `#89e3e8`).
fn draw_pearl_gradient_bar(canvas: &mut Canvas, rect: [f32; 4], radius: f32) {
    let half_w = rect[2] * 0.5;
    canvas.grad_h(
        [rect[0], rect[1], half_w + 1.0, rect[3]],
        radius,
        PEARL_ROSE,
        PEARL_VIOLET,
    );
    canvas.grad_h(
        [rect[0] + half_w, rect[1], half_w, rect[3]],
        radius,
        PEARL_VIOLET,
        PEARL_AQUA,
    );
}

/// Draws a terse monospaced setting precedence pill (`USR`/`SRV`/`AUTO`/`DEF`/`LOCK`).
fn draw_precedence_pill(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    tag: &str,
    locked: bool,
) {
    let pill_bg_raw = if locked {
        aura.theme.amber.with_alpha(48)
    } else {
        aura.theme.recessed
    };
    let pill_bg = pill_bg_raw.blend_over(parent_bg);
    let pill_fg = if locked && aura.theme.amber.contrast_ratio(pill_bg) >= 4.5 {
        aura.theme.amber
    } else {
        best_muted_ink(pill_bg, &aura.theme, aura.palette)
    };
    ui_kit::badge_pill(
        canvas,
        rect,
        tag,
        pill_fg,
        pill_bg_raw,
        if locked {
            aura.theme.amber.with_alpha(120)
        } else {
            aura.theme.border
        },
    );
}

/// Interactive pill/chip specification for uniform AURA button rows.
struct ChipSpec<'a> {
    id: &'a str,
    role: ElementRole,
    label: String,
    icon_glyph: Option<&'static str>,
    active: bool,
    danger: bool,
    dot_color: Option<Color>,
}

/// Workspace Dock tile specification.
struct DockSpec {
    id: &'static str,
    label: String,
    glyph: &'static str,
    danger: bool,
}

/// Lays out `items` evenly across `rect` with explicit `gap` spacing and zero overlap.
fn draw_chip_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    gap: f32,
    items: &[ChipSpec<'_>],
) {
    if items.is_empty() {
        return;
    }
    let count = items.len();
    let item_w = (rect[2] - gap * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + gap);
        draw_glass_chip(canvas, aura, parent_bg, [x, rect[1], item_w, rect[3]], item);
    }
}

/// Draws a single frosted glass pill/chip button with optional status dot or Phosphor icon.
fn draw_glass_chip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &ChipSpec<'_>,
) {
    let focused = aura.focused_id == Some(spec.id);
    let radius = if spec.dot_color.is_some() && rect[3] <= 34.0 {
        rect[3] * 0.5
    } else {
        10.0
    };
    let (fill_top, fill_bot) = if spec.danger {
        let d = aura.theme.rose_danger.with_alpha(52);
        (
            d.blend_over(aura.theme.chip_bg),
            d.blend_over(aura.theme.card_bot),
        )
    } else if spec.active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.chip_bg),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.chip_bg, aura.theme.card_bot)
    };
    let bg_solid = fill_top.lerp(fill_bot, 0.5).blend_over(parent_bg);
    let fg = if spec.danger && aura.theme.rose_danger.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.rose_danger
    } else if spec.active && aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        best_ink(bg_solid, aura.palette)
    };

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, radius, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if spec.danger {
        aura.theme.rose_danger.with_alpha(160)
    } else if spec.active {
        aura.theme.active_border
    } else {
        aura.theme.border
    };
    canvas.grad_v(rect, radius, fill_top, fill_bot);
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

    let font_sz = if rect[3] >= 44.0 {
        11.5
    } else if rect[3] <= 28.0 {
        10.5
    } else {
        11.0
    };
    let pad_x = 6.0;
    let face = if spec.active {
        Face::Bold
    } else {
        Face::Regular
    };
    let show_deco = rect[2] >= 54.0;

    if let Some(dot_col) = spec.dot_color.filter(|_| show_deco) {
        let dot_r = 3.0;
        let max_txt = (rect[2] - pad_x * 2.0 - dot_r * 2.0 - 5.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, max_txt);
        let (tw, _) = canvas.measure_text_face(face, font_sz, &fit);
        let total = dot_r * 2.0 + 5.0 + tw;
        let sx = rect[0] + ((rect[2] - total) * 0.5).max(pad_x);
        let cy = rect[1] + rect[3] * 0.5;
        if canvas.is_gpu() && spec.active {
            canvas.radial_glow([sx + dot_r, cy], 7.0, dot_col.with_alpha(115));
        }
        canvas.circle([sx + dot_r, cy], dot_r, dot_col);
        let tx = sx + dot_r * 2.0 + 5.0;
        let _ = canvas.text_clipped_face(
            [
                tx,
                rect[1],
                (rect[0] + rect[2] - tx - 3.0).max(8.0),
                rect[3],
            ],
            font_sz,
            face,
            fg,
            TextAlign::Left,
            &fit,
        );
    } else if let Some(glyph) = spec.icon_glyph.filter(|_| show_deco && rect[2] >= 64.0) {
        let ico_w = 14.0;
        let max_txt = (rect[2] - pad_x * 2.0 - ico_w - 4.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, max_txt);
        let (tw, _) = canvas.measure_text_face(face, font_sz, &fit);
        let total = ico_w + 4.0 + tw;
        let sx = rect[0] + ((rect[2] - total) * 0.5).max(pad_x);
        canvas.icon([sx, rect[1], ico_w, rect[3]], 13.0, glyph, fg);
        let tx = sx + ico_w + 4.0;
        let _ = canvas.text_clipped_face(
            [
                tx,
                rect[1],
                (rect[0] + rect[2] - tx - 3.0).max(8.0),
                rect[3],
            ],
            font_sz,
            face,
            fg,
            TextAlign::Left,
            &fit,
        );
    } else {
        let avail = (rect[2] - pad_x * 2.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, avail);
        let _ = canvas.text_clipped_face(
            [rect[0] + pad_x, rect[1], avail, rect[3]],
            font_sz,
            face,
            fg,
            TextAlign::Center,
            &fit,
        );
    }

    canvas.tag_element(
        spec.id,
        spec.role,
        &spec.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Builds the 5 quick stream toggle pill specifications (`stream:video` .. `stream:gamepad`).
fn stream_toggle_specs(
    state: &UiState,
    ctx: &ConditionalContext,
    theme: &AuraTheme,
) -> [ChipSpec<'static>; 5] {
    let dot = |on: bool| -> Color { if on { theme.emerald } else { theme.text_muted } };
    let vid = setting_bool(state, ctx, "video_enabled", true);
    let aud = setting_bool(state, ctx, "audio_enabled", true);
    let mic = setting_bool(state, ctx, "microphone_enabled", false);
    let cam = setting_bool(state, ctx, "webcam_enabled", false);
    let pad = setting_bool(state, ctx, "gamepad_enabled", true);
    [
        ChipSpec {
            id: "stream:video",
            role: ElementRole::Toggle,
            label: "Video".to_owned(),
            icon_glyph: None,
            active: vid,
            danger: false,
            dot_color: Some(dot(vid)),
        },
        ChipSpec {
            id: "stream:audio",
            role: ElementRole::Toggle,
            label: "Audio".to_owned(),
            icon_glyph: None,
            active: aud,
            danger: false,
            dot_color: Some(dot(aud)),
        },
        ChipSpec {
            id: "stream:microphone",
            role: ElementRole::Toggle,
            label: "Mic".to_owned(),
            icon_glyph: None,
            active: mic,
            danger: false,
            dot_color: Some(dot(mic)),
        },
        ChipSpec {
            id: "stream:webcam",
            role: ElementRole::Toggle,
            label: "Cam".to_owned(),
            icon_glyph: None,
            active: cam,
            danger: false,
            dot_color: Some(dot(cam)),
        },
        ChipSpec {
            id: "stream:gamepad",
            role: ElementRole::Toggle,
            label: "Pad".to_owned(),
            icon_glyph: None,
            active: pad,
            danger: false,
            dot_color: Some(dot(pad)),
        },
    ]
}

/// Selects a Phosphor icon for `preset` based on its identifier or slot index.
fn preset_icon(preset: &QualityPreset, idx: usize) -> &'static str {
    let lower = preset.id.to_ascii_lowercase();
    if lower.contains("crisp") || lower.contains("text") {
        icon::SPARKLE
    } else if lower.contains("balanc") {
        icon::SLIDERS
    } else if lower.contains("cinema") || lower.contains("hdr") || lower.contains("10bit") {
        icon::PLAY
    } else if lower.contains("low") || lower.contains("travel") || lower.contains("saver") {
        icon::WIFI
    } else {
        const FALLBACK: [&str; 4] = [icon::SPARKLE, icon::SLIDERS, icon::PLAY, icon::WIFI];
        FALLBACK[idx % FALLBACK.len()]
    }
}

/// Formats a terse monospaced spec footer for `preset` (for example `"12M · CRF 18 · 60fps"`).
fn preset_spec_footer(preset: &QualityPreset) -> String {
    let mut parts = Vec::new();
    if preset.chroma_444 == Some(true) {
        parts.push("4:4:4".to_owned());
    } else if preset.ten_bit == Some(true) {
        parts.push("10-Bit".to_owned());
    }
    if let Some(kbps) = preset.video_bitrate_kbps {
        if kbps >= 1000 {
            let mbps = (kbps as f32) / 1000.0;
            if (mbps - mbps.round()).abs() < 0.05 {
                parts.push(format!("{:.0}M", mbps));
            } else {
                parts.push(format!("{mbps:.1}M"));
            }
        } else {
            parts.push(format!("{kbps}k"));
        }
    }
    if let Some(crf) = preset.crf
        && parts.len() < 3
    {
        parts.push(format!("CRF {crf}"));
    }
    if let Some(fps) = preset.framerate
        && parts.len() < 3
    {
        parts.push(format!("{fps}fps"));
    }
    if parts.is_empty() {
        "Custom Profile".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// Strips the `"Placeholder default: "` prefix from built-in preset summaries for clean cards.
fn clean_preset_summary(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("Placeholder default:") {
        let trimmed = rest.trim();
        let mut chars = trimmed.chars();
        if let Some(first) = chars.next() {
            let mut out = String::with_capacity(trimmed.len());
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
            return out;
        }
    }
    raw.to_owned()
}

/// Word-wraps `text` into up to two lines strictly fitting within `max_w` logical pixels.
fn wrap_two_lines(
    canvas: &Canvas,
    face: Face,
    size: f32,
    text: &str,
    max_w: f32,
) -> (String, Option<String>) {
    if canvas.measure_text_face(face, size, text).0 <= max_w {
        return (text.to_owned(), None);
    }
    let mut line1 = String::new();
    let mut rest_idx = text.len();
    for word in text.split_whitespace() {
        let candidate = if line1.is_empty() {
            word.to_owned()
        } else {
            format!("{line1} {word}")
        };
        if canvas.measure_text_face(face, size, &candidate).0 <= max_w {
            line1 = candidate;
        } else {
            if let Some(pos) = text.find(word) {
                rest_idx = pos;
            }
            break;
        }
    }
    if line1.is_empty() {
        return (canvas.fit_text_face(face, size, text, max_w), None);
    }
    let remaining = text[rest_idx..].trim();
    if remaining.is_empty() || remaining == line1 {
        return (line1, None);
    }
    let line2 = canvas.fit_text_face(face, size, remaining, max_w);
    (line1, Some(line2))
}

/// Builds the uppercase right-side active preset badge for the Experience Profiles kicker.
fn active_preset_kicker_tag(state: &UiState) -> Option<String> {
    let active_id = state.active_preset_id.as_deref()?;
    let label = state
        .presets
        .find(active_id)
        .map_or(active_id, |p| p.label.as_str());
    Some(format!("{} ACTIVE", label.to_ascii_uppercase()))
}

/// Maps connection status and FPS to AURA's calm consumer-facing headline.
fn connection_headline(state: &UiState, fps: f32) -> &'static str {
    match state.snapshot.status {
        ConnectionStatus::Connected => {
            if fps >= 45.0 && state.snapshot.telemetry.packet_loss_pct < 1.5 {
                "Crystal Clear"
            } else {
                "Steady Link"
            }
        }
        ConnectionStatus::Connecting => "Connecting",
        ConnectionStatus::Reconnecting => "Reconnecting",
        ConnectionStatus::Failed => "Connection Lost",
        ConnectionStatus::Disconnected => "AURA Ready",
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

/// Returns AURA's consumer-facing translucency tier name (`Solid`, `Whisper`, `Frosted`, `Crystal`).
fn translucency_name(pct: u8) -> &'static str {
    match translucency_tier(pct) {
        Translucency::Opaque => "Solid",
        Translucency::Subtle => "Whisper",
        Translucency::Balanced => "Frosted",
        Translucency::Airy => "Crystal",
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

/// Returns a concise shell name for tight inline switcher strips.
fn shell_short_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "Vec-01",
        UiShellId::Pulse => "Pulse",
    }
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
        ConnectionStatus::Connected if fps > 0.5 => format!("{fps:.0} fps · {rtt:.0} ms"),
        ConnectionStatus::Connected => "AURA Live".to_owned(),
        ConnectionStatus::Connecting => "Connecting".to_owned(),
        ConnectionStatus::Reconnecting => "Reconnecting".to_owned(),
        ConnectionStatus::Failed => "Offline".to_owned(),
        ConnectionStatus::Disconnected => "AURA Ready".to_owned(),
    }
}

/// Maps connection status to AURA's semantic indicator color.
fn status_color(status: ConnectionStatus, theme: &AuraTheme) -> Color {
    match status {
        ConnectionStatus::Connected => theme.emerald,
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => theme.amber,
        ConnectionStatus::Failed => theme.rose_danger,
        ConnectionStatus::Disconnected => theme.accent_ink,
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

/// Resolves a numeric setting value with `default` fallback.
fn setting_f32(state: &UiState, ctx: &ConditionalContext, key: &str, default: f32) -> f32 {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_f64()
        .map_or(default, |v| v as f32)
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

/// Returns `(value_text, precedence_chip, active, locked, slider_frac)` for a drawer control row.
fn control_row_info(
    state: &UiState,
    ctx: &ConditionalContext,
    spec: &ControlSpec,
) -> (String, &'static str, bool, bool, Option<f32>) {
    let key = spec.setting_key.unwrap_or(spec.id);
    let resolved = state.settings.resolve(key, ctx);
    let prec_tag = match resolved.precedence {
        SettingPrecedence::Locked => "LOCK",
        SettingPrecedence::ExplicitClient => "USR",
        SettingPrecedence::ServerOverride => "SRV",
        SettingPrecedence::Conditional => "AUTO",
        SettingPrecedence::ServerDefault => "DEF",
    };
    let locked = resolved.precedence == SettingPrecedence::Locked;
    let val = resolved.value;

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let on = val.as_bool().unwrap_or(false);
            (
                if on { "ON" } else { "OFF" }.to_owned(),
                prec_tag,
                on,
                locked,
                None,
            )
        }
        ControlWidgetKind::Slider { min, max, unit, .. } => {
            let num = val.as_f64().unwrap_or(min).clamp(min, max);
            let frac = if max > min {
                ((num - min) / (max - min)) as f32
            } else {
                0.0
            };
            let txt = if unit.is_empty() {
                format!("{num:.0}")
            } else {
                format!("{num:.0} {unit}")
            };
            (txt, prec_tag, false, locked, Some(frac))
        }
        ControlWidgetKind::Select { options } => {
            let txt = val
                .as_str()
                .or_else(|| options.first().copied())
                .unwrap_or("auto")
                .to_owned();
            (txt, prec_tag, false, locked, None)
        }
        ControlWidgetKind::Action => ("Run".to_owned(), prec_tag, false, locked, None),
        ControlWidgetKind::TextInput => {
            let txt = val
                .as_str()
                .map(str::to_owned)
                .or_else(|| val.as_i64().map(|n| n.to_string()))
                .unwrap_or_else(|| "auto".to_owned());
            (txt, prec_tag, false, locked, None)
        }
        ControlWidgetKind::Readout => ("-".to_owned(), prec_tag, false, false, None),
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

/// Selects WCAG AA (`>= 4.5`) primary foreground ink against opaque `bg`.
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

/// Selects WCAG AA (`>= 4.5`) secondary/muted ink against opaque `bg`, falling back to
/// [`best_ink`] when contrast would dip below 4.5.
fn best_muted_ink(bg: Color, theme: &AuraTheme, palette: &ShellPalette) -> Color {
    if theme.text_muted.contrast_ratio(bg) >= 4.5 {
        theme.text_muted
    } else {
        best_ink(bg, palette)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::ShellPolicy;
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;

    #[test]
    fn aura_produces_zero_lints_across_all_viewports_modes_and_tiers() {
        for dark in [true, false] {
            for locked_policy in [false, true] {
                for (dashboard_open, drawer_open, tab) in [
                    (false, false, 0),
                    (true, false, 0),
                    (true, true, 0),
                    (true, true, 1),
                    (true, true, 2),
                    (true, true, 3),
                ] {
                    let mut ui = SelkiesUi::demo_desktop();
                    ui.state.shell_policy = if locked_policy {
                        ShellPolicy::locked(UiShellId::Aura)
                    } else {
                        ShellPolicy::allow_all(UiShellId::Aura)
                    };
                    ui.state.active_shell = UiShellId::Aura;
                    ui.state.snapshot.active_shell = UiShellId::Aura;
                    ui.state.theme_dark = dark;
                    ui.state.dashboard_open = dashboard_open;
                    ui.state.drawer_open = drawer_open;
                    ui.state.active_tab = tab;

                    for preset in ViewportPreset::ALL {
                        ui.metrics = preset.metrics();
                        let tree = ui.inspect();
                        let lints = tree.lints();
                        assert!(
                            lints.is_empty(),
                            "AURA lints on {preset:?} (dark={dark}, locked={locked_policy}, open={dashboard_open}, drawer={drawer_open}, tab={tab}): {lints:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn aura_maintains_full_four_way_gamepad_reachability_and_zero_dead_ends() {
        for (drawer_open, tab) in [(false, 0), (true, 0), (true, 1), (true, 2), (true, 3)] {
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.shell_policy = ShellPolicy::allow_all(UiShellId::Aura);
            ui.state.active_shell = UiShellId::Aura;
            ui.state.snapshot.active_shell = UiShellId::Aura;
            ui.state.dashboard_open = true;
            ui.state.drawer_open = drawer_open;
            ui.state.active_tab = tab;

            for preset in ViewportPreset::ALL {
                ui.metrics = preset.metrics();
                let report = ui.audit_nav();
                assert!(report.total_interactive > 0, "empty nav on {preset:?}");
                assert_eq!(
                    report.reachable, report.total_interactive,
                    "unreachable controls on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
                assert!(
                    report.dead_ends.is_empty(),
                    "dead ends on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
                assert_eq!(
                    report.direction_mismatches, 0,
                    "direction mismatches on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
            }
        }
    }

    #[test]
    fn aura_renders_gpu_glows_and_clean_cpu_fallback() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.active_shell = UiShellId::Aura;
        ui.state.snapshot.active_shell = UiShellId::Aura;
        ui.state.dashboard_open = true;
        ui.metrics = ViewportPreset::Desktop720p.metrics();

        let gpu = ui.draw_gpu();
        assert!(!gpu.is_empty());
        assert!(gpu.commands.len() > 60);

        let cpu = ui.draw_cpu();
        assert!(cpu.pixels.iter().any(|&b| b != 0));
    }
}
