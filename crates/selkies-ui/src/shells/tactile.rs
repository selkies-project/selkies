/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 01 (`TACTILE`): touch-, tablet-, and handheld-first Selkies UI shell.
//!
//! TACTILE renders a Warm Obsidian & Smoked Ceramic dark surface (or Warm Porcelain light
//! surface) built around generous `>= 48x48` logical-pixel hit targets on touch viewports,
//! strict safe-area inset compliance, and clean 2D grid rows for 4-way gamepad navigation.
//! When minimized (`!state.dashboard_open`), TACTILE shows a bottom-center floating Gesture Pill
//! (`gesture_pill`) and an optional Touch Gamepad indicator pill. When open, it adapts between
//! a full safe-area Bottom Thumb-Arc Sheet on narrow viewports (`width < 760`) and a floating
//! bottom-anchored Command Sheet (`min(920, safe_w - 40)`) on wide viewports across five tabs
//! (`Stream`, `Display`, `Audio`, `Tools`, and `Stats`) driven by a bottom thumb-arc tab bar.

use serde_json::Value;

use crate::contract::{
    ConnectionStatus, DisplayMode, SessionRole, SettingPrecedence, TransportKind, UiShellId,
};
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

/// Minimum width and height in logical pixels for touch interactive controls in TACTILE.
const MIN_TOUCH_PX: f32 = 48.0;
/// Standard horizontal gutter between interactive siblings on the same row.
const GAP: f32 = 8.0;
/// Vertical row gutter sized so horizontal 4-way navigation stays locked to the current row.
const ROW_GAP: f32 = 10.0;
/// Standard inner horizontal padding inside the TACTILE sheet.
const SHEET_PAD_X: f32 = 16.0;
/// Inner card padding for ceramic containers.
const CARD_PAD: f32 = 12.0;

/// Extended Warm Obsidian / Porcelain color tokens layered on top of [`ShellPalette`].
#[derive(Clone, Copy, Debug)]
struct TactileTheme {
    dark: bool,
    sheet_top: Color,
    sheet_bot: Color,
    card_top: Color,
    card_bot: Color,
    tray_bg: Color,
    trough: Color,
    accent_hi: Color,
    accent_lo: Color,
    amber: Color,
    amber_soft: Color,
    jade: Color,
    jade_soft: Color,
    sky: Color,
    sky_soft: Color,
    crimson: Color,
    crimson_soft: Color,
    specular_alpha: u8,
    shadow_color: Color,
}

impl TactileTheme {
    /// Derives extended obsidian/porcelain visual tokens from `palette` and `dark`.
    fn from_palette(palette: &ShellPalette, dark: bool) -> Self {
        let ga = palette.glass_alpha;
        let card_a = if ga >= 240 { 255 } else { ga + 12 };
        if dark {
            Self {
                dark: true,
                sheet_top: Color::hex(0x201a1e).with_alpha(ga),
                sheet_bot: Color::hex(0x151114).with_alpha(ga),
                card_top: Color::hex(0x262024).with_alpha(card_a),
                card_bot: Color::hex(0x1d181b).with_alpha(card_a),
                tray_bg: Color::rgba(14, 11, 13, 180),
                trough: Color::hex(0x141013),
                accent_hi: Color::hex(0xe83b77),
                accent_lo: Color::hex(0xb82257),
                amber: Color::hex(0xf5a642),
                amber_soft: Color::rgba(245, 166, 66, 44),
                jade: Color::hex(0x38d39f),
                jade_soft: Color::rgba(56, 211, 159, 42),
                sky: Color::hex(0x5eb8ff),
                sky_soft: Color::rgba(94, 184, 255, 42),
                crimson: Color::hex(0xff5263),
                crimson_soft: Color::rgba(255, 77, 94, 52),
                specular_alpha: 36,
                shadow_color: Color::rgba(0, 0, 0, 170),
            }
        } else {
            Self {
                dark: false,
                sheet_top: Color::hex(0xfaf6f2).with_alpha(ga),
                sheet_bot: Color::hex(0xefe8e1).with_alpha(ga),
                card_top: Color::hex(0xffffff).with_alpha(card_a),
                card_bot: Color::hex(0xf5efe9).with_alpha(card_a),
                tray_bg: Color::rgba(229, 221, 212, 220),
                trough: Color::hex(0xe4dad1),
                accent_hi: Color::hex(0xd42c67),
                accent_lo: Color::hex(0xa61d4d),
                amber: Color::hex(0x945005),
                amber_soft: Color::rgba(196, 116, 20, 38),
                jade: Color::hex(0x0d7452),
                jade_soft: Color::rgba(13, 116, 82, 34),
                sky: Color::hex(0x125ea8),
                sky_soft: Color::rgba(18, 94, 168, 34),
                crimson: Color::hex(0xb52228),
                crimson_soft: Color::rgba(181, 34, 40, 36),
                specular_alpha: 175,
                shadow_color: Color::rgba(32, 20, 24, 68),
            }
        }
    }
}

/// Shared per-frame drawing context passed across TACTILE panel helpers.
struct DrawCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    theme: TactileTheme,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
}

impl DrawCtx<'_> {
    /// Returns `true` when coarse touch constraints require `>= 48px` hit targets.
    fn is_touch(&self) -> bool {
        self.metrics.touch
    }

    /// Returns the standard interactive control height (`48px` on touch, `44px` on pointer).
    fn control_h(&self) -> f32 {
        if self.is_touch() { MIN_TOUCH_PX } else { 44.0 }
    }
}

/// Draws one complete TACTILE shell frame onto `canvas`.
///
/// Renders either the minimized idle surface (bottom-center Gesture Pill and optional Touch
/// Gamepad indicator pill) or the open 5-tab command sheet strictly inside `metrics.safe_rect()`.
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
    let palette = ShellPalette::for_shell(UiShellId::Tactile, mode, tier);
    let theme = TactileTheme::from_palette(&palette, state.theme_dark);
    let translator = state.translator();
    let safe = metrics.safe_rect();
    if safe[2] <= 0.0 || safe[3] <= 0.0 {
        return;
    }

    let ctx = DrawCtx {
        state,
        metrics,
        palette: &palette,
        theme,
        translator: &translator,
        focused_id,
    };

    if !state.dashboard_open {
        draw_idle(canvas, &ctx, safe);
        return;
    }

    draw_dashboard(canvas, &ctx, safe);
}

/// Draws the minimized idle overlay: bottom-center Gesture Pill and optional Touch Gamepad pill.
fn draw_idle(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let pill_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 44.0 };
    let pill_w = (if ctx.is_touch() { 196.0_f32 } else { 184.0_f32 })
        .min((safe[2] - 16.0).max(MIN_TOUCH_PX));
    let pill_x = safe[0] + (safe[2] - pill_w) * 0.5;
    let pill_y = safe[1] + safe[3] - pill_h - 10.0;
    let pill_rect = [pill_x, pill_y, pill_w, pill_h];

    if ctx.state.touch_gamepad != TouchGamepadProfile::Off {
        draw_touch_gamepad_pill(canvas, ctx, safe, pill_y);
    }

    canvas.begin_region(RegionKind::IdleIndicator, "Gesture Pill", pill_rect);
    let focused = ctx.focused_id == Some("gesture_pill");
    let bg_solid = ctx
        .theme
        .sheet_top
        .lerp(ctx.theme.sheet_bot, 0.5)
        .blend_over(ctx.palette.bg_canvas);
    let fg = best_ink(bg_solid, ctx.palette);
    let radius = pill_h * 0.5;

    if canvas.is_gpu() {
        canvas.shadow(pill_rect, radius, 16.0, 6.0, ctx.theme.shadow_color);
        if focused {
            canvas.focus_glow(
                pill_rect,
                radius,
                10.0,
                ctx.palette.focus_halo.with_alpha(150),
            );
        }
    }

    let border = if focused {
        ctx.palette.focus_halo
    } else if ctx.state.recording.active {
        ctx.theme.crimson
    } else {
        ctx.palette.border_strong
    };

    canvas.grad_v(pill_rect, radius, ctx.theme.sheet_top, ctx.theme.sheet_bot);
    if ctx.theme.specular_alpha > 0 {
        let inset = radius.min(pill_w * 0.28);
        canvas.hairline_h(
            pill_x + inset,
            pill_y + 1.0,
            (pill_w - inset * 2.0).max(0.0),
            Color::rgba(255, 255, 255, ctx.theme.specular_alpha),
        );
    }
    canvas.outline(pill_rect, radius, if focused { 2.0 } else { 1.0 }, border);

    // Jade/status connection indicator dot with optional GPU glow.
    let dot_col = if ctx.state.recording.active {
        ctx.theme.crimson
    } else {
        status_color(ctx.state.snapshot.status, ctx.palette)
    };
    let dot_r = 4.0;
    let dot_cx = pill_x + 18.0;
    let dot_cy = pill_y + pill_h * 0.5;
    if canvas.is_gpu() {
        canvas.radial_glow([dot_cx, dot_cy], 10.0, dot_col.with_alpha(120));
    }
    canvas.circle([dot_cx, dot_cy], dot_r, dot_col);

    // Pink-to-amber signature horizontal gesture bar.
    let bar_x = dot_cx + dot_r + 10.0;
    let bar_w = 28.0_f32.min((pill_w * 0.20).max(16.0));
    let bar_h = 4.0;
    let bar_rect = [bar_x, dot_cy - bar_h * 0.5, bar_w, bar_h];
    if canvas.is_gpu() {
        canvas.focus_glow(bar_rect, 2.0, 5.0, ctx.theme.accent_hi.with_alpha(110));
    }
    canvas.grad_h(bar_rect, 2.0, ctx.theme.accent_hi, ctx.theme.amber);

    // Bold TACTILE label (or active recording elapsed timer).
    let label = idle_pill_label(ctx.state);
    let text_x = bar_x + bar_w + 10.0;
    let text_rect = [
        text_x,
        pill_y + 4.0,
        (pill_x + pill_w - 14.0 - text_x).max(16.0),
        pill_h - 8.0,
    ];
    let fitted = canvas.fit_text_face(Face::Bold, 12.0, &label, text_rect[2]);
    let _ = canvas.text_clipped_face(text_rect, 12.0, Face::Bold, fg, TextAlign::Left, &fitted);

    canvas.tag_element(
        "gesture_pill",
        ElementRole::Beacon,
        &label,
        pill_rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
    canvas.end_region();
}

/// Draws a compact floating Touch Gamepad profile pill above the idle gesture pill.
fn draw_touch_gamepad_pill(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4], pill_top: f32) {
    let btn_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 40.0 };
    let strip_h = btn_h + 12.0;
    if pill_top - safe[1] < strip_h + 14.0 {
        return;
    }
    let strip_w = (safe[2] - 20.0).min(360.0);
    let strip_x = safe[0] + (safe[2] - strip_w) * 0.5;
    let strip_y = pill_top - strip_h - 10.0;
    let strip_rect = [strip_x, strip_y, strip_w, strip_h];

    canvas.begin_region(RegionKind::Osd, "Touch Gamepad Overlay", strip_rect);
    if canvas.is_gpu() {
        canvas.shadow(strip_rect, 16.0, 12.0, 4.0, ctx.theme.shadow_color);
    }
    let bg_solid = draw_ceramic_card(canvas, ctx, ctx.palette.bg_canvas, strip_rect, 16.0);

    // Decorative left D-pad cross.
    let pad_y = strip_y + (strip_h - 22.0) * 0.5;
    let pad_ink = ctx.palette.surface_3.blend_over(bg_solid);
    canvas.rounded_rect([strip_x + 14.0, pad_y + 7.0, 22.0, 8.0], 3.0, pad_ink);
    canvas.rounded_rect([strip_x + 21.0, pad_y, 8.0, 22.0], 3.0, pad_ink);

    // Center interactive profile cycler pill.
    let btn_w = (strip_w - 104.0).max(MIN_TOUCH_PX);
    let btn_x = strip_x + (strip_w - btn_w) * 0.5;
    let btn_y = strip_y + (strip_h - btn_h) * 0.5;
    let label = format!(
        "Touch Pad: {}",
        touch_gamepad_short(ctx.state.touch_gamepad)
    );
    draw_ceramic_button(
        canvas,
        ctx,
        bg_solid,
        CeramicBtn {
            id: "pad_overlay:cycle",
            role: ElementRole::Button,
            icon: Some(icon::GAMEPAD),
            label: &label,
            rect: [btn_x, btn_y, btn_w, btn_h],
            active: true,
            gradient_active: false,
            danger: false,
            focused: ctx.focused_id == Some("pad_overlay:cycle"),
        },
    );

    // Decorative right face-button dots.
    let dots_x = strip_x + strip_w - 38.0;
    canvas.circle([dots_x + 11.0, pad_y + 4.0], 3.5, ctx.theme.accent_hi);
    canvas.circle([dots_x + 11.0, pad_y + 18.0], 3.5, ctx.theme.amber);
    canvas.circle([dots_x + 4.0, pad_y + 11.0], 3.5, pad_ink);
    canvas.circle([dots_x + 18.0, pad_y + 11.0], 3.5, pad_ink);

    canvas.end_region();
}

/// Draws the open TACTILE 5-tab command sheet adapting between floating desktop and thumb-arc
/// mobile layouts.
fn draw_dashboard(canvas: &mut Canvas, ctx: &DrawCtx<'_>, safe: [f32; 4]) {
    let narrow = ctx.metrics.width < 760;
    let compact_h = safe[3] < 460.0;

    let (sheet_rect, sheet_radius) = if compact_h {
        let w = (safe[2] - 12.0).max(240.0);
        let h = (safe[3] - 8.0).max(220.0);
        let x = safe[0] + (safe[2] - w) * 0.5;
        let y = safe[1] + 4.0;
        ([x, y, w, h], 18.0)
    } else if narrow {
        let w = (safe[2] - 8.0).max(240.0);
        let h = (safe[3] - 12.0).min(744.0);
        let x = safe[0] + (safe[2] - w) * 0.5;
        let y = safe[1] + safe[3] - h - 4.0;
        ([x, y, w, h], 24.0)
    } else {
        let w = (safe[2] - 40.0).clamp(320.0, 920.0);
        let h = (safe[3] - 28.0).clamp(360.0, 608.0);
        let x = safe[0] + (safe[2] - w) * 0.5;
        let y = (safe[1] + safe[3] - h - 14.0).max(safe[1] + 8.0);
        ([x, y, w, h], 24.0)
    };

    // Main elevated ceramic sheet shell with GPU drop shadow and subtle warm ambient radial glows.
    if canvas.is_gpu() {
        ui_kit::glass_panel(
            canvas,
            sheet_rect,
            sheet_radius,
            ctx.theme.sheet_top,
            ctx.theme.sheet_bot,
            ctx.palette.border_strong,
            ctx.theme.specular_alpha,
            ctx.theme.shadow_color,
        );
        canvas.push_clip(sheet_rect);
        let rose_a = if ctx.theme.dark { 28 } else { 18 };
        let amber_a = if ctx.theme.dark { 22 } else { 14 };
        canvas.radial_glow(
            [sheet_rect[0] + sheet_rect[2] * 0.16, sheet_rect[1] + 24.0],
            sheet_rect[2] * 0.34,
            ctx.theme.accent_hi.with_alpha(rose_a),
        );
        canvas.radial_glow(
            [sheet_rect[0] + sheet_rect[2] * 0.84, sheet_rect[1] + 28.0],
            sheet_rect[2] * 0.28,
            ctx.theme.amber.with_alpha(amber_a),
        );
        canvas.pop_clip();
    } else {
        canvas.grad_v(
            sheet_rect,
            sheet_radius,
            ctx.theme.sheet_top,
            ctx.theme.sheet_bot,
        );
        canvas.outline(sheet_rect, sheet_radius, 1.0, ctx.palette.border_strong);
    }

    let sheet_bg = ctx
        .theme
        .sheet_top
        .lerp(ctx.theme.sheet_bot, 0.5)
        .blend_over(ctx.palette.bg_canvas);
    let pad_x = if narrow || compact_h {
        10.0
    } else {
        SHEET_PAD_X
    };
    let inner_x = sheet_rect[0] + pad_x;
    let inner_w = (sheet_rect[2] - pad_x * 2.0).max(MIN_TOUCH_PX);

    let grab_h = if compact_h { 9.0 } else { 14.0 };
    let header_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 48.0 };
    let quick_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 46.0 };
    let tab_btn_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 50.0 };
    let tab_tray_pad = if compact_h { 5.0 } else { 8.0 };
    let tab_bar_h = tab_btn_h + tab_tray_pad * 2.0;

    let top_chrome_h = grab_h + header_h + 8.0 + quick_h + 10.0;
    let top_chrome_rect = [
        sheet_rect[0],
        sheet_rect[1],
        sheet_rect[2],
        top_chrome_h.min(sheet_rect[3]),
    ];

    // Top Chrome region: grab pill, brand header bar, and quick action strip.
    canvas.begin_region(RegionKind::Chrome, "Tactile Header Chrome", top_chrome_rect);

    // Top center grab-bar pill.
    let grab_w = 44.0_f32.min(inner_w * 0.22);
    canvas.rounded_rect(
        [
            sheet_rect[0] + (sheet_rect[2] - grab_w) * 0.5,
            sheet_rect[1] + if compact_h { 3.0 } else { 6.0 },
            grab_w,
            4.0,
        ],
        2.0,
        ctx.palette.border_strong,
    );

    let mut y = sheet_rect[1] + grab_h;
    draw_header(canvas, ctx, sheet_bg, [inner_x, y, inner_w, header_h]);
    y += header_h + 4.0;
    canvas.hairline_h(
        sheet_rect[0] + 1.0,
        y,
        sheet_rect[2] - 2.0,
        ctx.palette.border_subtle,
    );
    y += 6.0;

    draw_quick_rail(canvas, ctx, sheet_bg, [inner_x, y, inner_w, quick_h]);
    y += quick_h + 6.0;
    canvas.hairline_h(
        sheet_rect[0] + 1.0,
        y,
        sheet_rect[2] - 2.0,
        ctx.palette.border_subtle,
    );
    y += if compact_h { 6.0 } else { 10.0 };

    canvas.end_region();

    // Active tab Content region strictly bounded between top chrome and bottom tab bar.
    let tab_bar_y = sheet_rect[1] + sheet_rect[3] - tab_bar_h;
    let content_bottom = tab_bar_y - if compact_h { 6.0 } else { 10.0 };
    let content_h = (content_bottom - y).max(0.0);
    if content_h >= MIN_TOUCH_PX {
        let content_rect = [inner_x, y, inner_w, content_h];
        canvas.begin_region(RegionKind::Content, "Tactile Tab Content", content_rect);
        match ctx.state.active_tab % 5 {
            0 => draw_tab_stream(canvas, ctx, sheet_bg, content_rect),
            1 => draw_tab_display(canvas, ctx, sheet_bg, content_rect),
            2 => draw_tab_audio(canvas, ctx, sheet_bg, content_rect),
            3 => draw_tab_tools(canvas, ctx, sheet_bg, content_rect),
            _ => draw_tab_stats(canvas, ctx, sheet_bg, content_rect),
        }
        canvas.end_region();
    }

    // Bottom Chrome region: full-width 5-tab thumb-arc navigation bar.
    let tab_tray_rect = [sheet_rect[0], tab_bar_y, sheet_rect[2], tab_bar_h];
    canvas.begin_region(RegionKind::Chrome, "Tactile Bottom Tabs", tab_tray_rect);
    let tray_inset = [
        sheet_rect[0] + 1.0,
        tab_bar_y,
        (sheet_rect[2] - 2.0).max(0.0),
        (tab_bar_h - 1.0).max(0.0),
    ];
    let bottom_r = (sheet_radius - 1.0).max(0.0);
    // Round the bottom tray corners to match the outer sheet curve cleanly, then square off only
    // its top seam against the content area.
    canvas.rounded_rect(tray_inset, bottom_r, ctx.theme.tray_bg);
    canvas.fill_rect(
        [
            tray_inset[0],
            tray_inset[1],
            tray_inset[2],
            bottom_r.min(tray_inset[3] * 0.5),
        ],
        ctx.theme.tray_bg,
    );
    canvas.hairline_h(
        sheet_rect[0] + 1.0,
        tab_bar_y,
        sheet_rect[2] - 2.0,
        ctx.palette.border_subtle,
    );
    canvas.outline(sheet_rect, sheet_radius, 1.0, ctx.palette.border_strong);
    let tray_solid = ctx.theme.tray_bg.blend_over(sheet_bg);
    draw_bottom_tab_bar(
        canvas,
        ctx,
        tray_solid,
        [inner_x, tab_bar_y + tab_tray_pad, inner_w, tab_btn_h],
    );
    canvas.end_region();
}

/// Draws the TACTILE header bar: pink-to-amber brand emblem, title + badges + live mono subtitle,
/// and right theme/translucency/hide action pills.
fn draw_header(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let icon_only = rect[2] < 580.0;
    let btn_h = if ctx.is_touch() { MIN_TOUCH_PX } else { 38.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let gap = 6.0;

    let (w_theme, w_glass, w_hide) = if icon_only {
        let w = if ctx.is_touch() { MIN_TOUCH_PX } else { 40.0 };
        (w, w, w)
    } else {
        (98.0, 92.0, 74.0)
    };
    let right_w = w_theme + w_glass + w_hide + gap * 2.0;
    let left_w = (rect[2] - right_w - 10.0).max(80.0);

    // Pink-to-amber brand emblem square.
    let orb_sz = if icon_only { 32.0 } else { 36.0 };
    let orb_y = rect[1] + (rect[3] - orb_sz) * 0.5;
    let orb_rect = [rect[0], orb_y, orb_sz, orb_sz];
    if canvas.is_gpu() {
        canvas.focus_glow(orb_rect, 11.0, 8.0, ctx.theme.accent_hi.with_alpha(110));
    }
    canvas.grad_h(orb_rect, 11.0, ctx.theme.accent_hi, ctx.theme.amber);
    canvas.icon(orb_rect, orb_sz * 0.54, icon::LAYERS, Color::WHITE);

    // Title row: SELKIES TACTILE + WS/WR badge + Controller/Viewer jade badge.
    let tx = rect[0] + orb_sz + 10.0;
    let text_w = (left_w - orb_sz - 10.0).max(40.0);
    let fg = best_ink(parent_bg, ctx.palette);
    let title_str = if text_w < 140.0 {
        "TACTILE"
    } else {
        "SELKIES TACTILE"
    };
    let title_sz = if icon_only { 13.0 } else { 14.5 };
    let title_meas = canvas.measure_text_face(Face::Bold, title_sz, title_str).0;
    let title_alloc = title_meas.min(text_w);
    let title_rect = [tx, rect[1] + 5.0, title_alloc, 18.0];
    let fitted_title = canvas.fit_text_face(Face::Bold, title_sz, title_str, title_rect[2]);
    let _ = canvas.text_clipped_face(
        title_rect,
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fitted_title,
    );

    // Transport pill (`WS` / `WR`) beside title.
    let mut badge_x = tx + title_alloc + 8.0;
    let badge_y = rect[1] + 4.0;
    let badge_h = 19.0;
    let proto_lbl = match ctx.state.snapshot.transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WR",
    };
    let proto_w = 34.0;
    if badge_x + proto_w <= tx + text_w {
        let proto_bg = ctx.palette.accent_soft.blend_over(parent_bg);
        let proto_fg = wcag_accent_ink(ctx.theme.accent_hi, proto_bg, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_x, badge_y, proto_w, badge_h],
            proto_lbl,
            proto_fg,
            proto_bg,
            ctx.palette.accent.with_alpha(120),
        );
        badge_x += proto_w + 6.0;
    }

    // Role pill (`Controller` / `Collab` / `Viewer`) in jade when width allows.
    let role_lbl = match ctx.state.snapshot.role {
        SessionRole::Controller => "Controller",
        SessionRole::Collaborator => "Collab",
        SessionRole::Viewer => "Viewer",
    };
    let role_w = 78.0;
    if badge_x + role_w <= tx + text_w {
        let role_bg = ctx.theme.jade_soft.blend_over(parent_bg);
        let role_fg = wcag_accent_ink(ctx.theme.jade, role_bg, ctx.palette);
        ui_kit::badge_pill(
            canvas,
            [badge_x, badge_y, role_w, badge_h],
            role_lbl,
            role_fg,
            role_bg,
            ctx.theme.jade.with_alpha(120),
        );
    }

    // Monospaced live stream subtitle below title.
    let subtitle = header_stream_subtitle(ctx.state);
    let sub_rect = [tx, rect[1] + 26.0, text_w, 16.0];
    let sub_fg = secondary_ink(parent_bg, ctx.palette);
    let fitted_sub = canvas.fit_text_face(Face::Mono, 10.5, &subtitle, sub_rect[2]);
    let _ = canvas.text_clipped_face(
        sub_rect,
        10.5,
        Face::Mono,
        sub_fg,
        TextAlign::Left,
        &fitted_sub,
    );

    canvas.tag_element(
        "tactile_title",
        ElementRole::Label,
        &format!("SELKIES TACTILE | {subtitle}"),
        [rect[0], rect[1], left_w, rect[3]],
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );

    // Right header action pills: theme, translucency, hide.
    let mut bx = rect[0] + rect[2] - right_w;
    let theme_icon = if ctx.state.theme_dark {
        icon::MOON
    } else {
        icon::SUN
    };
    let theme_lbl = if icon_only {
        ""
    } else if ctx.state.theme_dark {
        "Obsidian"
    } else {
        "Porcelain"
    };
    draw_header_pill(
        canvas,
        ctx,
        parent_bg,
        HeaderPill {
            id: "theme:toggle",
            icon: theme_icon,
            label: theme_lbl,
            accessible: if ctx.state.theme_dark {
                "Theme: Obsidian"
            } else {
                "Theme: Porcelain"
            },
            rect: [bx, btn_y, w_theme, btn_h],
            focused: ctx.focused_id == Some("theme:toggle"),
        },
    );
    bx += w_theme + gap;

    let glass_lbl = if icon_only {
        String::new()
    } else {
        translucency_badge(ctx.state.translucency)
    };
    draw_header_pill(
        canvas,
        ctx,
        parent_bg,
        HeaderPill {
            id: "translucency:cycle",
            icon: icon::LAYERS,
            label: &glass_lbl,
            accessible: "Cycle Glass Translucency",
            rect: [bx, btn_y, w_glass, btn_h],
            focused: ctx.focused_id == Some("translucency:cycle"),
        },
    );
    bx += w_glass + gap;

    draw_header_pill(
        canvas,
        ctx,
        parent_bg,
        HeaderPill {
            id: "close_dashboard",
            icon: icon::CHEVRON_DOWN,
            label: if icon_only { "" } else { "Hide" },
            accessible: "Hide TACTILE Sheet",
            rect: [bx, btn_y, w_hide, btn_h],
            focused: ctx.focused_id == Some("close_dashboard"),
        },
    );
}

/// Quick action descriptor rendered in the horizontal ceramic Quick Action Strip.
struct QuickTile<'a> {
    id: &'a str,
    role: ElementRole,
    icon: &'a str,
    title: &'a str,
    sub: String,
    active: bool,
    danger: bool,
}

/// Draws the single-row Quick Action Strip directly beneath the header bar.
fn draw_quick_rail(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let cond = conditional_ctx(ctx.state);
    let trackpad_on = setting_bool(ctx.state, &cond, "input.trackpad_mode", false);
    let kb_on = setting_bool(ctx.state, &cond, "input.keyboard_button", false);
    let is_fullscreen = ctx.state.snapshot.display_mode == DisplayMode::Fullscreen;
    let is_seamless = ctx.state.snapshot.display_mode == DisplayMode::Seamless;
    let on_display_tab = (ctx.state.active_tab % 5) == 1;

    let fs_id = if on_display_tab {
        "control:display.fullscreen"
    } else if is_fullscreen {
        "mode:windowed"
    } else {
        "mode:fullscreen"
    };
    let seamless_id = if on_display_tab {
        "control:display.seamless_mode"
    } else {
        "mode:seamless"
    };

    let mut tiles: Vec<QuickTile<'_>> = vec![
        QuickTile {
            id: "control:input.trackpad_mode",
            role: ElementRole::Toggle,
            icon: icon::HAND_TAP,
            title: if rect[2] < 460.0 {
                "Touch"
            } else {
                "Touch Mode"
            },
            sub: if trackpad_on {
                "Trackpad".to_owned()
            } else {
                "Direct".to_owned()
            },
            active: trackpad_on,
            danger: false,
        },
        QuickTile {
            id: "control:input.keyboard_button",
            role: ElementRole::Toggle,
            icon: icon::KEYBOARD,
            title: if rect[2] < 460.0 { "Keys" } else { "Keyboard" },
            sub: if kb_on {
                "Shown".to_owned()
            } else {
                "Hidden".to_owned()
            },
            active: kb_on,
            danger: false,
        },
        QuickTile {
            id: "pad_overlay:cycle",
            role: ElementRole::Button,
            icon: icon::GAMEPAD,
            title: if rect[2] < 460.0 { "Pad" } else { "Touch Pad" },
            sub: touch_gamepad_short(ctx.state.touch_gamepad).to_owned(),
            active: ctx.state.touch_gamepad != TouchGamepadProfile::Off,
            danger: false,
        },
    ];

    if ctx.state.snapshot.capabilities.supports_recording {
        let rec_sub = if ctx.state.recording.active {
            let m = ctx.state.recording.elapsed_secs / 60;
            let s = ctx.state.recording.elapsed_secs % 60;
            format!("{m:02}:{s:02}")
        } else {
            "Idle".to_owned()
        };
        tiles.push(QuickTile {
            id: "recording:toggle",
            role: ElementRole::Toggle,
            icon: icon::RECORD,
            title: if rect[2] < 460.0 { "Rec" } else { "Record MP4" },
            sub: rec_sub,
            active: ctx.state.recording.active,
            danger: ctx.state.recording.active,
        });
    }

    if rect[2] >= 520.0 {
        tiles.insert(
            2,
            QuickTile {
                id: "control:input.soft_keys",
                role: ElementRole::Button,
                icon: icon::TERMINAL,
                title: "Soft Keys",
                sub: "Macros".to_owned(),
                active: false,
                danger: false,
            },
        );
        tiles.push(QuickTile {
            id: fs_id,
            role: ElementRole::Button,
            icon: if is_fullscreen {
                icon::EXIT_FULLSCREEN
            } else {
                icon::FULLSCREEN
            },
            title: "Fullscreen",
            sub: if is_fullscreen {
                "Active".to_owned()
            } else {
                "Windowed".to_owned()
            },
            active: is_fullscreen,
            danger: false,
        });
        if ctx.state.snapshot.capabilities.supports_seamless && rect[2] >= 680.0 {
            tiles.push(QuickTile {
                id: seamless_id,
                role: ElementRole::Button,
                icon: icon::GRID,
                title: "Seamless",
                sub: if is_seamless {
                    "Active".to_owned()
                } else {
                    "Off".to_owned()
                },
                active: is_seamless,
                danger: false,
            });
        }
    }

    let count = tiles.len().max(1);
    let tile_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_TOUCH_PX);
    for (idx, tile) in tiles.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (tile_w + GAP);
        if x + tile_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        draw_quick_tile(
            canvas,
            ctx,
            parent_bg,
            tile,
            [x, rect[1], tile_w, rect[3]],
            ctx.focused_id == Some(tile.id),
        );
    }
}

/// Renders one ceramic quick-action tile with Phosphor icon, bold title, and muted state subtitle.
fn draw_quick_tile(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    tile: &QuickTile<'_>,
    rect: [f32; 4],
    focused: bool,
) {
    let radius = 12.0;
    let fill = if tile.danger {
        ctx.theme.crimson_soft.blend_over(ctx.theme.card_top)
    } else if tile.active {
        ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
    } else {
        ctx.theme.card_top
    };
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if canvas.is_gpu() && (focused || tile.active || tile.danger) {
        let glow_col = if focused {
            ctx.palette.focus_halo.with_alpha(120)
        } else if tile.danger {
            ctx.theme.crimson.with_alpha(86)
        } else {
            ctx.theme.accent_hi.with_alpha(70)
        };
        canvas.focus_glow(rect, radius, 6.0, glow_col);
    }

    canvas.rounded_rect(rect, radius, fill);
    let border = if focused {
        ctx.palette.focus_halo
    } else if tile.danger {
        ctx.theme.crimson
    } else if tile.active {
        ctx.palette.accent
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

    let compact = rect[2] < 92.0;
    let icon_sz = if compact { 15.0 } else { 17.0 };
    let icon_box = [
        rect[0] + if compact { 6.0 } else { 9.0 },
        rect[1] + (rect[3] - 20.0) * 0.5,
        18.0,
        20.0,
    ];
    let icon_col = if tile.danger {
        wcag_accent_ink(ctx.theme.crimson, bg_solid, ctx.palette)
    } else if tile.active {
        wcag_accent_ink(ctx.theme.accent_hi, bg_solid, ctx.palette)
    } else {
        fg
    };
    canvas.icon(icon_box, icon_sz, tile.icon, icon_col);

    let tx = icon_box[0] + icon_box[2] + if compact { 4.0 } else { 7.0 };
    let tw = (rect[0] + rect[2] - tx - 6.0).max(12.0);
    let title_rect = [tx, rect[1] + 8.0, tw, 15.0];
    let sub_rect = [tx, rect[1] + 24.0, tw, 14.0];

    let title_sz = if compact { 10.5 } else { 11.5 };
    let sub_sz = 9.5;
    let fit_title = canvas.fit_text_face(Face::Bold, title_sz, tile.title, title_rect[2]);
    let fit_sub = canvas.fit_text_face(Face::Regular, sub_sz, &tile.sub, sub_rect[2]);

    let sub_col = if tile.danger {
        wcag_accent_ink(ctx.theme.crimson, bg_solid, ctx.palette)
    } else if tile.active {
        wcag_accent_ink(ctx.theme.amber, bg_solid, ctx.palette)
    } else {
        secondary_ink(bg_solid, ctx.palette)
    };

    let _ = canvas.text_clipped_face(
        title_rect,
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let _ = canvas.text_clipped_face(
        sub_rect,
        sub_sz,
        Face::Regular,
        sub_col,
        TextAlign::Left,
        &fit_sub,
    );

    canvas.tag_element(
        tile.id,
        tile.role,
        &format!("{} ({})", tile.title, tile.sub),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the full-width 5-tab thumb-arc navigation bar anchored at the bottom of the sheet.
fn draw_bottom_tab_bar(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let tabs: [(&str, &str, &str, &str); 5] = [
        ("tab:0", icon::PLAY, "Stream", "sections.video.title"),
        ("tab:1", icon::MONITOR, "Display", "sections.screen.title"),
        ("tab:2", icon::SPEAKER, "Audio", "sections.audio.title"),
        ("tab:3", icon::FOLDER, "Tools", "category.workspace"),
        ("tab:4", icon::ACTIVITY, "Stats", "sections.stats.title"),
    ];
    let active_idx = ctx.state.active_tab % 5;
    let count = tabs.len();
    let tab_w = ((rect[2] - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_TOUCH_PX);

    for (idx, &(id, glyph, en_short, i18n_key)) in tabs.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (tab_w + GAP);
        if x + tab_w > rect[0] + rect[2] + 0.5 {
            break;
        }
        let tab_rect = [x, rect[1], tab_w, rect[3]];
        let active = idx == active_idx;
        let focused = ctx.focused_id == Some(id);
        let radius = 14.0;

        let (bg_solid, fg) = if active {
            let mid = ctx.theme.accent_hi.lerp(ctx.theme.accent_lo, 0.5);
            if canvas.is_gpu() {
                canvas.focus_glow(tab_rect, radius, 10.0, ctx.theme.accent_hi.with_alpha(120));
            }
            canvas.grad_h(tab_rect, radius, ctx.theme.accent_hi, ctx.theme.accent_lo);
            if focused {
                canvas.outline(tab_rect, radius, 2.0, Color::WHITE);
            }
            (mid, contrast_on_accent(mid))
        } else {
            let fill = if focused {
                ctx.theme.card_top
            } else {
                Color::TRANSPARENT
            };
            let bg = fill.blend_over(parent_bg);
            if focused {
                if canvas.is_gpu() {
                    canvas.focus_glow(
                        tab_rect,
                        radius,
                        7.0,
                        ctx.palette.focus_halo.with_alpha(120),
                    );
                }
                canvas.rounded_rect(tab_rect, radius, fill);
                canvas.outline(tab_rect, radius, 2.0, ctx.palette.focus_halo);
            }
            (bg, secondary_ink(bg, ctx.palette))
        };

        let icon_rect = [x, rect[1] + 5.0, tab_w, 22.0];
        canvas.icon(icon_rect, 18.0, glyph, fg);

        let label = terse_tab_label(ctx.translator, en_short, i18n_key);
        let lbl_rect = [
            x + 4.0,
            rect[1] + rect[3] - 19.0,
            (tab_w - 8.0).max(8.0),
            15.0,
        ];
        let face = if active { Face::Bold } else { Face::Regular };
        let fit_lbl = canvas.fit_text_face(face, 10.5, &label, lbl_rect[2]);
        let _ = canvas.text_clipped_face(lbl_rect, 10.5, face, fg, TextAlign::Center, &fit_lbl);

        canvas.tag_element(
            id,
            ElementRole::Tab,
            &label,
            tab_rect,
            focused,
            true,
            Some(fg),
            Some(bg_solid),
        );
    }
}

/// Draws Tab 0 (`Stream`): One-Tap Stream Profiles card, Transport & Codec card, Rate & Cadence
/// Scrubbers card, and Stream Channel pills.
fn draw_tab_stream(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let compact_h = rect[3] < 240.0;
    let wide = rect[2] >= 620.0;
    let mut y = rect[1];

    // 1. One-Tap Stream Profiles ceramic card (file-driven state.presets.presets).
    if !ctx.state.presets.presets.is_empty() {
        let presets: Vec<&QualityPreset> = ctx.state.presets.presets.iter().take(4).collect();
        let cols = if rect[2] >= 520.0 {
            presets.len().max(1)
        } else {
            2
        };
        let rows = presets.len().div_ceil(cols);
        let preset_h = if compact_h { MIN_TOUCH_PX } else { 54.0 };
        let card_pad = if compact_h { 8.0 } else { CARD_PAD };
        let head_h = 20.0;
        let card_h = card_pad * 2.0
            + head_h
            + 6.0
            + (rows as f32) * preset_h
            + ((rows.saturating_sub(1)) as f32) * GAP;

        if y + card_h <= bottom + 0.5 {
            let card_rect = [rect[0], y, rect[2], card_h];
            let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
            let inner_x = card_rect[0] + card_pad;
            let inner_w = card_rect[2] - card_pad * 2.0;

            // Card header: title + active preset amber pill.
            let active_name = ctx
                .state
                .active_preset_id
                .as_deref()
                .and_then(|id| ctx.state.presets.find(id))
                .map_or("Custom", |p| p.label.as_str());
            let pill_w = 88.0_f32.min(inner_w * 0.36);
            let kicker_rect = [
                inner_x,
                card_rect[1] + card_pad,
                inner_w - pill_w - 8.0,
                head_h,
            ];
            let kicker_fg = best_ink(card_bg, ctx.palette);
            let fit_head =
                canvas.fit_text_face(Face::Bold, 12.5, "One-Tap Stream Profiles", kicker_rect[2]);
            let _ = canvas.text_clipped_face(
                kicker_rect,
                12.5,
                Face::Bold,
                kicker_fg,
                TextAlign::Left,
                &fit_head,
            );

            let badge_bg = ctx.theme.amber_soft.blend_over(card_bg);
            let badge_fg = wcag_accent_ink(ctx.theme.amber, badge_bg, ctx.palette);
            ui_kit::badge_pill(
                canvas,
                [
                    inner_x + inner_w - pill_w,
                    card_rect[1] + card_pad,
                    pill_w,
                    head_h,
                ],
                active_name,
                badge_fg,
                badge_bg,
                ctx.theme.amber.with_alpha(120),
            );

            let grid_y0 = card_rect[1] + card_pad + head_h + 6.0;
            for row_idx in 0..rows {
                let start = row_idx * cols;
                let end = (start + cols).min(presets.len());
                let slice = &presets[start..end];
                let item_w = ((inner_w - GAP * ((slice.len() - 1) as f32)) / (slice.len() as f32))
                    .max(MIN_TOUCH_PX);
                let py = grid_y0 + (row_idx as f32) * (preset_h + GAP);
                for (c_idx, preset) in slice.iter().enumerate() {
                    let px = inner_x + (c_idx as f32) * (item_w + GAP);
                    draw_preset_card(canvas, ctx, card_bg, preset, [px, py, item_w, preset_h]);
                }
            }

            y += card_h + ROW_GAP;
        }
    }

    // 2. Bottom section: Transport & Codec + Rate & Cadence Scrubbers.
    let rem_h = (bottom - y).max(0.0);
    if rem_h < MIN_TOUCH_PX + 20.0 {
        return;
    }

    if wide {
        let col_w = (rect[2] - ROW_GAP) * 0.5;
        let left_rect = [rect[0], y, col_w, rem_h];
        let right_rect = [rect[0] + col_w + ROW_GAP, y, col_w, rem_h];
        draw_stream_transport_card(canvas, ctx, parent_bg, left_rect, compact_h);
        draw_stream_scrubbers_card(canvas, ctx, parent_bg, right_rect, compact_h);
    } else {
        // Stacked cards on narrow viewports (e.g., MobilePortrait) sized so Transport, 6-codec
        // strip, and both Framerate + Video Bitrate scrubbers stay visible without clipping.
        let transport_h = if rem_h >= 348.0 {
            182.0
        } else if rem_h >= 240.0 {
            142.0
        } else {
            rem_h
        };
        let top_rect = [rect[0], y, rect[2], transport_h];
        draw_stream_transport_card(canvas, ctx, parent_bg, top_rect, compact_h);
        y += transport_h + ROW_GAP;

        let scrub_h = (bottom - y).max(0.0);
        if scrub_h >= 104.0 {
            draw_stream_scrubbers_card(
                canvas,
                ctx,
                parent_bg,
                [rect[0], y, rect[2], scrub_h],
                false,
            );
        }
    }
}

/// Draws a single preset profile card (`preset:<id>`) with glowing pink selection state and mono
/// spec summary.
fn draw_preset_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = ctx.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = ctx.focused_id == Some(id.as_str());
    let radius = 12.0;

    let (fill_l, fill_r) = if active {
        (
            ctx.palette.accent_soft.blend_over(ctx.theme.card_top),
            ctx.theme.amber_soft.blend_over(ctx.theme.card_bot),
        )
    } else {
        (ctx.palette.surface_2, ctx.palette.surface_2)
    };
    let bg_solid = fill_l.lerp(fill_r, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if canvas.is_gpu() && (focused || active) {
        let glow = if focused {
            ctx.palette.focus_halo.with_alpha(130)
        } else {
            ctx.theme.accent_hi.with_alpha(80)
        };
        canvas.focus_glow(rect, radius, 7.0, glow);
    }

    if active {
        canvas.grad_h(rect, radius, fill_l, fill_r);
    } else {
        canvas.rounded_rect(rect, radius, fill_l);
    }
    let border = if focused {
        ctx.palette.focus_halo
    } else if active {
        ctx.palette.accent
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(
        rect,
        radius,
        if focused || active { 1.5 } else { 1.0 },
        border,
    );

    let pad_x = 10.0;
    let tw = (rect[2] - pad_x * 2.0).max(16.0);
    let title_rect = [rect[0] + pad_x, rect[1] + 8.0, tw, 16.0];
    let spec_rect = [rect[0] + pad_x, rect[1] + rect[3] - 20.0, tw, 14.0];

    let spec = preset_spec_summary(preset, rect[2] < 185.0);
    let fit_title = canvas.fit_text_face(Face::Bold, 12.0, &preset.label, title_rect[2]);
    let fit_spec = canvas.fit_text_face(Face::Mono, 9.5, &spec, spec_rect[2]);
    let sub_fg = secondary_ink(bg_solid, ctx.palette);

    let _ = canvas.text_clipped_face(
        title_rect,
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let _ = canvas.text_clipped_face(
        spec_rect,
        9.5,
        Face::Mono,
        sub_fg,
        TextAlign::Left,
        &fit_spec,
    );

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &format!("{} ({spec})", preset.label),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the left Tab 0 ceramic card: Transport & Codec (WebSockets/WebRTC toggle, 6-codec pill
/// strip, and Full Color / 10-Bit / Paint-Over toggle switches).
fn draw_stream_transport_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact_h: bool,
) {
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, rect, 16.0);
    let tight = compact_h || rect[3] < 200.0;
    let pad = if tight { 9.0 } else { CARD_PAD };
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    // Header: Transport & Codec + sky Explicit Pick pill.
    let head_h = 20.0;
    let pill_w = 110.0_f32.min(w * 0.44);
    let fg = best_ink(card_bg, ctx.palette);
    let title_box = [x, y, (w - pill_w - 8.0).max(20.0), head_h];
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Transport & Codec", title_box[2]);
    let _ = canvas.text_clipped_face(title_box, 12.5, Face::Bold, fg, TextAlign::Left, &fit_title);

    let sky_bg = ctx.theme.sky_soft.blend_over(card_bg);
    let sky_fg = wcag_accent_ink(ctx.theme.sky, sky_bg, ctx.palette);
    ui_kit::badge_pill(
        canvas,
        [x + w - pill_w, y, pill_w, head_h],
        "Explicit Pick",
        sky_fg,
        sky_bg,
        ctx.theme.sky.with_alpha(120),
    );
    y += head_h + if tight { 5.0 } else { 8.0 };

    let ctl_h = ctx.control_h();
    let cond = conditional_ctx(ctx.state);

    // Compact landscape layout places Transport and Encoder side-by-side on one 48px row.
    if compact_h {
        if y + ctl_h <= bottom + 0.5 {
            let half_w = (w - GAP) * 0.5;
            draw_transport_segmented(canvas, ctx, card_bg, [x, y, half_w, ctl_h]);
            draw_codec_pill_strip(
                canvas,
                ctx,
                &cond,
                card_bg,
                [x + half_w + GAP, y, half_w, ctl_h],
            );
        }
        return;
    }

    // Sub-kicker + Dual-mode WebSockets / WebRTC segmented bar.
    let sub_fg = secondary_ink(card_bg, ctx.palette);
    let sub_h = if tight { 14.0 } else { 16.0 };
    let sec_gap = if tight { 6.0 } else { 10.0 };
    if y + sub_h + ctl_h <= bottom + 0.5 {
        let lbl = canvas.fit_text_face(Face::Regular, 10.5, "Streaming Transport (Dual-Mode)", w);
        let _ = canvas.text_clipped_face(
            [x, y, w, 13.0],
            10.5,
            Face::Regular,
            sub_fg,
            TextAlign::Left,
            &lbl,
        );
        y += sub_h;
        draw_transport_segmented(canvas, ctx, card_bg, [x, y, w, ctl_h]);
        y += ctl_h + sec_gap;
    }

    // Sub-kicker + Crisp 6-codec pill row (`H.264`, `H.265`, `VP8`, `VP9`, `AV1`, `JPEG`).
    if y + sub_h + ctl_h <= bottom + 0.5 {
        let lbl = canvas.fit_text_face(Face::Regular, 10.5, "Video Encoder", w);
        let _ = canvas.text_clipped_face(
            [x, y, w, 13.0],
            10.5,
            Face::Regular,
            sub_fg,
            TextAlign::Left,
            &lbl,
        );
        y += sub_h;
        draw_codec_pill_strip(canvas, ctx, &cond, card_bg, [x, y, w, ctl_h]);
        y += ctl_h + sec_gap;
    }

    // Bottom row of real ui_kit::toggle_switch toggles (`Full Color`, `10-Bit`, `Paint-Over`).
    if y + ctl_h <= bottom + 0.5 {
        let toggles: [(&str, &str, &str); 3] = [
            ("control:video.chroma_444", "video_fullcolor", "Full Color"),
            ("control:video.ten_bit", "video_10bit", "10-Bit"),
            (
                "control:video.paint_over",
                "use_paint_over_quality",
                "Paint-Over",
            ),
        ];
        let tile_w = ((w - GAP * 2.0) / 3.0).max(MIN_TOUCH_PX);
        for (idx, &(id, key, label)) in toggles.iter().enumerate() {
            let tx = x + (idx as f32) * (tile_w + GAP);
            if tx + tile_w > x + w + 0.5 {
                break;
            }
            let on = setting_bool(ctx.state, &cond, key, false);
            draw_compact_toggle_chip(
                canvas,
                ctx,
                card_bg,
                id,
                label,
                on,
                [tx, y, tile_w, ctl_h],
                ctx.focused_id == Some(id),
            );
        }
    }
}

/// Draws the glowing dual-mode `WebSockets` vs `WebRTC` segmented selector
/// (`control:telemetry.transport_switch`).
fn draw_transport_segmented(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let id = "control:telemetry.transport_switch";
    let focused = ctx.focused_id == Some(id);
    let is_ws = ctx.state.snapshot.transport == TransportKind::WebSockets;
    let half = (rect[2] - 6.0) * 0.5;
    let left_r = [rect[0], rect[1], half, rect[3]];
    let right_r = [rect[0] + half + 6.0, rect[1], half, rect[3]];

    let active_mid = ctx.theme.accent_hi.lerp(ctx.theme.accent_lo, 0.5);
    let inactive_fill = ctx.palette.surface_2;
    let inactive_solid = inactive_fill.blend_over(parent_bg);

    for (seg_rect, label, active) in [(left_r, "WebSockets", is_ws), (right_r, "WebRTC", !is_ws)] {
        let radius = 12.0;
        let fg = if active {
            if canvas.is_gpu() {
                canvas.focus_glow(seg_rect, radius, 9.0, ctx.theme.accent_hi.with_alpha(120));
            }
            canvas.grad_h(seg_rect, radius, ctx.theme.accent_hi, ctx.theme.accent_lo);
            contrast_on_accent(active_mid)
        } else {
            canvas.rounded_rect(seg_rect, radius, inactive_fill);
            canvas.outline(seg_rect, radius, 1.0, ctx.palette.border_subtle);
            secondary_ink(inactive_solid, ctx.palette)
        };
        let tbox = [
            seg_rect[0] + 6.0,
            seg_rect[1] + 6.0,
            (seg_rect[2] - 12.0).max(8.0),
            seg_rect[3] - 12.0,
        ];
        let fit = canvas.fit_text_face(Face::Bold, 12.0, label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, 12.0, Face::Bold, fg, TextAlign::Center, &fit);
    }

    if focused {
        if canvas.is_gpu() {
            canvas.focus_glow(rect, 13.0, 8.0, ctx.palette.focus_halo.with_alpha(130));
        }
        canvas.outline(rect, 13.0, 2.0, ctx.palette.focus_halo);
    }

    let active_lbl = if is_ws { "WebSockets" } else { "WebRTC" };
    canvas.tag_element(
        id,
        ElementRole::Chip,
        &format!("Transport: {active_lbl}"),
        rect,
        focused,
        true,
        Some(contrast_on_accent(active_mid)),
        Some(active_mid),
    );
}

/// Draws the 6-codec pill strip (`H.264`, `H.265`, `VP8`, `VP9`, `AV1`, `JPEG`) bound to
/// `control:video.encoder`.
fn draw_codec_pill_strip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    cond: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let id = "control:video.encoder";
    let focused = ctx.focused_id == Some(id);
    let resolved = ctx.state.settings.resolve("encoder", cond);
    let cur_enc = resolved
        .value
        .as_str()
        .unwrap_or("x264enc")
        .to_ascii_lowercase();

    let codecs: [(&str, bool); 6] = [
        ("H.264", cur_enc.contains("264") || cur_enc.is_empty()),
        ("H.265", cur_enc.contains("265") || cur_enc.contains("hevc")),
        ("VP8", cur_enc.contains("vp8")),
        ("VP9", cur_enc.contains("vp9")),
        ("AV1", cur_enc.contains("av1")),
        ("JPEG", cur_enc.contains("jpeg")),
    ];

    let pill_gap = 5.0;
    let count = if rect[2] < 240.0 { 4 } else { codecs.len() };
    let pill_w = (rect[2] - pill_gap * ((count - 1) as f32)) / (count as f32);
    let active_mid = ctx.theme.accent_hi.lerp(ctx.theme.accent_lo, 0.5);
    let inactive_solid = ctx.palette.surface_2.blend_over(parent_bg);

    for (idx, &(name, is_active)) in codecs.iter().take(count).enumerate() {
        let px = rect[0] + (idx as f32) * (pill_w + pill_gap);
        let pr = [px, rect[1], pill_w, rect[3]];
        let radius = 11.0;
        let fg = if is_active {
            if canvas.is_gpu() {
                canvas.focus_glow(pr, radius, 8.0, ctx.theme.accent_hi.with_alpha(120));
            }
            canvas.grad_h(pr, radius, ctx.theme.accent_hi, ctx.theme.accent_lo);
            contrast_on_accent(active_mid)
        } else {
            canvas.rounded_rect(pr, radius, ctx.palette.surface_2);
            canvas.outline(pr, radius, 1.0, ctx.palette.border_subtle);
            secondary_ink(inactive_solid, ctx.palette)
        };
        let tbox = [
            px + 3.0,
            rect[1] + 6.0,
            (pill_w - 6.0).max(8.0),
            rect[3] - 12.0,
        ];
        let font_sz = if pill_w < 54.0 { 10.0 } else { 11.5 };
        let fit = canvas.fit_text_face(Face::Bold, font_sz, name, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Center, &fit);
    }

    if focused {
        if canvas.is_gpu() {
            canvas.focus_glow(rect, 12.0, 8.0, ctx.palette.focus_halo.with_alpha(130));
        }
        canvas.outline(rect, 12.0, 2.0, ctx.palette.focus_halo);
    }

    let active_name = codecs
        .iter()
        .find(|&&(_, a)| a)
        .map_or("H.264", |&(n, _)| n);
    canvas.tag_element(
        id,
        ElementRole::Chip,
        &format!("Video Encoder: {active_name}"),
        rect,
        focused,
        true,
        Some(contrast_on_accent(active_mid)),
        Some(active_mid),
    );
}

/// Draws the right Tab 0 ceramic card: Rate & Cadence Scrubbers (Framerate and Video Bitrate
/// horizontal gesture scrubbers) plus Stream Channel quick pills.
fn draw_stream_scrubbers_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact_h: bool,
) {
    let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, rect, 16.0);
    let tight = compact_h || rect[3] < 190.0;
    let pad = if tight { 9.0 } else { CARD_PAD };
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(MIN_TOUCH_PX);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    let head_h = 20.0;
    let fg = best_ink(card_bg, ctx.palette);
    let pill_w = 84.0_f32.min(w * 0.36);
    let title_box = [x, y, (w - pill_w - 8.0).max(20.0), head_h];
    let fit_title =
        canvas.fit_text_face(Face::Bold, 12.5, "Rate & Cadence Scrubbers", title_box[2]);
    let _ = canvas.text_clipped_face(title_box, 12.5, Face::Bold, fg, TextAlign::Left, &fit_title);

    let hint_bg = ctx.palette.surface_3.blend_over(card_bg);
    ui_kit::badge_pill(
        canvas,
        [x + w - pill_w, y, pill_w, head_h],
        "Drag / Tap",
        secondary_ink(hint_bg, ctx.palette),
        hint_bg,
        ctx.palette.border_subtle,
    );
    y += head_h + if tight { 5.0 } else { 10.0 };

    let cond = conditional_ctx(ctx.state);
    let fps_val = setting_f64(ctx.state, &cond, "framerate", 60.0).clamp(8.0, 240.0);
    let fps_frac = ((fps_val - 8.0) / (144.0 - 8.0)).clamp(0.0, 1.0) as f32;
    let bitrate_kbps =
        setting_f64(ctx.state, &cond, "video_bitrate", 8_000.0).clamp(100.0, 50_000.0);
    let bitrate_frac = ((bitrate_kbps - 100.0) / (40_000.0 - 100.0)).clamp(0.0, 1.0) as f32;
    let bitrate_str = if bitrate_kbps >= 1_000.0 {
        format!("{:.1} Mbps", bitrate_kbps / 1_000.0)
    } else {
        format!("{bitrate_kbps:.0} kbps")
    };

    if compact_h {
        let scrub_h = (bottom - y).clamp(MIN_TOUCH_PX, 56.0);
        if y + MIN_TOUCH_PX <= bottom + 0.5 {
            let half = (w - GAP) * 0.5;
            draw_scrubber_control(
                canvas,
                ctx,
                card_bg,
                ScrubberSpec {
                    id: "control:video.framerate",
                    label: "Framerate",
                    readout: &format!("{fps_val:.0} fps"),
                    frac: fps_frac,
                    stops: &["8", "60", "120", "Disp"],
                    rect: [x, y, half, scrub_h],
                },
            );
            draw_scrubber_control(
                canvas,
                ctx,
                card_bg,
                ScrubberSpec {
                    id: "control:video.bitrate",
                    label: "Bitrate",
                    readout: &bitrate_str,
                    frac: bitrate_frac,
                    stops: &["100k", "8M", "40M"],
                    rect: [x + half + GAP, y, half, scrub_h],
                },
            );
        }
        return;
    }

    let scrub_h = if bottom - y >= 140.0 {
        60.0
    } else if bottom - y >= 118.0 {
        56.0
    } else {
        54.0
    };
    let scrub_gap = if tight { 5.0 } else { 8.0 };
    if y + scrub_h <= bottom + 0.5 {
        draw_scrubber_control(
            canvas,
            ctx,
            card_bg,
            ScrubberSpec {
                id: "control:video.framerate",
                label: "Framerate",
                readout: &format!("{fps_val:.0} fps"),
                frac: fps_frac,
                stops: &["8", "60", "120", "Disp"],
                rect: [x, y, w, scrub_h],
            },
        );
        y += scrub_h + scrub_gap;
    }

    if y + scrub_h <= bottom + 0.5 {
        draw_scrubber_control(
            canvas,
            ctx,
            card_bg,
            ScrubberSpec {
                id: "control:video.bitrate",
                label: "Video Bitrate (CBR)",
                readout: &bitrate_str,
                frac: bitrate_frac,
                stops: &["100k", "8M", "40M"],
                rect: [x, y, w, scrub_h],
            },
        );
        y += scrub_h + 10.0;
    }

    // Stream Channels pill row at the bottom of the right card when space permits.
    let ctl_h = ctx.control_h();
    if y + ctl_h <= bottom + 0.5 {
        let streams: [(&str, &str, &str, bool); 5] = [
            (
                "stream:video",
                icon::VIDEO,
                "Video",
                setting_bool(ctx.state, &cond, "video_enabled", true),
            ),
            (
                "stream:audio",
                icon::SPEAKER,
                "Audio",
                setting_bool(ctx.state, &cond, "audio_enabled", true),
            ),
            (
                "stream:microphone",
                icon::MIC,
                "Mic",
                setting_bool(ctx.state, &cond, "microphone_enabled", false),
            ),
            (
                "stream:webcam",
                icon::CAMERA,
                "Cam",
                setting_bool(ctx.state, &cond, "webcam_enabled", false),
            ),
            (
                "stream:gamepad",
                icon::GAMEPAD,
                "Pad",
                setting_bool(ctx.state, &cond, "gamepad_enabled", true),
            ),
        ];
        let count = streams.len();
        let pill_gap = 6.0;
        let item_w = ((w - pill_gap * ((count - 1) as f32)) / (count as f32)).max(MIN_TOUCH_PX);
        for (idx, &(id, glyph, lbl, active)) in streams.iter().enumerate() {
            let sx = x + (idx as f32) * (item_w + pill_gap);
            if sx + item_w > x + w + 0.5 {
                break;
            }
            draw_ceramic_button(
                canvas,
                ctx,
                card_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Toggle,
                    icon: if item_w >= 64.0 { Some(glyph) } else { None },
                    label: lbl,
                    rect: [sx, y, item_w, ctl_h],
                    active,
                    gradient_active: false,
                    danger: false,
                    focused: ctx.focused_id == Some(id),
                },
            );
        }
    }
}

/// Parameters for a labeled [`ui_kit::scrubber_bar`] control row.
struct ScrubberSpec<'a> {
    id: &'a str,
    label: &'a str,
    readout: &'a str,
    frac: f32,
    stops: &'a [&'a str],
    rect: [f32; 4],
}

/// Renders one interactive TACTILE gesture scrubber with bold label, bright amber mono readout,
/// and `ui_kit::scrubber_bar` inside a recessed trough.
fn draw_scrubber_control(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    spec: ScrubberSpec<'_>,
) {
    let focused = ctx.focused_id == Some(spec.id);
    let fg = best_ink(parent_bg, ctx.palette);
    let amber_ink = wcag_accent_ink(ctx.theme.amber, parent_bg, ctx.palette);

    if focused {
        if canvas.is_gpu() {
            canvas.focus_glow(spec.rect, 10.0, 7.0, ctx.palette.focus_halo.with_alpha(120));
        }
        canvas.outline(spec.rect, 10.0, 2.0, ctx.palette.focus_halo);
    }

    let pad_x = 4.0;
    let inner_x = spec.rect[0] + pad_x;
    let inner_w = (spec.rect[2] - pad_x * 2.0).max(20.0);
    let val_w = 78.0_f32.min(inner_w * 0.45);

    let lbl_rect = [
        inner_x,
        spec.rect[1] + 2.0,
        (inner_w - val_w - 6.0).max(16.0),
        16.0,
    ];
    let val_rect = [inner_x + inner_w - val_w, spec.rect[1] + 2.0, val_w, 16.0];

    let fit_lbl = canvas.fit_text_face(Face::Bold, 11.5, spec.label, lbl_rect[2]);
    let fit_val = canvas.fit_text_face(Face::MonoBold, 12.0, spec.readout, val_rect[2]);
    let _ = canvas.text_clipped_face(lbl_rect, 11.5, Face::Bold, fg, TextAlign::Left, &fit_lbl);
    let _ = canvas.text_clipped_face(
        val_rect,
        12.0,
        Face::MonoBold,
        amber_ink,
        TextAlign::Right,
        &fit_val,
    );

    let bar_y = spec.rect[1] + 21.0;
    let bar_h = (spec.rect[1] + spec.rect[3] - bar_y - 2.0).max(26.0);
    let stop_fg = secondary_ink(parent_bg, ctx.palette);
    ui_kit::scrubber_bar(
        canvas,
        [inner_x, bar_y, inner_w, bar_h],
        spec.frac,
        ctx.theme.accent_hi,
        ctx.theme.amber,
        ctx.theme.trough,
        spec.stops,
        stop_fg,
    );

    canvas.tag_element(
        spec.id,
        ElementRole::Slider,
        &format!("{}: {}", spec.label, spec.readout),
        spec.rect,
        focused,
        true,
        Some(fg),
        Some(parent_bg),
    );
}

/// Draws Tab 1 (`Display`): Display mode selector cards (`Windowed`, `Fullscreen`, capability-gated
/// `Seamless`) and Display/Input `CONTROL_CATALOG` rows with real `ui_kit::toggle_switch`es.
fn draw_tab_display(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let compact_h = rect[3] < 240.0;
    let pad = if compact_h { 8.0 } else { CARD_PAD };
    let ctl_h = ctx.control_h();

    // 1. Display Presentation Mode ceramic card.
    let mode_card_h = pad * 2.0 + 18.0 + 8.0 + ctl_h;
    if y + mode_card_h <= bottom + 0.5 {
        let card_rect = [rect[0], y, rect[2], mode_card_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = card_rect[2] - pad * 2.0;

        let res_tag = format!(
            "{}x{}",
            ctx.state.snapshot.telemetry.width.max(1280),
            ctx.state.snapshot.telemetry.height.max(720)
        );
        ui_kit::section_kicker(
            canvas,
            [ix, card_rect[1] + pad, iw, 16.0],
            "DISPLAY PRESENTATION",
            Some((
                &res_tag,
                wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette),
            )),
            secondary_ink(card_bg, ctx.palette),
        );

        let mut modes: Vec<(&str, &str, String, bool)> = vec![
            (
                "mode:windowed",
                icon::MONITOR,
                ctx.translator.tl("display.windowed"),
                ctx.state.snapshot.display_mode == DisplayMode::Windowed,
            ),
            (
                "mode:fullscreen",
                icon::FULLSCREEN,
                ctx.translator.tl("display.fullscreen"),
                ctx.state.snapshot.display_mode == DisplayMode::Fullscreen,
            ),
        ];
        if ctx.state.snapshot.capabilities.supports_seamless {
            modes.push((
                "mode:seamless",
                icon::GRID,
                "Seamless".to_owned(),
                ctx.state.snapshot.display_mode == DisplayMode::Seamless,
            ));
        }

        let my = card_rect[1] + pad + 24.0;
        let item_w =
            ((iw - GAP * ((modes.len() - 1) as f32)) / (modes.len() as f32)).max(MIN_TOUCH_PX);
        for (idx, (id, glyph, label, active)) in modes.iter().enumerate() {
            let mx = ix + (idx as f32) * (item_w + GAP);
            draw_ceramic_button(
                canvas,
                ctx,
                card_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Chip,
                    icon: Some(glyph),
                    label,
                    rect: [mx, my, item_w, ctl_h],
                    active: *active,
                    gradient_active: *active,
                    danger: false,
                    focused: ctx.focused_id == Some(*id),
                },
            );
        }

        y += mode_card_h + ROW_GAP;
    }

    // 2. Display & Input CONTROL_CATALOG rows (excluding controls already in Quick Action Strip).
    let mut controls: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Display),
        "",
        ctx.state.snapshot.transport,
        ctx.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| !matches!(spec.id, "display.fullscreen" | "display.seamless_mode"))
    .collect();

    controls.extend(
        filter_controls(
            Some(ControlCategory::Input),
            "",
            ctx.state.snapshot.transport,
            ctx.state.snapshot.capabilities,
            false,
        )
        .into_iter()
        .filter(|spec| {
            !matches!(
                spec.id,
                "input.trackpad_mode" | "input.keyboard_button" | "input.soft_keys"
            )
        }),
    );

    draw_control_grid(
        canvas,
        ctx,
        parent_bg,
        [rect[0], y, rect[2], (bottom - y).max(0.0)],
        &controls,
    );
}

/// Draws Tab 2 (`Audio`): Audio/Mic/Webcam pipeline cards, Output Volume `ui_kit::slider_bar`,
/// and Audio/Media `CONTROL_CATALOG` rows.
fn draw_tab_audio(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let compact_h = rect[3] < 240.0;
    let pad = if compact_h { 8.0 } else { CARD_PAD };
    let ctl_h = ctx.control_h();
    let cond = conditional_ctx(ctx.state);

    // 1. Audio / Microphone / Webcam Pipeline Cards.
    let pipe_h = pad * 2.0 + 18.0 + 8.0 + ctl_h;
    if y + pipe_h <= bottom + 0.5 {
        let card_rect = [rect[0], y, rect[2], pipe_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 16.0);
        let ix = card_rect[0] + pad;
        let iw = card_rect[2] - pad * 2.0;

        let abps = ctx.state.snapshot.telemetry.audio_bitrate_kbps.max(128);
        let tag = format!("{abps} kbps");
        ui_kit::section_kicker(
            canvas,
            [ix, card_rect[1] + pad, iw, 16.0],
            "AUDIO & CAPTURE PIPELINES",
            Some((&tag, wcag_accent_ink(ctx.theme.jade, card_bg, ctx.palette))),
            secondary_ink(card_bg, ctx.palette),
        );

        let audio_on = setting_bool(ctx.state, &cond, "audio_enabled", true);
        let mic_on = setting_bool(ctx.state, &cond, "microphone_enabled", false);
        let cam_on = setting_bool(ctx.state, &cond, "webcam_enabled", false);

        let pipes = [
            (
                "stream:audio",
                if audio_on {
                    icon::SPEAKER
                } else {
                    icon::SPEAKER_SLASH
                },
                "Audio",
                audio_on,
            ),
            (
                "stream:microphone",
                if mic_on { icon::MIC } else { icon::MIC_SLASH },
                "Microphone",
                mic_on,
            ),
            ("stream:webcam", icon::CAMERA, "Webcam", cam_on),
        ];

        let py = card_rect[1] + pad + 24.0;
        let item_w = ((iw - GAP * 2.0) / 3.0).max(MIN_TOUCH_PX);
        for (idx, (id, glyph, lbl, active)) in pipes.iter().enumerate() {
            let px = ix + (idx as f32) * (item_w + GAP);
            draw_pipeline_card(
                canvas,
                ctx,
                card_bg,
                id,
                glyph,
                lbl,
                *active,
                [px, py, item_w, ctl_h],
                ctx.focused_id == Some(*id),
            );
        }
        y += pipe_h + ROW_GAP;
    }

    // 2. Output Volume Slider card (`control:audio.volume`).
    let vol_h = if compact_h { 58.0 } else { 66.0 };
    if y + vol_h <= bottom + 0.5 {
        let vol_rect = [rect[0], y, rect[2], vol_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, vol_rect, 16.0);
        let vol_pct = setting_f64(ctx.state, &cond, "audio.volume", 100.0).clamp(0.0, 100.0);
        let focused = ctx.focused_id == Some("control:audio.volume");
        if focused {
            if canvas.is_gpu() {
                canvas.focus_glow(vol_rect, 16.0, 8.0, ctx.palette.focus_halo.with_alpha(120));
            }
            canvas.outline(vol_rect, 16.0, 2.0, ctx.palette.focus_halo);
        }

        let ix = vol_rect[0] + pad;
        let iw = vol_rect[2] - pad * 2.0;
        let fg = best_ink(card_bg, ctx.palette);
        let amber_ink = wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette);

        canvas.icon(
            [ix, vol_rect[1] + pad, 16.0, 16.0],
            15.0,
            icon::SPEAKER,
            amber_ink,
        );
        let lbl_box = [ix + 22.0, vol_rect[1] + pad, (iw - 84.0).max(20.0), 16.0];
        let val_box = [ix + iw - 56.0, vol_rect[1] + pad, 56.0, 16.0];
        let fit_lbl = canvas.fit_text_face(Face::Bold, 12.0, "Output Volume", lbl_box[2]);
        let val_str = format!("{vol_pct:.0}%");
        let _ = canvas.text_clipped_face(lbl_box, 12.0, Face::Bold, fg, TextAlign::Left, &fit_lbl);
        let _ = canvas.text_clipped_face(
            val_box,
            12.0,
            Face::MonoBold,
            amber_ink,
            TextAlign::Right,
            &val_str,
        );

        let slider_y = vol_rect[1] + pad + 22.0;
        let slider_h = (vol_rect[1] + vol_rect[3] - pad - slider_y).max(18.0);
        ui_kit::slider_bar(
            canvas,
            [ix, slider_y, iw, slider_h],
            (vol_pct / 100.0) as f32,
            ctx.theme.accent_hi,
            ctx.theme.amber,
            ctx.theme.trough,
            Color::WHITE,
            focused,
        );

        canvas.tag_element(
            "control:audio.volume",
            ElementRole::Slider,
            &format!("Output Volume: {val_str}"),
            vol_rect,
            focused,
            true,
            Some(fg),
            Some(card_bg),
        );
        y += vol_h + ROW_GAP;
    }

    // 3. Remaining Audio & Media CONTROL_CATALOG rows.
    let mut controls: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Audio),
        "",
        ctx.state.snapshot.transport,
        ctx.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| {
        !matches!(
            spec.id,
            "audio.stream_toggle" | "audio.microphone_toggle" | "audio.volume"
        )
    })
    .collect();

    controls.extend(
        filter_controls(
            Some(ControlCategory::Media),
            "",
            ctx.state.snapshot.transport,
            ctx.state.snapshot.capabilities,
            false,
        )
        .into_iter()
        .filter(|spec| spec.id != "media.webcam_toggle"),
    );

    draw_control_grid(
        canvas,
        ctx,
        parent_bg,
        [rect[0], y, rect[2], (bottom - y).max(0.0)],
        &controls,
    );
}

/// Draws Tab 3 (`Tools`): Workspace modals, Recording Studio + Session Actions (Hub / Disconnect),
/// policy-gated Live Shell Switcher, and Viewer Collaboration Grants roster.
fn draw_tab_tools(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let compact_h = rect[3] < 240.0;
    let ctl_h = ctx.control_h();

    // 1. Workspace Modals row (`modal:files`, `modal:apps`, `modal:presets`, `modal:pair`, `modal:pelorus`).
    let modals: [(&str, &str, String); 5] = [
        (
            "modal:files",
            icon::FOLDER,
            ctx.translator.tl("sections.files.title"),
        ),
        (
            "modal:apps",
            icon::GRID,
            ctx.translator.tl("sections.apps.title"),
        ),
        (
            "modal:presets",
            icon::SPARKLE,
            ctx.translator.tl("presets.title"),
        ),
        ("modal:pair", icon::QR, "Pair".to_owned()),
        (
            "modal:pelorus",
            icon::TERMINAL,
            ctx.translator.tl("pelorus.title"),
        ),
    ];
    let modal_cols = if rect[2] >= 460.0 { 5 } else { 3 };
    let modal_rows = modals.len().div_ceil(modal_cols);
    for r in 0..modal_rows {
        if y + ctl_h > bottom + 0.5 {
            break;
        }
        let start = r * modal_cols;
        let end = (start + modal_cols).min(modals.len());
        let slice = &modals[start..end];
        let item_w =
            ((rect[2] - GAP * ((slice.len() - 1) as f32)) / (slice.len() as f32)).max(MIN_TOUCH_PX);
        for (idx, (id, glyph, label)) in slice.iter().enumerate() {
            let x = rect[0] + (idx as f32) * (item_w + GAP);
            draw_ceramic_button(
                canvas,
                ctx,
                parent_bg,
                CeramicBtn {
                    id,
                    role: ElementRole::Button,
                    icon: Some(glyph),
                    label,
                    rect: [x, y, item_w, ctl_h],
                    active: false,
                    gradient_active: false,
                    danger: false,
                    focused: ctx.focused_id == Some(*id),
                },
            );
        }
        y += ctl_h + ROW_GAP;
    }

    // 2. Recording Studio + Session Actions row (capability-gated Hub + Disconnect).
    if y + ctl_h <= bottom + 0.5 {
        let mut actions: Vec<(&str, &str, String, bool, bool)> = Vec::new();
        if ctx.state.snapshot.capabilities.supports_recording {
            let rec_lbl = if ctx.state.recording.active {
                let m = ctx.state.recording.elapsed_secs / 60;
                let s = ctx.state.recording.elapsed_secs % 60;
                format!("Recording {m:02}:{s:02}")
            } else {
                "Recording Studio".to_owned()
            };
            actions.push((
                "control:collab.recording",
                icon::RECORD,
                rec_lbl,
                ctx.state.recording.active,
                ctx.state.recording.active,
            ));
        }
        if ctx.state.snapshot.capabilities.supports_sealskin_hub {
            actions.push((
                "hub:open",
                icon::LAYERS,
                "Session Hub".to_owned(),
                false,
                false,
            ));
        }
        actions.push((
            "disconnect",
            icon::POWER,
            ctx.translator.tl("hub.disconnect"),
            false,
            true,
        ));

        let item_w = ((rect[2] - GAP * ((actions.len() - 1) as f32)) / (actions.len() as f32))
            .max(MIN_TOUCH_PX);
        for (idx, (id, glyph, label, active, danger)) in actions.iter().enumerate() {
            let x = rect[0] + (idx as f32) * (item_w + GAP);
            draw_ceramic_button(
                canvas,
                ctx,
                parent_bg,
                CeramicBtn {
                    id,
                    role: if *id == "control:collab.recording" {
                        ElementRole::Toggle
                    } else {
                        ElementRole::Button
                    },
                    icon: Some(glyph),
                    label,
                    rect: [x, y, item_w, ctl_h],
                    active: *active,
                    gradient_active: false,
                    danger: *danger,
                    focused: ctx.focused_id == Some(*id),
                },
            );
        }
        y += ctl_h + ROW_GAP;
    }

    // 3. Policy-Gated Live Shell Switcher (ONLY when state.shell_policy.can_switch()).
    if ctx.state.shell_policy.can_switch() {
        let pad = if compact_h { 6.0 } else { 10.0 };
        let show_kicker = !compact_h && (y + pad * 2.0 + 22.0 + ctl_h <= bottom + 0.5);
        let shell_card_h = if show_kicker {
            pad * 2.0 + 20.0 + ctl_h
        } else {
            ctl_h
        };
        if y + shell_card_h <= bottom + 0.5 {
            let policy = ctx.state.shell_policy.normalized();
            let (sx, sy, sw, card_bg) = if show_kicker {
                let card_rect = [rect[0], y, rect[2], shell_card_h];
                let bg = draw_ceramic_card(canvas, ctx, parent_bg, card_rect, 14.0);
                let active_name = shell_display_name(ctx.state.active_shell, ctx.translator);
                ui_kit::section_kicker(
                    canvas,
                    [
                        card_rect[0] + pad,
                        card_rect[1] + pad,
                        card_rect[2] - pad * 2.0,
                        15.0,
                    ],
                    "LIVE SHELL SWITCHER",
                    Some((
                        &active_name,
                        wcag_accent_ink(ctx.theme.amber, bg, ctx.palette),
                    )),
                    secondary_ink(bg, ctx.palette),
                );
                (
                    card_rect[0] + pad,
                    card_rect[1] + pad + 20.0,
                    card_rect[2] - pad * 2.0,
                    bg,
                )
            } else {
                (rect[0], y, rect[2], parent_bg)
            };

            let count = policy.allowed.len().max(1);
            let item_w = ((sw - GAP * ((count - 1) as f32)) / (count as f32)).max(MIN_TOUCH_PX);
            for (idx, &shell) in policy.allowed.iter().enumerate() {
                let x = sx + (idx as f32) * (item_w + GAP);
                if x + item_w > sx + sw + 0.5 {
                    break;
                }
                let id = shell_button_id(shell);
                let label = shell_display_name(shell, ctx.translator);
                let active = ctx.state.active_shell == shell;
                draw_ceramic_button(
                    canvas,
                    ctx,
                    card_bg,
                    CeramicBtn {
                        id,
                        role: ElementRole::Chip,
                        icon: if item_w >= 86.0 {
                            Some(icon::PALETTE)
                        } else {
                            None
                        },
                        label: &label,
                        rect: [x, sy, item_w, ctl_h],
                        active,
                        gradient_active: active,
                        danger: false,
                        focused: ctx.focused_id == Some(id),
                    },
                );
            }
            y += shell_card_h + ROW_GAP;
        }
    }

    // 4. Viewer Collaboration Grants Roster (`grant_input:*`, `grant_pad:*` with toggle switches).
    if !ctx.state.viewer_grants.is_empty() && y + ctl_h <= bottom + 0.5 {
        let show_kicker = y + 18.0 + ctl_h <= bottom + 0.5;
        if show_kicker {
            let count_tag = format!("{} connected", ctx.state.viewer_grants.len());
            ui_kit::section_kicker(
                canvas,
                [rect[0], y, rect[2], 15.0],
                "VIEWER GRANTS",
                Some((
                    &count_tag,
                    wcag_accent_ink(ctx.theme.jade, parent_bg, ctx.palette),
                )),
                secondary_ink(parent_bg, ctx.palette),
            );
            y += 18.0;
        }

        for entry in &ctx.state.viewer_grants {
            if y + ctl_h > bottom + 0.5 {
                break;
            }
            let btn_w = if rect[2] < 420.0 { 96.0 } else { 118.0 };
            let label_w = (rect[2] - btn_w * 2.0 - GAP * 2.0).max(60.0);
            let row_rect = [rect[0], y, label_w, ctl_h];
            let row_bg = ctx.theme.card_top.blend_over(parent_bg);
            let fg = best_ink(row_bg, ctx.palette);

            canvas.rounded_rect(row_rect, 12.0, ctx.theme.card_top);
            canvas.outline(row_rect, 12.0, 1.0, ctx.palette.border_subtle);
            canvas.icon(
                [
                    row_rect[0] + 10.0,
                    row_rect[1] + (ctl_h - 16.0) * 0.5,
                    16.0,
                    16.0,
                ],
                15.0,
                icon::USERS,
                wcag_accent_ink(ctx.theme.sky, row_bg, ctx.palette),
            );
            let tbox = [
                row_rect[0] + 32.0,
                row_rect[1] + 8.0,
                (row_rect[2] - 40.0).max(16.0),
                ctl_h - 16.0,
            ];
            let fit_lbl = canvas.fit_text_face(Face::Bold, 11.5, &entry.label, tbox[2]);
            let _ = canvas.text_clipped_face(tbox, 11.5, Face::Bold, fg, TextAlign::Left, &fit_lbl);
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
            draw_compact_toggle_chip(
                canvas,
                ctx,
                parent_bg,
                &input_id,
                "Input",
                entry.has_input,
                [input_x, y, btn_w, ctl_h],
                ctx.focused_id == Some(input_id.as_str()),
            );

            let pad_id = format!("grant_pad:{}", entry.client_id);
            let pad_x = input_x + btn_w + GAP;
            draw_compact_toggle_chip(
                canvas,
                ctx,
                parent_bg,
                &pad_id,
                "Pad",
                entry.has_pad,
                [pad_x, y, btn_w, ctl_h],
                ctx.focused_id == Some(pad_id.as_str()),
            );

            y += ctl_h + ROW_GAP;
        }
    }
}

/// Draws Tab 4 (`Stats`): live `canvas.area_sparkline` FPS graph, `ui_kit::gamepad_visualizer`
/// diagnostic preview, and dynamic 12 WebSockets / 16 WebRTC telemetry metric cards.
fn draw_tab_stats(canvas: &mut Canvas, ctx: &DrawCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let compact_h = rect[3] < 240.0;
    let wide = rect[2] >= 580.0;

    // 1. Top visual band: Live FPS area sparkline + Gamepad Visualizer preview.
    let chart_h = if compact_h { 74.0 } else { 116.0 };
    if y + chart_h <= bottom + 0.5 {
        let spark_w = if wide { rect[2] * 0.65 } else { rect[2] };
        let chart_rect = [rect[0], y, spark_w, chart_h];
        let card_bg = draw_ceramic_card(canvas, ctx, parent_bg, chart_rect, 16.0);
        let fg = best_ink(card_bg, ctx.palette);
        let amber_ink = wcag_accent_ink(ctx.theme.amber, card_bg, ctx.palette);

        let fps = ctx
            .state
            .telemetry
            .latest()
            .map_or(ctx.state.snapshot.telemetry.fps, |s| s.fps);
        let rtt = ctx
            .state
            .telemetry
            .latest()
            .map_or(ctx.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
        let proto = match ctx.state.snapshot.transport {
            TransportKind::WebSockets => "WS",
            TransportKind::WebRtc => "WebRTC",
        };
        let readout = format!("{fps:.0} FPS | {rtt:.1} ms | {proto}");

        let pad = 10.0;
        canvas.icon(
            [chart_rect[0] + pad, chart_rect[1] + pad, 16.0, 16.0],
            15.0,
            icon::ACTIVITY,
            wcag_accent_ink(ctx.theme.accent_hi, card_bg, ctx.palette),
        );
        let head_w = (chart_rect[2] - pad * 2.0 - 22.0).max(20.0);
        let hbox = [
            chart_rect[0] + pad + 22.0,
            chart_rect[1] + pad,
            head_w,
            16.0,
        ];
        let fit_head = canvas.fit_text_face(Face::MonoBold, 11.5, &readout, hbox[2]);
        let _ = canvas.text_clipped_face(
            hbox,
            11.5,
            Face::MonoBold,
            amber_ink,
            TextAlign::Left,
            &fit_head,
        );

        let spark_top = chart_rect[1] + pad + 22.0;
        let show_waterfall = !compact_h && chart_h >= 104.0;
        let waterfall_reserve = if show_waterfall { 16.0 } else { 0.0 };
        let spark_rect = [
            chart_rect[0] + pad,
            spark_top,
            (chart_rect[2] - pad * 2.0).max(16.0),
            (chart_rect[1] + chart_rect[3] - pad - waterfall_reserve - spark_top).max(18.0),
        ];
        let series = ctx.state.telemetry.fps_series();
        let fill_top = ctx.theme.accent_hi.with_alpha(96);
        if !series.is_empty() {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(30.0);
            canvas.area_sparkline(spark_rect, &series, max_fps, ctx.theme.accent_hi, fill_top);
        } else {
            let fallback = [ctx.state.snapshot.telemetry.fps.max(1.0)];
            canvas.area_sparkline(spark_rect, &fallback, 60.0, ctx.theme.accent_hi, fill_top);
        }

        if show_waterfall {
            let stages = ctx.state.telemetry.pipeline_waterfall();
            let segs = [
                (stages[0].duration_ms, ctx.theme.sky),
                (stages[1].duration_ms, ctx.theme.accent_hi),
                (stages[2].duration_ms, ctx.theme.amber),
                (stages[3].duration_ms, ctx.theme.jade),
                (stages[4].duration_ms, ctx.palette.text_secondary),
            ];
            let wf_y = chart_rect[1] + chart_rect[3] - pad - 8.0;
            ui_kit::stacked_waterfall_bar(
                canvas,
                [
                    chart_rect[0] + pad,
                    wf_y,
                    (chart_rect[2] - pad * 2.0).max(16.0),
                    8.0,
                ],
                &segs,
                4.0,
            );
        }

        canvas.tag_element(
            "stats_sparkline",
            ElementRole::Chart,
            &readout,
            chart_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );

        // Right-side Gamepad Visualizer card on wide viewports.
        if wide {
            let gp_x = rect[0] + spark_w + ROW_GAP;
            let gp_w = (rect[2] - spark_w - ROW_GAP).max(80.0);
            let gp_rect = [gp_x, y, gp_w, chart_h];
            let gp_bg = draw_ceramic_card(canvas, ctx, parent_bg, gp_rect, 16.0);
            let pad_tag = touch_gamepad_short(ctx.state.touch_gamepad);
            ui_kit::section_kicker(
                canvas,
                [gp_x + 10.0, y + 8.0, gp_w - 20.0, 15.0],
                "GAMEPAD",
                Some((pad_tag, wcag_accent_ink(ctx.theme.jade, gp_bg, ctx.palette))),
                secondary_ink(gp_bg, ctx.palette),
            );
            let vis_rect = [
                gp_x + 10.0,
                y + 24.0,
                (gp_w - 20.0).max(40.0),
                (chart_h - 30.0).max(24.0),
            ];
            let mask: u16 = if ctx.state.touch_gamepad != TouchGamepadProfile::Off {
                0b0001_0001_0001
            } else {
                0
            };
            ui_kit::gamepad_visualizer(canvas, vis_rect, ctx.palette, mask);
            canvas.tag_element(
                "stats_gamepad_visualizer",
                ElementRole::Chart,
                &format!("Gamepad Preview ({pad_tag})"),
                gp_rect,
                false,
                false,
                Some(best_ink(gp_bg, ctx.palette)),
                Some(gp_bg),
            );
        }

        y += chart_h + ROW_GAP;
    }

    // Compact portrait Gamepad Visualizer strip when vertical space allows on narrow viewports.
    if !wide && !compact_h && y + 84.0 + 110.0 <= bottom {
        let gp_rect = [rect[0], y, rect[2], 84.0];
        let gp_bg = draw_ceramic_card(canvas, ctx, parent_bg, gp_rect, 16.0);
        let pad_tag = touch_gamepad_short(ctx.state.touch_gamepad);
        ui_kit::section_kicker(
            canvas,
            [rect[0] + 10.0, y + 8.0, rect[2] - 20.0, 14.0],
            "GAMEPAD MONITOR",
            Some((pad_tag, wcag_accent_ink(ctx.theme.jade, gp_bg, ctx.palette))),
            secondary_ink(gp_bg, ctx.palette),
        );
        ui_kit::gamepad_visualizer(
            canvas,
            [rect[0] + 12.0, y + 22.0, rect[2] - 24.0, 56.0],
            ctx.palette,
            0,
        );
        y += 84.0 + ROW_GAP;
    }

    // 2. Dynamic transport telemetry grid (12 WebSockets / 16 WebRTC tiles).
    let tiles = ctx
        .state
        .telemetry
        .tiles_for_transport(ctx.state.snapshot.transport);
    let cols: usize = if rect[2] >= 600.0 {
        4
    } else if rect[2] >= 400.0 {
        3
    } else {
        2
    };
    let tile_h = if compact_h { 40.0 } else { 48.0 };
    let tile_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ty = y + (row as f32) * (tile_h + GAP);
        if ty + tile_h > bottom + 0.5 {
            break;
        }
        let tx = rect[0] + (col as f32) * (tile_w + GAP);
        let tile_rect = [tx, ty, tile_w, tile_h];
        let tile_bg = ctx.theme.card_top.blend_over(parent_bg);
        let fg = best_ink(tile_bg, ctx.palette);
        let val_fg = if tile.warn {
            wcag_accent_ink(ctx.theme.amber, tile_bg, ctx.palette)
        } else {
            fg
        };

        canvas.rounded_rect(tile_rect, 11.0, ctx.theme.card_top);
        canvas.outline(
            tile_rect,
            11.0,
            1.0,
            if tile.warn {
                ctx.theme.amber
            } else {
                ctx.palette.border_subtle
            },
        );

        let lbl = ctx.translator.tl(tile.label_key);
        let val = if tile.unit.is_empty() {
            tile.value.clone()
        } else {
            format!("{} {}", tile.value, tile.unit)
        };
        let top_box = [tx + 9.0, ty + 5.0, (tile_w - 18.0).max(12.0), 14.0];
        let bot_box = [
            tx + 9.0,
            ty + tile_h - 20.0,
            (tile_w - 18.0).max(12.0),
            16.0,
        ];
        let fit_lbl = canvas.fit_text_face(Face::Regular, 9.5, &lbl, top_box[2]);
        let fit_val = canvas.fit_text_face(Face::MonoBold, 12.0, &val, bot_box[2]);

        let _ = canvas.text_clipped_face(
            top_box,
            9.5,
            Face::Regular,
            secondary_ink(tile_bg, ctx.palette),
            TextAlign::Left,
            &fit_lbl,
        );
        let _ = canvas.text_clipped_face(
            bot_box,
            12.0,
            Face::MonoBold,
            val_fg,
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
            Some(val_fg),
            Some(tile_bg),
        );
    }
}

/// Renders a clean 1- or 2-column grid of `CONTROL_CATALOG` rows using real `ui_kit::toggle_switch`
/// widgets for boolean toggles and ceramic value badges for sliders, selects, and actions.
fn draw_control_grid(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    specs: &[&'static ControlSpec],
) {
    let row_h = ctx.control_h();
    if rect[3] < row_h || specs.is_empty() {
        return;
    }
    let cols: usize = if rect[2] >= 540.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);
    let bottom = rect[1] + rect[3];
    let cond = conditional_ctx(ctx.state);

    for (idx, spec) in specs.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let y = rect[1] + (row as f32) * (row_h + ROW_GAP);
        if y + row_h > bottom + 0.5 {
            break;
        }
        let x = rect[0] + (col as f32) * (col_w + GAP);
        let item_rect = [x, y, col_w, row_h];
        let id = format!("control:{}", spec.id);
        let focused = ctx.focused_id == Some(id.as_str());

        let (val_text, active, locked) = control_value_summary(ctx.state, &cond, spec);
        let role = control_role(spec.widget);
        let interactive = !locked && !matches!(spec.widget, ControlWidgetKind::Readout);
        let base_fill = if active && matches!(spec.widget, ControlWidgetKind::Toggle) {
            ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
        } else {
            ctx.theme.card_top
        };
        let bg_solid = base_fill.blend_over(parent_bg);
        let fg = best_ink(bg_solid, ctx.palette);

        if canvas.is_gpu() && focused {
            canvas.focus_glow(item_rect, 12.0, 7.0, ctx.palette.focus_halo.with_alpha(120));
        }
        canvas.rounded_rect(item_rect, 12.0, base_fill);
        let border = if focused {
            ctx.palette.focus_halo
        } else if active {
            ctx.palette.accent.with_alpha(140)
        } else {
            ctx.palette.border_subtle
        };
        canvas.outline(item_rect, 12.0, if focused { 2.0 } else { 1.0 }, border);

        let raw_lbl = clean_control_label(ctx.translator.tl(spec.label_key));
        let is_toggle = matches!(spec.widget, ControlWidgetKind::Toggle) && !locked;
        let right_alloc = if is_toggle {
            46.0
        } else {
            80.0_f32.min(col_w * 0.36)
        };

        let lbl_box = [
            x + 12.0,
            y + 8.0,
            (col_w - right_alloc - 24.0).max(20.0),
            row_h - 16.0,
        ];
        let fit_lbl = canvas.fit_text_face(Face::Regular, 12.0, &raw_lbl, lbl_box[2]);
        let _ =
            canvas.text_clipped_face(lbl_box, 12.0, Face::Regular, fg, TextAlign::Left, &fit_lbl);

        if is_toggle {
            let sw_w = 38.0;
            let sw_h = 20.0;
            let sw_rect = [
                x + col_w - sw_w - 12.0,
                y + (row_h - sw_h) * 0.5,
                sw_w,
                sw_h,
            ];
            ui_kit::toggle_switch(
                canvas,
                sw_rect,
                active,
                ctx.theme.accent_hi,
                ctx.theme.amber,
                ctx.theme.trough,
                focused && canvas.is_gpu(),
            );
        } else {
            let pill_h = 22.0;
            let pill_rect = [
                x + col_w - right_alloc - 10.0,
                y + (row_h - pill_h) * 0.5,
                right_alloc,
                pill_h,
            ];
            let (p_bg, p_fg) = if locked {
                let bg = ctx.palette.surface_3.blend_over(bg_solid);
                (bg, secondary_ink(bg, ctx.palette))
            } else if matches!(spec.widget, ControlWidgetKind::Slider { .. }) {
                let bg = ctx.theme.amber_soft.blend_over(bg_solid);
                (bg, wcag_accent_ink(ctx.theme.amber, bg, ctx.palette))
            } else {
                let bg = ctx.palette.surface_3.blend_over(bg_solid);
                (bg, best_ink(bg, ctx.palette))
            };
            ui_kit::badge_pill(
                canvas,
                pill_rect,
                &val_text,
                p_fg,
                p_bg,
                ctx.palette.border_subtle,
            );
        }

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

/// Draws a ceramic container card with subtle vertical gradient, 1px top specular hairline, and
/// crisp border, returning its opaque blended interior color.
fn draw_ceramic_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    radius: f32,
) -> Color {
    canvas.grad_v(rect, radius, ctx.theme.card_top, ctx.theme.card_bot);
    if ctx.theme.specular_alpha > 0 {
        let inset = radius.clamp(2.0, rect[2] * 0.25);
        let lw = (rect[2] - inset * 2.0).max(0.0);
        if lw > 1.0 {
            canvas.hairline_h(
                rect[0] + inset,
                rect[1] + 1.0,
                lw,
                Color::rgba(255, 255, 255, ctx.theme.specular_alpha / 2),
            );
        }
    }
    canvas.outline(rect, radius, 1.0, ctx.palette.border_subtle);
    ctx.theme
        .card_top
        .lerp(ctx.theme.card_bot, 0.5)
        .blend_over(parent_bg)
}

/// Parameters for a header-bar icon/label pill button.
struct HeaderPill<'a> {
    id: &'a str,
    icon: &'a str,
    label: &'a str,
    accessible: &'a str,
    rect: [f32; 4],
    focused: bool,
}

/// Draws a compact rounded pill button in the TACTILE header bar.
fn draw_header_pill(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    pill: HeaderPill<'_>,
) {
    let radius = 12.0;
    let fill = ctx.theme.card_top;
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if canvas.is_gpu() && pill.focused {
        canvas.focus_glow(
            pill.rect,
            radius,
            7.0,
            ctx.palette.focus_halo.with_alpha(120),
        );
    }
    canvas.rounded_rect(pill.rect, radius, fill);
    canvas.outline(
        pill.rect,
        radius,
        if pill.focused { 2.0 } else { 1.0 },
        if pill.focused {
            ctx.palette.focus_halo
        } else {
            ctx.palette.border_subtle
        },
    );

    if pill.label.is_empty() {
        canvas.icon(pill.rect, 17.0, pill.icon, fg);
    } else {
        let icon_box = [
            pill.rect[0] + 10.0,
            pill.rect[1] + (pill.rect[3] - 18.0) * 0.5,
            16.0,
            18.0,
        ];
        canvas.icon(icon_box, 15.0, pill.icon, fg);
        let tx = icon_box[0] + icon_box[2] + 5.0;
        let tbox = [
            tx,
            pill.rect[1] + 6.0,
            (pill.rect[0] + pill.rect[2] - tx - 8.0).max(12.0),
            pill.rect[3] - 12.0,
        ];
        let fit = canvas.fit_text_face(Face::Bold, 11.5, pill.label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, 11.5, Face::Bold, fg, TextAlign::Left, &fit);
    }

    canvas.tag_element(
        pill.id,
        ElementRole::Button,
        pill.accessible,
        pill.rect,
        pill.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a compact horizontal toggle chip containing a label and a real [`ui_kit::toggle_switch`].
#[expect(
    clippy::too_many_arguments,
    reason = "compact toggle chip helper binds id, label, boolean state, rect, and focus in one pass"
)]
fn draw_compact_toggle_chip(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    id: &str,
    label: &str,
    on: bool,
    rect: [f32; 4],
    focused: bool,
) {
    let radius = 12.0;
    let fill = if on {
        ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
    } else {
        ctx.palette.surface_2
    };
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, radius, 7.0, ctx.palette.focus_halo.with_alpha(120));
    }
    canvas.rounded_rect(rect, radius, fill);
    let border = if focused {
        ctx.palette.focus_halo
    } else if on {
        ctx.palette.accent
    } else {
        ctx.palette.border_subtle
    };
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

    let sw_w = if rect[2] < 104.0 { 30.0 } else { 34.0 };
    let sw_h = 18.0;
    let sw_rect = [
        rect[0] + rect[2] - sw_w - 8.0,
        rect[1] + (rect[3] - sw_h) * 0.5,
        sw_w,
        sw_h,
    ];
    let tbox = [
        rect[0] + 9.0,
        rect[1] + 8.0,
        (sw_rect[0] - rect[0] - 13.0).max(16.0),
        rect[3] - 16.0,
    ];
    let font_sz = if rect[2] < 104.0 { 10.5 } else { 11.5 };
    let fit = canvas.fit_text_face(Face::Bold, font_sz, label, tbox[2]);
    let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Left, &fit);

    ui_kit::toggle_switch(
        canvas,
        sw_rect,
        on,
        ctx.theme.accent_hi,
        ctx.theme.amber,
        ctx.theme.trough,
        focused && canvas.is_gpu(),
    );

    canvas.tag_element(
        id,
        ElementRole::Toggle,
        &format!("{label}: {}", if on { "ON" } else { "OFF" }),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a media pipeline toggle card (Audio / Microphone / Webcam) with Phosphor icon and
/// [`ui_kit::toggle_switch`].
#[expect(
    clippy::too_many_arguments,
    reason = "pipeline card renders icon, label, active switch, and semantic tag together"
)]
fn draw_pipeline_card(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    id: &str,
    glyph: &str,
    label: &str,
    active: bool,
    rect: [f32; 4],
    focused: bool,
) {
    let radius = 12.0;
    let fill = if active {
        ctx.theme.jade_soft.blend_over(ctx.theme.card_top)
    } else {
        ctx.palette.surface_2
    };
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, ctx.palette);

    if canvas.is_gpu() && (focused || active) {
        let glow = if focused {
            ctx.palette.focus_halo.with_alpha(120)
        } else {
            ctx.theme.jade.with_alpha(70)
        };
        canvas.focus_glow(rect, radius, 6.0, glow);
    }
    canvas.rounded_rect(rect, radius, fill);
    canvas.outline(
        rect,
        radius,
        if focused { 2.0 } else { 1.0 },
        if focused {
            ctx.palette.focus_halo
        } else if active {
            ctx.theme.jade
        } else {
            ctx.palette.border_subtle
        },
    );

    let show_switch = rect[2] >= 132.0;
    let icon_col = if active {
        wcag_accent_ink(ctx.theme.jade, bg_solid, ctx.palette)
    } else {
        secondary_ink(bg_solid, ctx.palette)
    };
    let icon_box = [rect[0] + 10.0, rect[1] + (rect[3] - 18.0) * 0.5, 18.0, 18.0];
    canvas.icon(icon_box, 16.0, glyph, icon_col);

    let sw_reserve = if show_switch { 44.0 } else { 8.0 };
    let tx = icon_box[0] + icon_box[2] + 6.0;
    let tbox = [
        tx,
        rect[1] + 8.0,
        (rect[0] + rect[2] - tx - sw_reserve).max(16.0),
        rect[3] - 16.0,
    ];
    let fit = canvas.fit_text_face(Face::Bold, 11.5, label, tbox[2]);
    let _ = canvas.text_clipped_face(tbox, 11.5, Face::Bold, fg, TextAlign::Left, &fit);

    if show_switch {
        let sw_rect = [
            rect[0] + rect[2] - 40.0,
            rect[1] + (rect[3] - 18.0) * 0.5,
            32.0,
            18.0,
        ];
        ui_kit::toggle_switch(
            canvas,
            sw_rect,
            active,
            ctx.theme.jade,
            ctx.theme.sky,
            ctx.theme.trough,
            focused && canvas.is_gpu(),
        );
    }

    canvas.tag_element(
        id,
        ElementRole::Toggle,
        &format!("{label}: {}", if active { "ON" } else { "OFF" }),
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Parameters describing one interactive TACTILE ceramic button or chip.
struct CeramicBtn<'a> {
    id: &'a str,
    role: ElementRole,
    icon: Option<&'a str>,
    label: &'a str,
    rect: [f32; 4],
    active: bool,
    gradient_active: bool,
    danger: bool,
    focused: bool,
}

/// Draws a single TACTILE ceramic button/chip with optional Phosphor icon, gradient active state,
/// WCAG-verified contrast, and GPU focus halo.
fn draw_ceramic_button(
    canvas: &mut Canvas,
    ctx: &DrawCtx<'_>,
    parent_bg: Color,
    btn: CeramicBtn<'_>,
) {
    let radius = 12.0;
    let (bg_solid, fg) = if btn.gradient_active && !btn.danger {
        let mid = ctx.theme.accent_hi.lerp(ctx.theme.accent_lo, 0.5);
        if canvas.is_gpu() {
            canvas.focus_glow(
                btn.rect,
                radius,
                9.0,
                if btn.focused {
                    ctx.palette.focus_halo.with_alpha(140)
                } else {
                    ctx.theme.accent_hi.with_alpha(96)
                },
            );
        }
        canvas.grad_h(btn.rect, radius, ctx.theme.accent_hi, ctx.theme.accent_lo);
        if btn.focused {
            canvas.outline(btn.rect, radius, 2.0, Color::WHITE);
        }
        (mid, contrast_on_accent(mid))
    } else {
        let fill = if btn.danger {
            ctx.theme.crimson_soft.blend_over(ctx.theme.card_top)
        } else if btn.active {
            ctx.palette.accent_soft.blend_over(ctx.theme.card_top)
        } else {
            ctx.theme.card_top
        };
        let solid = fill.blend_over(parent_bg);
        if canvas.is_gpu() && btn.focused {
            canvas.focus_glow(
                btn.rect,
                radius,
                7.0,
                ctx.palette.focus_halo.with_alpha(120),
            );
        }
        canvas.rounded_rect(btn.rect, radius, fill);
        let border = if btn.focused {
            ctx.palette.focus_halo
        } else if btn.danger {
            ctx.theme.crimson
        } else if btn.active {
            ctx.palette.accent
        } else {
            ctx.palette.border_subtle
        };
        canvas.outline(
            btn.rect,
            radius,
            if btn.focused { 2.0 } else { 1.0 },
            border,
        );
        let ink = if btn.danger {
            wcag_accent_ink(ctx.theme.crimson, solid, ctx.palette)
        } else {
            best_ink(solid, ctx.palette)
        };
        (solid, ink)
    };

    let font_sz = if btn.rect[2] < 80.0 { 10.5 } else { 11.5 };
    if let Some(glyph) = btn.icon
        && btn.rect[2] >= 64.0
    {
        let icon_w = 16.0;
        let gap = 5.0;
        let fit = canvas.fit_text_face(
            Face::Bold,
            font_sz,
            btn.label,
            (btn.rect[2] - 16.0 - icon_w - gap).max(8.0),
        );
        let text_w = canvas.measure_text_face(Face::Bold, font_sz, &fit).0;
        let total_w = icon_w + gap + text_w;
        let start_x = btn.rect[0] + ((btn.rect[2] - total_w) * 0.5).max(8.0);
        canvas.icon(
            [
                start_x,
                btn.rect[1] + (btn.rect[3] - 18.0) * 0.5,
                icon_w,
                18.0,
            ],
            15.0,
            glyph,
            fg,
        );
        let tbox = [
            start_x + icon_w + gap,
            btn.rect[1] + 6.0,
            (btn.rect[0] + btn.rect[2] - (start_x + icon_w + gap) - 6.0).max(8.0),
            btn.rect[3] - 12.0,
        ];
        let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Left, &fit);
    } else {
        let tbox = [
            btn.rect[0] + 6.0,
            btn.rect[1] + 6.0,
            (btn.rect[2] - 12.0).max(8.0),
            btn.rect[3] - 12.0,
        ];
        let fit = canvas.fit_text_face(Face::Bold, font_sz, btn.label, tbox[2]);
        let _ = canvas.text_clipped_face(tbox, font_sz, Face::Bold, fg, TextAlign::Center, &fit);
    }

    canvas.tag_element(
        btn.id,
        btn.role,
        btn.label,
        btn.rect,
        btn.focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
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

/// Returns a crisp header badge label for `pct` translucency.
fn translucency_badge(pct: u8) -> String {
    match translucency_tier(pct) {
        Translucency::Opaque => "Solid 0".to_owned(),
        Translucency::Subtle => "Glass 1".to_owned(),
        Translucency::Balanced => "Glass 2".to_owned(),
        Translucency::Airy => "Airy 3".to_owned(),
    }
}

/// Returns a short display label for a [`TouchGamepadProfile`].
fn touch_gamepad_short(profile: TouchGamepadProfile) -> &'static str {
    match profile {
        TouchGamepadProfile::Off => "Off",
        TouchGamepadProfile::EightBit => "8-Bit",
        TouchGamepadProfile::SixteenBit => "16-Bit",
        TouchGamepadProfile::Modern => "Modern",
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

/// Picks a concise tab label that uses English short names or localized `Translator` lookups.
fn terse_tab_label(translator: &Translator, en_short: &str, key: &str) -> String {
    if translator.locale() == Locale::En {
        en_short.to_owned()
    } else {
        translator.tl(key)
    }
}

/// Builds a concise label for the idle Gesture Pill.
fn idle_pill_label(state: &UiState) -> String {
    if state.recording.active {
        let m = state.recording.elapsed_secs / 60;
        let s = state.recording.elapsed_secs % 60;
        return format!("REC {m:02}:{s:02}");
    }
    match state.snapshot.status {
        ConnectionStatus::Connected | ConnectionStatus::Disconnected => "TACTILE".to_owned(),
        ConnectionStatus::Connecting => "SYNCING".to_owned(),
        ConnectionStatus::Reconnecting => "RETRY".to_owned(),
        ConnectionStatus::Failed => "ERROR".to_owned(),
    }
}

/// Builds the live monospaced stream subtitle displayed under `SELKIES TACTILE` in the header.
fn header_stream_subtitle(state: &UiState) -> String {
    let cond = conditional_ctx(state);
    let enc = state
        .settings
        .resolve("encoder", &cond)
        .value
        .as_str()
        .unwrap_or("x264enc")
        .to_ascii_lowercase();
    let codec = if enc.contains("265") || enc.contains("hevc") {
        "H265"
    } else if enc.contains("av1") {
        "AV1"
    } else if enc.contains("vp9") {
        "VP9"
    } else if enc.contains("vp8") {
        "VP8"
    } else if enc.contains("jpeg") {
        "JPEG"
    } else {
        "H264"
    };
    let chroma = if setting_bool(state, &cond, "video_fullcolor", false) {
        "4:4:4"
    } else {
        "4:2:0"
    };
    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps)
        .max(1.0);
    let kbps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.video_bitrate_kbps, |s| {
            s.video_bitrate_kbps
        })
        .max(100);
    let mbps = (kbps as f32) / 1000.0;
    let w = state.snapshot.telemetry.width.max(1280);
    let h = state.snapshot.telemetry.height.max(720);
    format!("{codec} {chroma} | {fps:.0} fps | {mbps:.1} Mbps | {w}x{h}")
}

/// Formats a compact monospaced specification summary line for one [`QualityPreset`].
fn preset_spec_summary(preset: &QualityPreset, compact: bool) -> String {
    let mut parts = Vec::new();
    if preset.chroma_444 == Some(true) {
        parts.push("4:4:4".to_owned());
    } else if preset.ten_bit == Some(true) {
        parts.push("10-bit".to_owned());
    }
    if let Some(kbps) = preset.video_bitrate_kbps {
        if kbps >= 1_000 {
            parts.push(format!("{:.1}M", (kbps as f32) / 1_000.0));
        } else {
            parts.push(format!("{kbps}k"));
        }
    }
    if !compact && let Some(crf) = preset.crf {
        parts.push(format!("CRF {crf}"));
    }
    if let Some(fps) = preset.framerate {
        parts.push(format!("{fps} fps"));
    }
    if parts.is_empty() {
        preset.summary.clone()
    } else {
        parts.join(" | ")
    }
}

/// Maps connection status to a palette indicator color.
fn status_color(status: ConnectionStatus, palette: &ShellPalette) -> Color {
    match status {
        ConnectionStatus::Connected => palette.success,
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => palette.warning,
        ConnectionStatus::Failed => palette.danger,
        ConnectionStatus::Disconnected => palette.text_muted,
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
fn setting_f64(state: &UiState, ctx: &ConditionalContext, key: &str, default: f64) -> f64 {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_f64()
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

/// Summarizes a control's effective value, active toggle state, and lock status.
fn control_value_summary(
    state: &UiState,
    ctx: &ConditionalContext,
    spec: &ControlSpec,
) -> (String, bool, bool) {
    let resolved = spec.setting_key.map(|key| state.settings.resolve(key, ctx));
    let locked = resolved
        .as_ref()
        .is_some_and(|r| r.precedence == SettingPrecedence::Locked);
    let val = resolved.map(|r| r.value).unwrap_or(Value::Null);

    match spec.widget {
        ControlWidgetKind::Toggle => {
            let on = val.as_bool().unwrap_or(false);
            let txt = if locked {
                "LOCK"
            } else if on {
                "ON"
            } else {
                "OFF"
            };
            (txt.to_owned(), on, locked)
        }
        ControlWidgetKind::Slider { min, unit, .. } => {
            let num = val.as_f64().unwrap_or(min);
            let txt = if locked {
                "LOCK".to_owned()
            } else if unit.is_empty() {
                format!("{num:.0}")
            } else {
                format!("{num:.0}{unit}")
            };
            (txt, false, locked)
        }
        ControlWidgetKind::Select { options } => {
            let txt = if locked {
                "LOCK".to_owned()
            } else {
                val.as_str()
                    .or_else(|| options.first().copied())
                    .unwrap_or("auto")
                    .to_owned()
            };
            (txt, false, locked)
        }
        ControlWidgetKind::Action => ("Run".to_owned(), false, locked),
        ControlWidgetKind::TextInput => {
            let txt = val
                .as_str()
                .map(str::to_owned)
                .or_else(|| val.as_i64().map(|n| n.to_string()))
                .unwrap_or_else(|| "auto".to_owned());
            (txt, false, locked)
        }
        ControlWidgetKind::Readout => ("-".to_owned(), false, false),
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

/// Selects WCAG-compliant secondary ink (`>= 4.5`, falling back to [`best_ink`]) against `bg`.
fn secondary_ink(bg: Color, palette: &ShellPalette) -> Color {
    if palette.text_secondary.contrast_ratio(bg) >= 4.5 {
        return palette.text_secondary;
    }
    best_ink(bg, palette)
}

/// Ensures an accent ink meets WCAG AA (`>= 4.5`) against `bg`, falling back to [`best_ink`].
fn wcag_accent_ink(accent: Color, bg: Color, palette: &ShellPalette) -> Color {
    if accent.contrast_ratio(bg) >= 4.5 {
        accent
    } else {
        best_ink(bg, palette)
    }
}

/// Picks crisp white or deep obsidian ink against an accent gradient fill (`>= 4.5` contrast).
fn contrast_on_accent(bg: Color) -> Color {
    if Color::WHITE.contrast_ratio(bg) >= 4.5 {
        return Color::WHITE;
    }
    let obsidian = Color::hex(0x120d10);
    if Color::WHITE.contrast_ratio(bg) >= obsidian.contrast_ratio(bg) {
        Color::WHITE
    } else {
        obsidian
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::SelkiesUi;

    #[test]
    fn zero_lints_and_full_reachability_across_all_presets_themes_states_and_tabs() {
        for dark in [true, false] {
            for preset in ViewportPreset::ALL {
                let mut ui = SelkiesUi::demo_desktop();
                ui.state.active_shell = UiShellId::Tactile;
                ui.state.snapshot.active_shell = UiShellId::Tactile;
                ui.state.theme_dark = dark;
                ui.metrics = preset.metrics();

                // Idle state with Touch Gamepad off and on.
                ui.state.dashboard_open = false;
                for pad in [TouchGamepadProfile::Off, TouchGamepadProfile::Modern] {
                    ui.state.touch_gamepad = pad;
                    let tree = ui.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "tactile idle dark={dark} pad={pad:?} preset={preset:?} lints={lints:?}"
                    );
                    let nav = ui.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "tactile idle nav dark={dark} pad={pad:?} preset={preset:?}: {nav:?}"
                    );
                    assert!(nav.dead_ends.is_empty());
                }

                // Open state across all 5 tabs.
                ui.state.dashboard_open = true;
                ui.state.touch_gamepad = TouchGamepadProfile::Modern;
                for tab in 0..5 {
                    ui.state.active_tab = tab;
                    ui.focused_id = None;
                    let tree = ui.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "tactile tab={tab} dark={dark} preset={preset:?} lints={lints:?}"
                    );
                    let nav = ui.audit_nav();
                    assert!(
                        nav.total_interactive > 0,
                        "tab={tab} preset={preset:?} must expose interactive controls"
                    );
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "tactile nav unreachable tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                    assert!(
                        nav.dead_ends.is_empty(),
                        "tactile nav dead ends tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                    assert_eq!(
                        nav.direction_mismatches, 0,
                        "tactile nav mismatches tab={tab} dark={dark} preset={preset:?}: {nav:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn respects_shell_policy_and_platform_capability_gates() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.snapshot.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;

        // Web capabilities omit Seamless and Hub.
        ui.state.active_tab = 1;
        let display_tree = ui.inspect();
        assert!(display_tree.find_id("mode:seamless").is_none());

        ui.state.active_tab = 3;
        ui.state.shell_policy = ShellPolicy::locked(UiShellId::Tactile);
        let locked_tools = ui.inspect();
        assert!(locked_tools.find_id("hub:open").is_none());
        assert!(locked_tools.find_id("shell:tactile").is_none());
        assert!(locked_tools.find_id("shell:aura").is_none());

        // Desktop native with allow_all exposes Seamless, Hub, and Shell Switcher.
        ui.state.snapshot.capabilities = ClientCapabilities::desktop_native();
        ui.state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        let unlocked_tools = ui.inspect();
        assert!(unlocked_tools.find_id("hub:open").is_some());
        assert!(unlocked_tools.find_id("shell:tactile").is_some());
        assert!(unlocked_tools.find_id("shell:aura").is_some());

        ui.state.active_tab = 1;
        let desktop_display = ui.inspect();
        assert!(desktop_display.find_id("mode:seamless").is_some());
    }

    #[test]
    fn renders_cleanly_on_gpu_and_cpu_targets() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        ui.metrics = ViewportPreset::Desktop720p.metrics();

        let gpu_frame = ui.draw_gpu();
        assert!(!gpu_frame.is_empty());

        let cpu_surface = ui.draw_cpu();
        assert!(cpu_surface.pixels.iter().any(|&b| b != 0));
    }
}
