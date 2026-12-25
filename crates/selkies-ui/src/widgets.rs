/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared modal dialogs, toast notifications, palette helpers, and semantic action dispatchers.
//!
//! Every Selkies pure-Rust UI shell (`tactile`, `aura`, `vector01`, and `pulse`) and the native
//! Session Hub share the same semantic element identifiers (`"shell:*"`, `"preset:*"`,
//! `"stream:*"`, `"mode:*"`, `"modal:*"`, `"control:*"`, `"hub:*"`, and viewer grant toggles).
//! [`dispatch_action`] routes every identifier through one policy-enforcing state transition
//! function, while [`draw_modal`] and [`draw_toasts`] render safe-area-compliant overlays above
//! whichever shell or hub view is active.

use serde_json::{Value, json};

use crate::contract::{
    ConnectionStatus, DisplayMode, InputOwnership, SessionRole, StreamKind, TransportKind,
    UiCommand, UiShellId,
};
use crate::controls::{CONTROL_CATALOG, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::font::{self, Face};
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::{ConditionalContext, ServerSettingState};
use crate::state::{
    DropdownOption, DropdownState, HubTab, LaunchProgress, ModalKind, PerfOsdLevel,
    StatsOverlayMode, ToastLevel, TouchGamepadProfile, UiState, clamp_f32,
};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;

/// Standard Selkies framerate slider stops matching `selkies-web-core/lib/slider-stops.ts`.
pub const FRAMERATE_STOPS: &[u32] = &[
    8, 10, 12, 15, 18, 20, 24, 25, 30, 36, 40, 45, 48, 50, 60, 72, 75, 80, 90, 100, 120, 144, 165,
    180, 200, 240,
];

/// Standard Selkies Opus audio bitrate stops in bits per second.
pub const AUDIO_BITRATE_STOPS: &[u32] = &[
    32_000, 48_000, 64_000, 96_000, 128_000, 192_000, 256_000, 320_000, 384_000, 510_000,
];

/// Standard manual resolution presets matching `selkies-dashboard/src/state/settings.ts`.
pub const RESOLUTION_PRESETS: &[&str] = &[
    "1920x1080",
    "1280x720",
    "1366x768",
    "1920x1200",
    "2560x1440",
    "3840x2160",
    "1024x768",
    "800x600",
    "640x480",
    "320x240",
];

/// Standard webcam uplink encoder options.
pub const WEBCAM_ENCODER_OPTIONS: &[&str] = &["auto", "h264", "h265", "vp8", "vp9", "av1", "mjpeg"];

/// Returns the canonical CBR video bitrate stops in kbps (`100 kbps ..= 1 Gbps`).
pub fn bitrate_stops() -> Vec<u32> {
    let mut stops = Vec::with_capacity(111);
    stops.extend_from_slice(&[100, 250, 500, 750]);
    for mbps in 1..=100_u32 {
        stops.push(mbps * 1_000);
    }
    stops.extend_from_slice(&[
        150_000, 200_000, 300_000, 400_000, 500_000, 750_000, 1_000_000,
    ]);
    stops
}

/// Returns the canonical CRF stops descending from `50` (lowest quality) to `5` (highest quality).
pub fn crf_stops() -> Vec<u32> {
    (5..=50_u32).rev().collect()
}

/// Returns `true` when semantic identifier `id` refers to a draggable slider control.
pub fn is_slider_control(id: &str) -> bool {
    if id.starts_with("slider:") {
        return true;
    }
    if let Some(control_id) = id.strip_prefix("control:") {
        return CONTROL_CATALOG.iter().any(|spec| {
            spec.id == control_id && matches!(spec.widget, ControlWidgetKind::Slider { .. })
        });
    }
    false
}

/// Filters `stops` to the inclusive `[min, max]` span advertised by `server`, keeping at least one
/// stop so slider indexing never panics.
fn bounded_u32_stops(stops: &[u32], server: Option<&ServerSettingState>) -> Vec<u32> {
    let min = server.and_then(|s| s.min).unwrap_or(0.0);
    let max = server.and_then(|s| s.max).unwrap_or(f64::INFINITY);
    let filtered: Vec<u32> = stops
        .iter()
        .copied()
        .filter(|&v| {
            let fv = f64::from(v);
            fv >= min && fv <= max
        })
        .collect();
    if filtered.is_empty() {
        vec![min.max(0.0).round() as u32]
    } else {
        filtered
    }
}

/// Clamps `val` to `[min, max]`, safely handling inverted bounds (`min > max`) and non-finite
/// values.
fn clamp_f64(val: f64, min: f64, max: f64) -> f64 {
    let lo = if min.is_finite() { min } else { 0.0 };
    let hi = if max.is_finite() { max.max(lo) } else { lo };
    if val.is_finite() {
        val.clamp(lo, hi)
    } else if val.is_infinite() && val.is_sign_positive() {
        hi
    } else {
        lo
    }
}

/// Picks a value from `stops` corresponding to normalized slider fraction `frac` in `[0.0, 1.0]`.
fn pick_stop_u32(stops: &[u32], frac: f32) -> u32 {
    if stops.is_empty() {
        return 0;
    }
    let f = clamp_f32(frac, 0.0, 1.0);
    let max_idx = stops.len().saturating_sub(1);
    let idx = (f * (max_idx as f32)).round() as usize;
    stops[idx.min(max_idx)]
}

/// Finds the normalized fraction `[0.0, 1.0]` of the stop nearest `value` inside `stops`.
fn stop_fraction_u32(stops: &[u32], value: f64) -> f32 {
    if stops.len() <= 1 {
        return 0.0;
    }
    let mut best_idx = 0_usize;
    let mut best_dist = (f64::from(stops[0]) - value).abs();
    for (idx, &stop) in stops.iter().enumerate().skip(1) {
        let dist = (f64::from(stop) - value).abs();
        if dist < best_dist {
            best_idx = idx;
            best_dist = dist;
        }
    }
    (best_idx as f32) / ((stops.len() - 1) as f32)
}

/// Returns the current normalized slider position (`0.0..=1.0`) for a setting key in `state`.
pub fn slider_fraction_for_setting(key: &str, state: &UiState) -> f32 {
    let ctx = ConditionalContext {
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    };
    let server = state.settings.server_setting(key);
    let resolved_num = state.settings.resolve(key, &ctx).value.as_f64();

    match key {
        "framerate" => {
            let stops = bounded_u32_stops(FRAMERATE_STOPS, server);
            stop_fraction_u32(&stops, resolved_num.unwrap_or(60.0))
        }
        "video_bitrate" => {
            let all = bitrate_stops();
            let stops = bounded_u32_stops(&all, server);
            stop_fraction_u32(&stops, resolved_num.unwrap_or(8_000.0))
        }
        "video_crf" | "video_paintover_crf" => {
            let all = crf_stops();
            let stops = bounded_u32_stops(&all, server);
            let default_crf = if key == "video_paintover_crf" {
                20.0
            } else {
                25.0
            };
            stop_fraction_u32(&stops, resolved_num.unwrap_or(default_crf))
        }
        "audio_bitrate" => {
            let stops = bounded_u32_stops(AUDIO_BITRATE_STOPS, server);
            stop_fraction_u32(&stops, resolved_num.unwrap_or(128_000.0))
        }
        "jpeg_quality" | "paint_over_jpeg_quality" => {
            let min = server.and_then(|s| s.min).unwrap_or(1.0);
            let max = server.and_then(|s| s.max).unwrap_or(100.0);
            let span = (max - min).max(1.0);
            let cur = resolved_num.unwrap_or(if key == "jpeg_quality" { 40.0 } else { 90.0 });
            clamp_f64((cur - min) / span, 0.0, 1.0) as f32
        }
        "audio_volume" => {
            let cur = resolved_num.unwrap_or(100.0);
            clamp_f64(cur / 100.0, 0.0, 1.0) as f32
        }
        "media_seek" => {
            if let Some(mp) = &state.media_player
                && mp.length_secs.is_finite()
                && mp.length_secs > 0.0
            {
                clamp_f32(mp.position_secs / mp.length_secs, 0.0, 1.0)
            } else {
                0.0
            }
        }
        "media_volume" => clamp_f32(
            state
                .media_player
                .as_ref()
                .and_then(|mp| mp.volume)
                .unwrap_or(1.0),
            0.0,
            1.0,
        ),
        _ => 0.0,
    }
}

/// Applies a proportional normalized slider fraction `frac` (`0.0..=1.0`) for `id`, updates
/// `state`, and returns the outbound [`UiCommand`]s to emit.
pub fn apply_slider_fraction(id: &str, frac: f32, state: &mut UiState) -> Vec<UiCommand> {
    let f = clamp_f32(frac, 0.0, 1.0);

    // Media sliders operate on the live MPRIS player rather than SettingsStore.
    if matches!(id, "slider:media_seek" | "control:media.seek") {
        if let Some(mp) = state.media_player.as_mut()
            && mp.can_seek
            && mp.length_secs.is_finite()
            && mp.length_secs > 0.0
        {
            let secs = clamp_f32(f * mp.length_secs, 0.0, mp.length_secs);
            mp.position_secs = secs;
            return vec![UiCommand::MediaControl {
                action: "seek".to_owned(),
                value: Some(json!(secs)),
            }];
        }
        return Vec::new();
    }
    if matches!(id, "slider:media_volume" | "control:media.volume") {
        if let Some(mp) = state.media_player.as_mut() {
            mp.volume = Some(f);
            return vec![UiCommand::MediaControl {
                action: "volume".to_owned(),
                value: Some(json!(f)),
            }];
        }
        return Vec::new();
    }

    let setting_key: Option<&str> = match id {
        "slider:framerate" | "control:video.framerate" => Some("framerate"),
        "slider:video_bitrate" | "control:video.bitrate" => Some("video_bitrate"),
        "slider:video_crf" | "control:video.crf" => Some("video_crf"),
        "slider:video_paintover_crf" | "control:video.paintover_crf" => Some("video_paintover_crf"),
        "slider:audio_bitrate" | "control:audio.bitrate" => Some("audio_bitrate"),
        "slider:jpeg_quality" | "control:video.jpeg_quality" => Some("jpeg_quality"),
        "slider:paint_over_jpeg_quality" | "control:video.paint_over_jpeg_quality" => {
            Some("paint_over_jpeg_quality")
        }
        "slider:audio_volume" | "control:audio.volume" => Some("audio_volume"),
        other => other.strip_prefix("slider:").or_else(|| {
            let cid = other.strip_prefix("control:")?;
            CONTROL_CATALOG
                .iter()
                .find(|spec| spec.id == cid)
                .and_then(|spec| spec.setting_key)
        }),
    };

    let Some(key) = setting_key else {
        return Vec::new();
    };
    if state.settings.server_setting(key).is_some_and(|s| s.locked) {
        return Vec::new();
    }

    let server = state.settings.server_setting(key);
    let value: Value = match key {
        "framerate" => {
            let stops = bounded_u32_stops(FRAMERATE_STOPS, server);
            json!(pick_stop_u32(&stops, f))
        }
        "video_bitrate" => {
            let all = bitrate_stops();
            let stops = bounded_u32_stops(&all, server);
            json!(pick_stop_u32(&stops, f))
        }
        "video_crf" | "video_paintover_crf" => {
            let all = crf_stops();
            let stops = bounded_u32_stops(&all, server);
            json!(pick_stop_u32(&stops, f))
        }
        "audio_bitrate" => {
            let allowed_stops: Vec<u32> = server
                .and_then(|s| s.allowed.as_ref())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                        .collect()
                })
                .unwrap_or_default();
            let stops = if allowed_stops.is_empty() {
                bounded_u32_stops(AUDIO_BITRATE_STOPS, server)
            } else {
                allowed_stops
            };
            json!(pick_stop_u32(&stops, f))
        }
        "jpeg_quality" | "paint_over_jpeg_quality" => {
            let min = server.and_then(|s| s.min).unwrap_or(1.0);
            let max = server.and_then(|s| s.max).unwrap_or(100.0).max(min);
            let val = clamp_f64((min + (max - min) * f64::from(f)).round(), min, max) as u32;
            json!(val)
        }
        "audio_volume" => {
            let val = clamp_f32((f * 100.0).round(), 0.0, 100.0) as u32;
            json!(val)
        }
        _ => {
            let spec = id
                .strip_prefix("control:")
                .and_then(|cid| CONTROL_CATALOG.iter().find(|spec| spec.id == cid));
            let (min, max, step) = match spec.map(|s| s.widget) {
                Some(ControlWidgetKind::Slider { min, max, step, .. }) => {
                    (min, max.max(min), step.max(1.0))
                }
                _ => {
                    let lo = server.and_then(|s| s.min).unwrap_or(0.0);
                    let hi = server.and_then(|s| s.max).unwrap_or(100.0).max(lo);
                    (lo, hi, 1.0)
                }
            };
            let raw = min + (max - min) * f64::from(f);
            let snapped = ((raw - min) / step).round() * step + min;
            let clamped = clamp_f64(snapped, min, max);
            if (step.fract()).abs() <= f64::EPSILON {
                json!(clamped.round() as i64)
            } else {
                json!(clamped)
            }
        }
    };

    state.settings.set_client_override(key, value.clone(), true);
    vec![UiCommand::SetSetting {
        key: key.to_owned(),
        value,
    }]
}

/// Maps a [`UiState::translucency`] percentage (`0..=100`) to a [`Translucency`] tier.
pub const fn translucency_from_pct(pct: u8) -> Translucency {
    if pct >= 98 {
        Translucency::Opaque
    } else if pct >= 90 {
        Translucency::Subtle
    } else if pct >= 80 {
        Translucency::Balanced
    } else {
        Translucency::Airy
    }
}

/// Builds the active [`ShellPalette`] for `state`.
pub const fn palette_for_state(state: &UiState) -> ShellPalette {
    let mode = if state.theme_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    ShellPalette::for_shell(
        state.active_shell,
        mode,
        translucency_from_pct(state.translucency),
    )
}

/// Selects a high-contrast foreground color against `bg`, preferring `palette.text_primary`.
pub fn contrast_ink(bg: Color, palette: &ShellPalette) -> Color {
    let candidates = [palette.text_primary, Color::WHITE, Color::BLACK];
    let mut best = palette.text_primary;
    let mut best_ratio = best.contrast_ratio(bg);
    for candidate in candidates {
        let ratio = candidate.contrast_ratio(bg);
        if ratio > best_ratio {
            best = candidate;
            best_ratio = ratio;
        }
    }
    best
}

/// Truncates `text` with `"..."` when its measured proportional width in [`Face::Regular`] at
/// `font_size` exceeds `max_width`.
pub fn fit_text(text: &str, max_width: f32, font_size: f32) -> String {
    fit_text_face(Face::Regular, text, max_width, font_size)
}

/// Truncates `text` with `"..."` when its measured width in `face` at `font_size` exceeds
/// `max_width`.
pub fn fit_text_face(face: Face, text: &str, max_width: f32, font_size: f32) -> String {
    if max_width <= 0.0 || font_size <= 0.0 || text.is_empty() {
        return String::new();
    }
    let single_line = text.split('\n').next().unwrap_or("");
    let limit = (max_width - 1.0).max(0.0);
    font::fit_text(face, font_size, single_line, limit)
}

/// Computes `(fg, bg, border)` for a tinted status pill with guaranteed contrast over `base`.
pub(crate) fn tinted_badge_colors(
    tint: Color,
    base: Color,
    palette: &ShellPalette,
) -> (Color, Color, Color) {
    let bg = tint.with_alpha(44).blend_over(base);
    let fg = if tint.contrast_ratio(bg) >= 4.5 {
        tint
    } else {
        contrast_ink(bg, palette)
    };
    let border = tint.with_alpha(128);
    (fg, bg, border)
}

/// Computes the horizontal width needed to draw a [`ui_kit::badge_pill`] without text truncation.
pub(crate) fn badge_pill_width(canvas: &Canvas, label: &str, height: f32) -> f32 {
    let pad_x = clamp_f32(height * 0.28, 4.0, 10.0);
    let sz = clamp_f32(height * 0.54, 9.0, 12.0).min(height.max(1.0));
    let text_w = canvas.measure_text_face(Face::MonoBold, sz, label).0;
    (text_w + pad_x * 2.0 + 4.0).ceil()
}

/// Visual options for an elevated modal or overlay panel.
struct PanelStyle {
    radius: f32,
    fill_top: Color,
    fill_bot: Color,
    border: Color,
    border_width: f32,
    specular_alpha: u8,
    shadow: Color,
    accent_bar: Option<Color>,
}

/// Draws an elevated surface panel using [`ui_kit::glass_panel`] on GPU, [`ui_kit::chamfer_panel`]
/// on Vector-01, and a clean flat fallback on CPU software surfaces.
fn draw_elevated_panel(canvas: &mut Canvas, shell: UiShellId, rect: [f32; 4], style: PanelStyle) {
    if shell == UiShellId::Vector01 {
        let cut = style.radius.min(10.0);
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
            let max_inset = (rect[2] * 0.25).max(0.0);
            let inset = clamp_f32(style.radius, 2.0_f32.min(max_inset), max_inset);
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

/// Styling parameters for an interactive modal button.
struct ModalButtonSpec<'a> {
    id: &'a str,
    role: ElementRole,
    label: &'a str,
    icon: Option<&'a str>,
    rect: [f32; 4],
    focused: bool,
    active: bool,
    primary: bool,
}

/// Draws a labeled interactive modal button with optional Phosphor icon, focus halo, and WCAG-safe
/// contrast.
fn draw_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    theme_dark: bool,
    spec: ModalButtonSpec<'_>,
) {
    let base_surface = palette.surface_2.blend_over(palette.bg_canvas);
    let fill = if spec.primary {
        palette.accent
    } else if spec.active {
        palette.accent_soft.blend_over(base_surface)
    } else {
        base_surface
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
        9.0
    };

    if spec.focused {
        canvas.focus_glow(spec.rect, radius, 9.0, palette.focus_halo.with_alpha(150));
    }

    let border = if spec.focused {
        palette.focus_halo
    } else if spec.active || spec.primary {
        palette.accent
    } else {
        palette.border_subtle
    };
    let border_width = if spec.focused { 2.0 } else { 1.0 };
    let shadow = if spec.primary {
        Color::rgba(0, 0, 0, if theme_dark { 118 } else { 52 })
    } else {
        Color::rgba(0, 0, 0, if theme_dark { 72 } else { 32 })
    };

    draw_elevated_panel(
        canvas,
        shell,
        spec.rect,
        PanelStyle {
            radius,
            fill_top,
            fill_bot: fill,
            border,
            border_width,
            specular_alpha: if spec.primary { 56 } else { 28 },
            shadow,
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

    let pad_x = 10.0_f32;
    let inner_w = (spec.rect[2] - pad_x * 2.0).max(0.0);
    if let Some(glyph) = spec.icon
        && inner_w >= 54.0
    {
        let icon_sz = (font_size + 2.0).min(16.0);
        let icon_gap = 6.0_f32;
        let max_text_w = (inner_w - icon_sz - icon_gap).max(0.0);
        let fitted = fit_text_face(face, spec.label, max_text_w, font_size);
        let text_w = canvas.measure_text_face(face, font_size, &fitted).0;
        let group_w = icon_sz + icon_gap + text_w;
        let start_x = spec.rect[0] + (spec.rect[2] - group_w) * 0.5;
        let icon_rect = [
            start_x,
            spec.rect[1] + (spec.rect[3] - icon_sz) * 0.5,
            icon_sz,
            icon_sz,
        ];
        canvas.icon(icon_rect, icon_sz, glyph, ink);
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

/// Renders the currently open [`ModalKind`] inside safe-area insets with elevated glass styling,
/// Phosphor icons, antialiased TrueType typography, touch-safe hit targets (`>= 48px` on touch
/// surfaces), and zero text clipping.
pub fn draw_modal(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    if state.modal == ModalKind::None {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }
    let pad = if metrics.is_compact() { 8.0 } else { 16.0 };
    let avail_w = (safe[2] - pad * 2.0).max(180.0_f32.min(safe[2]));
    let avail_h = (safe[3] - pad * 2.0).max(160.0_f32.min(safe[3]));
    let card_w = avail_w.min(640.0);
    let card_h = avail_h.min(modal_preferred_height(state.modal, metrics.touch));
    let card_x = safe[0] + (safe[2] - card_w) * 0.5;
    let card_y = safe[1] + (safe[3] - card_h) * 0.5;
    let card = [card_x, card_y, card_w, card_h];

    // Dimmed backdrop scrim separating the modal from the underlying shell or hub.
    let scrim = if state.theme_dark {
        Color::rgba(4, 6, 14, 174)
    } else {
        Color::rgba(10, 14, 26, 128)
    };
    canvas.fill_rect(metrics.viewport_rect(), scrim);

    // Subtle GPU-only ambient radial blooms framing the floating modal card.
    if canvas.is_gpu() {
        let glow_a = if state.theme_dark { 34 } else { 20 };
        canvas.radial_glow(
            [card_x + card_w * 0.22, card_y + card_h * 0.14],
            card_w * 0.55,
            palette.accent.with_alpha(glow_a),
        );
        canvas.radial_glow(
            [card_x + card_w * 0.80, card_y + card_h * 0.84],
            card_w * 0.52,
            palette.focus_halo.with_alpha(glow_a.saturating_sub(6)),
        );
    }

    let title = modal_title(state.modal);
    canvas.begin_region(RegionKind::Modal, title, card);

    let panel_bot = palette.surface_1.blend_over(palette.bg_canvas);
    let panel_top = if state.theme_dark {
        palette
            .surface_2
            .blend_over(palette.bg_canvas)
            .lerp(panel_bot, 0.35)
    } else {
        Color::WHITE.lerp(panel_bot, 0.65)
    };
    let radius = if shell == UiShellId::Vector01 {
        8.0
    } else {
        16.0
    };
    draw_elevated_panel(
        canvas,
        shell,
        card,
        PanelStyle {
            radius,
            fill_top: panel_top,
            fill_bot: panel_bot,
            border: palette.border_strong,
            border_width: 1.25,
            specular_alpha: if state.theme_dark { 44 } else { 96 },
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 184 } else { 78 }),
            accent_bar: None,
        },
    );

    let inner = 14.0_f32;
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let close_w = if metrics.touch { 96.0 } else { 88.0 };
    let header_y = card_y + inner;

    // Modal header Phosphor icon medallion.
    let badge_sz = btn_h.min(34.0);
    let badge_y = header_y + (btn_h - badge_sz) * 0.5;
    let badge_rect = [card_x + inner, badge_y, badge_sz, badge_sz];
    let (icon_fg, icon_bg, icon_border) = tinted_badge_colors(palette.accent, panel_bot, &palette);
    canvas.rounded_rect(
        badge_rect,
        if shell == UiShellId::Vector01 {
            4.0
        } else {
            9.0
        },
        icon_bg,
    );
    canvas.outline(
        badge_rect,
        if shell == UiShellId::Vector01 {
            4.0
        } else {
            9.0
        },
        1.0,
        icon_border,
    );
    canvas.icon(badge_rect, 17.0, modal_icon(state.modal), icon_fg);

    let title_x = card_x + inner + badge_sz + 10.0;
    let close_x = card_x + card_w - inner - close_w;
    let show_esc_hint = card_w >= 460.0 && !metrics.touch;
    let esc_hint_w = if show_esc_hint { 54.0 } else { 0.0 };
    let title_w = (close_x - esc_hint_w - title_x - 10.0).max(40.0);
    let title_rect = [title_x, header_y, title_w, btn_h];
    let fitted_title = fit_text_face(Face::Bold, title, title_rect[2], 16.0);
    let _ = canvas.text_clipped_face(
        title_rect,
        16.0,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &fitted_title,
    );

    if show_esc_hint {
        let hint_x = close_x - esc_hint_w - 6.0;
        let hint_y = header_y + (btn_h - 18.0) * 0.5;
        canvas.prompt_glyph(
            [hint_x, hint_y, 18.0, 18.0],
            14.0,
            icons::prompt::KEY_ESC,
            palette.text_muted,
        );
        let _ = canvas.text_clipped_face(
            [hint_x + 20.0, hint_y, 34.0, 18.0],
            10.0,
            Face::Mono,
            palette.text_muted,
            TextAlign::Left,
            "BACK",
        );
    }

    let close_rect = [close_x, header_y, close_w, btn_h];
    draw_button(
        canvas,
        &palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: "modal:close",
            role: ElementRole::Button,
            label: "Close",
            icon: Some(icons::ui::CLOSE),
            rect: close_rect,
            focused: focused_id == Some("modal:close"),
            active: false,
            primary: false,
        },
    );

    // Crisp divider separating header from modal body.
    let divider_y = header_y + btn_h + 8.0;
    canvas.hairline_h(
        card_x + inner,
        divider_y,
        (card_w - inner * 2.0).max(0.0),
        palette.border_subtle,
    );

    let body_x = card_x + inner;
    let body_y = divider_y + 10.0;
    let body_w = (card_w - inner * 2.0).max(40.0);
    let body_h = (card_y + card_h - inner - body_y).max(40.0);
    let body = [body_x, body_y, body_w, body_h];

    match state.modal {
        ModalKind::None => {}
        ModalKind::CommandPalette => {
            draw_command_palette_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::Presets => {
            draw_presets_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::PairQr => {
            draw_pair_qr_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::Diagnostics => {
            draw_diagnostics_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::Files => {
            draw_files_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::FileDialog => {
            draw_action_card_body(
                canvas,
                state,
                metrics,
                &palette,
                body,
                focused_id,
                ActionCardContent {
                    kicker: "PORTAL REQUEST",
                    status_badge: "AWAITING FILE",
                    status_tint: palette.accent,
                    icon: icons::ui::FOLDER,
                    line_one: "Remote application requested a local file portal selection.",
                    line_two: "Choose a local file to stream into the remote portal session.",
                    action_id: "modal:action:file_pick",
                    action_label: "Select File",
                },
            );
        }
        ModalKind::Print => {
            draw_action_card_body(
                canvas,
                state,
                metrics,
                &palette,
                body,
                focused_id,
                ActionCardContent {
                    kicker: "PRINT QUEUE",
                    status_badge: "IDLE",
                    status_tint: palette.focus_halo,
                    icon: icons::ui::PRINTER,
                    line_one: "Remote print jobs arrive here as ready-to-print PDF documents.",
                    line_two: "Queue status: idle, ready for incoming print streams.",
                    action_id: "modal:action:print_now",
                    action_label: "Print Latest",
                },
            );
        }
        ModalKind::Apps => {
            draw_apps_body(canvas, state, metrics, &palette, body, focused_id);
        }
        ModalKind::Pelorus => {
            draw_action_card_body(
                canvas,
                state,
                metrics,
                &palette,
                body,
                focused_id,
                ActionCardContent {
                    kicker: "AGENT CHANNEL",
                    status_badge: "CONNECTED",
                    status_tint: palette.success,
                    icon: icons::ui::SPARKLE,
                    line_one: "Pelorus desktop assistant channel for this remote session.",
                    line_two: "Status: connected to local session control plane.",
                    action_id: "modal:action:pelorus_ping",
                    action_label: "Run Check",
                },
            );
        }
    }

    canvas.end_region();
}

/// Returns the preferred logical height for `kind` so compact dialogs stay tightly composed.
const fn modal_preferred_height(kind: ModalKind, touch: bool) -> f32 {
    let extra = if touch { 28.0 } else { 0.0 };
    match kind {
        ModalKind::None => 0.0,
        ModalKind::CommandPalette => 456.0 + extra,
        ModalKind::Presets => 340.0 + extra,
        ModalKind::Diagnostics => 352.0 + extra,
        ModalKind::Files | ModalKind::Apps => 384.0 + extra,
        ModalKind::PairQr => 272.0 + extra,
        ModalKind::FileDialog | ModalKind::Print | ModalKind::Pelorus => 246.0 + extra,
    }
}

/// Returns the human-readable modal header title.
const fn modal_title(kind: ModalKind) -> &'static str {
    match kind {
        ModalKind::None => "",
        ModalKind::Files => "Files",
        ModalKind::FileDialog => "File Dialog",
        ModalKind::Print => "Printing",
        ModalKind::Apps => "Applications",
        ModalKind::Pelorus => "Pelorus",
        ModalKind::CommandPalette => "Command Palette",
        ModalKind::Diagnostics => "Diagnostics",
        ModalKind::PairQr => "Pair Device",
        ModalKind::Presets => "Quality Presets",
    }
}

/// Returns the Phosphor Regular icon glyph paired with `kind`.
const fn modal_icon(kind: ModalKind) -> &'static str {
    match kind {
        ModalKind::None => icons::ui::INFO,
        ModalKind::Files | ModalKind::FileDialog => icons::ui::FOLDER,
        ModalKind::Print => icons::ui::PRINTER,
        ModalKind::Apps => icons::ui::GRID,
        ModalKind::Pelorus => icons::ui::SPARKLE,
        ModalKind::CommandPalette => icons::ui::SEARCH,
        ModalKind::Diagnostics => icons::ui::TERMINAL,
        ModalKind::PairQr => icons::ui::QR,
        ModalKind::Presets => icons::ui::SLIDERS,
    }
}

/// Renders the Command Palette search input and filtered `CONTROL_CATALOG` action rows.
fn draw_command_palette_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let row_h = if metrics.touch { 48.0 } else { 38.0 };
    let gap = 8.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);

    let matches = filter_controls(
        None,
        &state.palette_query,
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    );

    // Search query input field with Phosphor search icon and match count badge.
    let query_rect = [body[0], body[1], body[2], row_h];
    let query_focused = focused_id == Some("modal:palette_query");
    let query_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };
    if query_focused {
        canvas.focus_glow(
            query_rect,
            query_radius,
            8.0,
            palette.focus_halo.with_alpha(140),
        );
    }
    draw_elevated_panel(
        canvas,
        shell,
        query_rect,
        PanelStyle {
            radius: query_radius,
            fill_top: surface_3,
            fill_bot: surface_3,
            border: if query_focused {
                palette.focus_halo
            } else {
                palette.border_strong
            },
            border_width: if query_focused { 2.0 } else { 1.0 },
            specular_alpha: 18,
            shadow: Color::TRANSPARENT,
            accent_bar: None,
        },
    );

    let icon_sz = 16.0_f32;
    canvas.icon(
        [
            query_rect[0] + 10.0,
            query_rect[1] + (row_h - icon_sz) * 0.5,
            icon_sz,
            icon_sz,
        ],
        icon_sz,
        icons::ui::SEARCH,
        if query_focused {
            palette.focus_halo
        } else {
            palette.text_muted
        },
    );

    let count_label = format!("{} ITEMS", matches.len());
    let badge_h = 20.0_f32;
    let badge_w = if body[2] >= 280.0 {
        badge_pill_width(canvas, &count_label, badge_h).min(96.0)
    } else {
        0.0
    };
    let text_x = query_rect[0] + 32.0;
    let text_w = (query_rect[2] - 42.0 - if badge_w > 0.0 { badge_w + 8.0 } else { 0.0 }).max(0.0);
    let text_box = [
        text_x,
        query_rect[1] + 4.0,
        text_w,
        (query_rect[3] - 8.0).max(0.0),
    ];
    let (query_face, query_text, query_color) = if state.palette_query.is_empty() {
        (
            Face::Regular,
            "Search controls (type to filter)...".to_owned(),
            palette.text_muted,
        )
    } else {
        (
            Face::MonoBold,
            state.palette_query.clone(),
            palette.text_primary,
        )
    };
    let fitted_query = fit_text_face(query_face, &query_text, text_box[2], 13.0);
    canvas.tag_element(
        "modal:palette_query",
        ElementRole::Input,
        "Command search",
        query_rect,
        query_focused,
        true,
        Some(query_color),
        Some(surface_3),
    );
    let _ = canvas.text_clipped_face(
        text_box,
        13.0,
        query_face,
        query_color,
        TextAlign::Left,
        &fitted_query,
    );

    if badge_w > 0.0 {
        let bx = query_rect[0] + query_rect[2] - badge_w - 8.0;
        let by = query_rect[1] + (row_h - badge_h) * 0.5;
        ui_kit::badge_pill(
            canvas,
            [bx, by, badge_w, badge_h],
            &count_label,
            palette.text_secondary,
            surface_2,
            palette.border_subtle,
        );
    }

    let list_y = body[1] + row_h + gap;
    let list_h = (body[1] + body[3] - list_y).max(0.0);
    let max_rows = ((list_h + gap) / (row_h + gap)).floor().max(0.0) as usize;
    if max_rows == 0 {
        return;
    }

    let translator = state.translator();

    if matches.is_empty() {
        let empty_rect = [body[0], list_y, body[2], 24.0_f32.min(list_h)];
        let fitted = fit_text("No matching controls.", empty_rect[2], 13.0);
        let _ = canvas.text_clipped_face(
            empty_rect,
            13.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &fitted,
        );
        return;
    }

    let row_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        9.0
    };
    for (idx, spec) in matches.into_iter().take(max_rows.min(6)).enumerate() {
        let y = list_y + (idx as f32) * (row_h + gap);
        let row_rect = [body[0], y, body[2], row_h];
        let action_id = format!("control:{}", spec.id);
        let is_focused = focused_id == Some(action_id.as_str());
        let bg = if is_focused {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let fill_top = if state.theme_dark {
            bg.lerp(Color::WHITE, if is_focused { 0.08 } else { 0.04 })
        } else {
            Color::WHITE.lerp(bg, 0.72)
        };
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.focus_glow(
                row_rect,
                row_radius,
                8.0,
                palette.focus_halo.with_alpha(138),
            );
        }
        draw_elevated_panel(
            canvas,
            shell,
            row_rect,
            PanelStyle {
                radius: row_radius,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_focused { 36 } else { 18 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 64 } else { 24 }),
                accent_bar: if is_focused {
                    Some(palette.focus_halo)
                } else {
                    None
                },
            },
        );

        let label = translator.tl(spec.label_key);
        canvas.tag_element(
            &action_id,
            ElementRole::ListItem,
            &label,
            row_rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );

        let show_id_tag = row_rect[2] >= 340.0;
        let chevron_w = 18.0_f32;
        let right_edge = row_rect[0] + row_rect[2] - 10.0;
        canvas.icon(
            [
                right_edge - 14.0,
                row_rect[1] + (row_h - 14.0) * 0.5,
                14.0,
                14.0,
            ],
            14.0,
            icons::ui::CHEVRON_RIGHT,
            if is_focused { ink } else { palette.text_muted },
        );

        let label_face = if is_focused {
            Face::Bold
        } else {
            Face::Regular
        };
        if show_id_tag {
            let id_w = clamp_f32(row_rect[2] * 0.36, 96.0, 180.0);
            let id_x = right_edge - chevron_w - id_w - 6.0;
            let label_w = (id_x - (row_rect[0] + 12.0) - 8.0).max(40.0);
            let fitted_label = fit_text_face(label_face, &label, label_w, 13.0);
            let _ = canvas.text_clipped_face(
                [row_rect[0] + 12.0, row_rect[1] + 4.0, label_w, row_h - 8.0],
                13.0,
                label_face,
                ink,
                TextAlign::Left,
                &fitted_label,
            );
            let fitted_id = fit_text_face(Face::Mono, spec.id, id_w, 11.0);
            let _ = canvas.text_clipped_face(
                [id_x, row_rect[1] + 4.0, id_w, row_h - 8.0],
                11.0,
                Face::Mono,
                palette.text_muted,
                TextAlign::Right,
                &fitted_id,
            );
        } else {
            let inner_w = (right_edge - chevron_w - (row_rect[0] + 12.0)).max(24.0);
            let fitted = fit_text_face(label_face, &label, inner_w, 13.0);
            let _ = canvas.text_clipped_face(
                [row_rect[0] + 12.0, row_rect[1] + 4.0, inner_w, row_h - 8.0],
                13.0,
                label_face,
                ink,
                TextAlign::Left,
                &fitted,
            );
        }
    }
}

/// Renders the file-driven quality presets modal with kicker, preset cards, and monospaced specs.
fn draw_presets_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let kicker_h = 18.0_f32;
    ui_kit::section_kicker(
        canvas,
        [body[0], body[1], body[2], kicker_h],
        "FILE-DRIVEN QUALITY PROFILES",
        if body[2] >= 360.0 {
            Some(("CONFIG OVERRIDE", palette.text_muted))
        } else {
            None
        },
        palette.text_muted,
    );

    let grid_y = body[1] + kicker_h + 8.0;
    let grid_h = (body[1] + body[3] - grid_y).max(0.0);
    let gap = 8.0_f32;
    let cols: usize = if body[2] >= 440.0 { 2 } else { 1 };
    let col_w = (body[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if metrics.touch { 60.0 } else { 56.0 };
    let max_rows = ((grid_h + gap) / (card_h + gap)).floor().max(0.0) as usize;
    let max_items = max_rows.saturating_mul(cols);
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);

    for (idx, preset) in state.presets.presets.iter().take(max_items).enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let x = body[0] + (col as f32) * (col_w + gap);
        let y = grid_y + (row as f32) * (card_h + gap);
        let rect = [x, y, col_w, card_h];
        let action_id = format!("preset:{}", preset.id);
        let is_focused = focused_id == Some(action_id.as_str());
        let is_active = state.active_preset_id.as_deref() == Some(preset.id.as_str());

        let bg = if is_active || is_focused {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let fill_top = if state.theme_dark {
            bg.lerp(Color::WHITE, if is_active { 0.09 } else { 0.05 })
        } else {
            Color::WHITE.lerp(bg, 0.72)
        };
        let ink = contrast_ink(bg, palette);
        let radius = if shell == UiShellId::Vector01 {
            5.0
        } else {
            11.0
        };

        if is_focused {
            canvas.focus_glow(rect, radius, 9.0, palette.focus_halo.with_alpha(145));
        }
        draw_elevated_panel(
            canvas,
            shell,
            rect,
            PanelStyle {
                radius,
                fill_top,
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else if is_active {
                    palette.accent
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: if is_active { 42 } else { 22 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 82 } else { 32 }),
                accent_bar: if is_active {
                    Some(palette.accent)
                } else {
                    None
                },
            },
        );

        canvas.tag_element(
            &action_id,
            ElementRole::Button,
            &preset.label,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );

        let icon_glyph = if is_active {
            icons::ui::CHECK_CIRCLE
        } else {
            icons::ui::SLIDERS
        };
        let icon_col = if is_active {
            palette.accent
        } else {
            palette.text_muted
        };
        canvas.icon([x + 10.0, y + 9.0, 16.0, 16.0], 15.0, icon_glyph, icon_col);

        let badge_h = 18.0_f32;
        let active_badge_w = if is_active && col_w >= 210.0 {
            badge_pill_width(canvas, "ACTIVE", badge_h)
        } else {
            0.0
        };
        let title_x = x + 32.0;
        let title_w = (col_w
            - 42.0
            - if active_badge_w > 0.0 {
                active_badge_w + 6.0
            } else {
                0.0
            })
        .max(0.0);
        let fitted_title = fit_text_face(Face::Bold, &preset.label, title_w, 13.0);
        let _ = canvas.text_clipped_face(
            [title_x, y + 8.0, title_w, 18.0],
            13.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );

        if active_badge_w > 0.0 {
            let (bfg, bbg, bborder) = tinted_badge_colors(palette.accent, bg, palette);
            ui_kit::badge_pill(
                canvas,
                [
                    x + col_w - 10.0 - active_badge_w,
                    y + 8.0,
                    active_badge_w,
                    badge_h,
                ],
                "ACTIVE",
                bfg,
                bbg,
                bborder,
            );
        }

        let meta = format!(
            "{} kbps | {} fps | CRF {}",
            preset.video_bitrate_kbps.unwrap_or(0),
            preset.framerate.unwrap_or(0),
            preset.crf.unwrap_or(0)
        );
        let meta_w = (col_w - 42.0).max(0.0);
        let fitted_meta = fit_text_face(Face::Mono, &meta, meta_w, 11.0);
        let _ = canvas.text_clipped_face(
            [title_x, y + 32.0, meta_w, 16.0],
            11.0,
            Face::Mono,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_meta,
        );
    }
}

/// Renders the QR pairing matrix, server URL, and monospaced TOFU TLS fingerprint card.
fn draw_pair_qr_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let url = state
        .hub
        .sealskin
        .as_ref()
        .filter(|ws| !ws.server_url.is_empty())
        .map(|ws| ws.server_url.as_str())
        .or_else(|| state.hub.saved_hosts.first().map(|h| h.url.as_str()))
        .unwrap_or("https://selkies.local:8080");
    let fingerprint = state
        .hub
        .saved_hosts
        .first()
        .and_then(|h| h.tls_fingerprint.as_deref())
        .unwrap_or("sha256:9f86d081884c7d659a2feaa0c55ad015");

    let compact = body[2] < 430.0;
    let qr_size = if compact {
        clamp_f32(body[3].sub_sat_min(btn_h + 114.0), 76.0, 124.0)
    } else {
        clamp_f32(body[3], 96.0, 164.0)
    };
    let qr_x = if compact {
        body[0] + (body[2] - qr_size) * 0.5
    } else {
        body[0]
    };
    let qr_y = body[1];
    let qr_rect = [qr_x, qr_y, qr_size, qr_size];
    if canvas.is_gpu() {
        canvas.shadow(qr_rect, 10.0, 12.0, 4.0, Color::rgba(0, 0, 0, 130));
    }
    draw_qr_placeholder(canvas, qr_rect);

    let (info_x, info_y, info_w) = if compact {
        (body[0], qr_y + qr_size + 10.0, body[2])
    } else {
        (
            body[0] + qr_size + 16.0,
            body[1],
            (body[2] - qr_size - 16.0).max(120.0),
        )
    };

    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);
    let mut y = info_y;
    let action_y = (body[1] + body[3] - btn_h).max(y);

    if action_y - y >= 84.0 {
        ui_kit::section_kicker(
            canvas,
            [info_x, y, info_w, 16.0],
            "PAIRING ENDPOINT",
            None,
            palette.text_muted,
        );
        y += 20.0;
    }

    canvas.icon(
        [info_x, y + 2.0, 15.0, 15.0],
        14.0,
        icons::ui::PLUG,
        palette.accent,
    );
    let url_w = (info_w - 22.0).max(0.0);
    let fitted_url = fit_text_face(Face::MonoBold, url, url_w, 12.0);
    let _ = canvas.text_clipped_face(
        [info_x + 22.0, y, url_w, 19.0],
        12.0,
        Face::MonoBold,
        palette.text_primary,
        TextAlign::Left,
        &fitted_url,
    );
    y += 24.0;

    // Recessed TOFU TLS fingerprint box.
    if y + 28.0 <= action_y - 4.0 {
        let fp_rect = [info_x, y, info_w, 28.0];
        let fp_radius = if shell == UiShellId::Vector01 {
            4.0
        } else {
            7.0
        };
        canvas.rounded_rect(fp_rect, fp_radius, surface_3);
        canvas.outline(fp_rect, fp_radius, 1.0, palette.border_subtle);
        canvas.icon(
            [info_x + 8.0, y + 6.0, 15.0, 15.0],
            14.0,
            icons::ui::SHIELD,
            palette.success,
        );
        let fp_w = (info_w - 34.0).max(0.0);
        let fitted_fp = fit_text_face(Face::Mono, fingerprint, fp_w, 11.0);
        let _ = canvas.text_clipped_face(
            [info_x + 28.0, y + 5.0, fp_w, 18.0],
            11.0,
            Face::Mono,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_fp,
        );
        y += 34.0;
    }

    if y + 18.0 <= action_y - 4.0 {
        let hint_line = fit_text(
            "Scan QR or verify TLS fingerprint before trusting.",
            info_w,
            11.0,
        );
        let _ = canvas.text_clipped_face(
            [info_x, y, info_w, 18.0],
            11.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &hint_line,
        );
    }

    if action_y + btn_h <= body[1] + body[3] + 0.5 {
        let btn_w = clamp_f32(info_w, 132.0, 192.0);
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "modal:action:copy_pair",
                role: ElementRole::Button,
                label: "Copy Pair URI",
                icon: Some(icons::ui::CLIPBOARD),
                rect: [info_x, action_y, btn_w, btn_h],
                focused: focused_id == Some("modal:action:copy_pair"),
                active: false,
                primary: true,
            },
        );
    }
}

/// Draws a deterministic monochrome QR placeholder matrix inside `rect`.
fn draw_qr_placeholder(canvas: &mut Canvas, rect: [f32; 4]) {
    canvas.rounded_rect(rect, 8.0, Color::WHITE);
    canvas.outline(rect, 8.0, 1.0, Color::rgba(0, 0, 0, 36));
    let pad = 8.0_f32;
    let inner = (rect[2].min(rect[3]) - pad * 2.0).max(14.0);
    let cells = 9_usize;
    let cell = inner / (cells as f32);
    let ox = rect[0] + (rect[2] - inner) * 0.5;
    let oy = rect[1] + (rect[3] - inner) * 0.5;

    // 9x9 stylized QR finder and data pattern.
    const PATTERN: [u16; 9] = [
        0b111_010_111,
        0b101_001_101,
        0b111_110_111,
        0b000_101_000,
        0b101_010_101,
        0b010_111_010,
        0b111_001_101,
        0b101_110_010,
        0b111_010_111,
    ];

    for (row, &bits) in PATTERN.iter().enumerate() {
        for col in 0..cells {
            if (bits & (1 << (cells - 1 - col))) != 0 {
                canvas.fill_rect(
                    [
                        ox + (col as f32) * cell,
                        oy + (row as f32) * cell,
                        cell.max(1.0),
                        cell.max(1.0),
                    ],
                    Color::BLACK,
                );
            }
        }
    }
}

/// Renders the redacted JSON telemetry diagnostics readout in [`Face::Mono`] and export button.
fn draw_diagnostics_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 10.0_f32;
    let show_kicker = body[3] >= btn_h + 100.0;
    let kicker_h = if show_kicker { 18.0 } else { 0.0 };
    let kicker_gap = if show_kicker { 6.0 } else { 0.0 };

    if show_kicker {
        ui_kit::section_kicker(
            canvas,
            [body[0], body[1], body[2], kicker_h],
            "SESSION TELEMETRY",
            Some(("REDACTED JSON", palette.success)),
            palette.text_muted,
        );
    }

    let box_y = body[1] + kicker_h + kicker_gap;
    let box_h = (body[3] - kicker_h - kicker_gap - btn_h - gap).max(52.0);
    let code_rect = [body[0], box_y, body[2], box_h];
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);

    draw_elevated_panel(
        canvas,
        shell,
        code_rect,
        PanelStyle {
            radius: if shell == UiShellId::Vector01 {
                4.0
            } else {
                10.0
            },
            fill_top: surface_3,
            fill_bot: surface_3,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: 16,
            shadow: Color::TRANSPARENT,
            accent_bar: Some(palette.accent),
        },
    );

    let snap = &state.snapshot;
    let transport_str = match snap.transport {
        TransportKind::WebSockets => "websockets",
        TransportKind::WebRtc => "webrtc",
    };
    let role_str = match snap.role {
        SessionRole::Controller => "controller",
        SessionRole::Collaborator => "collaborator",
        SessionRole::Viewer => "viewer",
    };
    let status_str = match snap.status {
        ConnectionStatus::Disconnected => "disconnected",
        ConnectionStatus::Connecting => "connecting",
        ConnectionStatus::Connected => "connected",
        ConnectionStatus::Reconnecting => "reconnecting",
        ConnectionStatus::Failed => "failed",
    };

    let enc = if state.stream_info.encoder_name.is_empty() {
        "auto"
    } else {
        state.stream_info.encoder_name.as_str()
    };
    let dec = if state.stream_info.decoder_name.is_empty() {
        "auto"
    } else {
        state.stream_info.decoder_name.as_str()
    };
    let cap = if state.stream_info.capture.is_empty() {
        "default"
    } else {
        state.stream_info.capture.as_str()
    };
    let clip_status = if state.clipboard.secret {
        "secret"
    } else if state.clipboard.text.is_empty() {
        "empty"
    } else if state.clipboard.truncated {
        "truncated"
    } else {
        "ready"
    };

    let lines = [
        "{".to_owned(),
        format!("  \"transport\": \"{transport_str}\", \"role\": \"{role_str}\","),
        format!(
            "  \"status\": \"{status_str}\", \"shell\": \"{}\",",
            state.active_shell.as_str()
        ),
        format!(
            "  \"pipeline\": \"{cap} -> {enc} -> {dec}\" (zero_copy={}),",
            state.stream_info.zero_copy
        ),
        format!(
            "  \"video\": \"{}x{} @ {:.1} fps ({} kbps)\",",
            snap.telemetry.width,
            snap.telemetry.height,
            snap.telemetry.fps,
            snap.telemetry.video_bitrate_kbps
        ),
        format!(
            "  \"rtt_ms\": {:.1}, \"decode_ms\": {:.1}, \"loss_pct\": {:.2},",
            snap.telemetry.rtt_ms, snap.telemetry.decode_ms, snap.telemetry.packet_loss_pct
        ),
        format!("  \"clipboard\": \"{clip_status}\", \"tokens\": \"[redacted]\""),
        "}".to_owned(),
    ];

    let line_h = 18.0_f32;
    let max_lines = ((box_h - 16.0) / line_h).floor().max(1.0) as usize;
    for (idx, line) in lines.iter().take(max_lines).enumerate() {
        let lr = [
            code_rect[0] + 12.0,
            code_rect[1] + 8.0 + (idx as f32) * line_h,
            (code_rect[2] - 24.0).max(0.0),
            line_h,
        ];
        let fitted = fit_text_face(Face::Mono, line, lr[2], 12.0);
        let _ = canvas.text_clipped_face(
            lr,
            12.0,
            Face::Mono,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
    }

    let btn_y = box_y + box_h + gap;
    let btn_w = clamp_f32(body[2], 132.0, 204.0);
    draw_button(
        canvas,
        palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: "modal:action:export_diag",
            role: ElementRole::Button,
            label: "Export JSON",
            icon: Some(icons::ui::TERMINAL),
            rect: [body[0], btn_y, btn_w, btn_h],
            focused: focused_id == Some("modal:action:export_diag"),
            active: false,
            primary: true,
        },
    );
}

/// Content descriptor for the shared elevated modal action card.
struct ActionCardContent<'a> {
    kicker: &'a str,
    status_badge: &'a str,
    status_tint: Color,
    icon: &'a str,
    line_one: &'a str,
    line_two: &'a str,
    action_id: &'a str,
    action_label: &'a str,
}

/// Renders an elevated modal summary card with status pill, two summary lines, and one primary
/// action button.
fn draw_action_card_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
    content: ActionCardContent<'_>,
) {
    let shell = state.active_shell;
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let fill_top = if state.theme_dark {
        surface_2.lerp(Color::WHITE, 0.05)
    } else {
        Color::WHITE.lerp(surface_2, 0.72)
    };
    let info_h = (body[3] - btn_h - 12.0).max(52.0);
    let info_rect = [body[0], body[1], body[2], info_h];

    draw_elevated_panel(
        canvas,
        shell,
        info_rect,
        PanelStyle {
            radius: if shell == UiShellId::Vector01 {
                5.0
            } else {
                11.0
            },
            fill_top,
            fill_bot: surface_2,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: 24,
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 72 } else { 28 }),
            accent_bar: Some(content.status_tint),
        },
    );

    let mut text_y = body[1] + 10.0;
    let pad_x = 12.0_f32;
    let inner_w = (body[2] - pad_x * 2.0).max(0.0);

    if info_h >= 82.0 {
        let badge_h = 20.0_f32;
        let badge_w = badge_pill_width(canvas, content.status_badge, badge_h).min(inner_w * 0.45);
        let kicker_w = (inner_w - badge_w - 8.0).max(40.0);
        ui_kit::section_kicker(
            canvas,
            [body[0] + pad_x, text_y, kicker_w, badge_h],
            content.kicker,
            None,
            palette.text_muted,
        );
        let (bfg, bbg, bborder) = tinted_badge_colors(content.status_tint, surface_2, palette);
        ui_kit::badge_pill(
            canvas,
            [
                body[0] + body[2] - pad_x - badge_w,
                text_y,
                badge_w,
                badge_h,
            ],
            content.status_badge,
            bfg,
            bbg,
            bborder,
        );
        text_y += badge_h + 10.0;
    }

    let l1 = fit_text_face(Face::Bold, content.line_one, inner_w, 13.0);
    let _ = canvas.text_clipped_face(
        [body[0] + pad_x, text_y, inner_w, 20.0],
        13.0,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &l1,
    );
    text_y += 24.0;

    if text_y + 18.0 <= body[1] + info_h - 6.0 {
        let l2 = fit_text(content.line_two, inner_w, 12.0);
        let _ = canvas.text_clipped_face(
            [body[0] + pad_x, text_y, inner_w, 18.0],
            12.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &l2,
        );
    }

    let btn_y = body[1] + info_h + 12.0;
    let btn_w = clamp_f32(body[2], 136.0, 210.0);
    draw_button(
        canvas,
        palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: content.action_id,
            role: ElementRole::Button,
            label: content.action_label,
            icon: Some(content.icon),
            rect: [body[0], btn_y, btn_w, btn_h],
            focused: focused_id == Some(content.action_id),
            active: false,
            primary: true,
        },
    );
}

/// Formats a byte count into a concise human-readable file size string.
fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:.1} GB", (bytes as f64) / (GB as f64))
    } else if bytes >= MB {
        format!("{:.1} MB", (bytes as f64) / (MB as f64))
    } else if bytes >= KB {
        format!("{:.1} KB", (bytes as f64) / (KB as f64))
    } else {
        format!("{bytes} B")
    }
}

/// Renders the live remote file manager modal backed by [`UiState::files`].
fn draw_files_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let flags = state.renderable();
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 8.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);

    // Current directory path bar.
    let path_label = if state.files.cwd.is_empty() {
        "/"
    } else {
        state.files.cwd.as_str()
    };
    let path_h = 20.0_f32;
    ui_kit::section_kicker(
        canvas,
        [body[0], body[1], body[2], path_h],
        "REMOTE DIRECTORY",
        Some((path_label, palette.text_secondary)),
        palette.text_muted,
    );

    // Top action row: Parent Dir (when not root), Upload (when permitted), Refresh.
    let toolbar_y = body[1] + path_h + 6.0;
    let can_up = !state.files.cwd.is_empty() && state.files.cwd != "/";
    let mut actions: Vec<(&str, &str, &str, bool)> = Vec::new();
    if can_up {
        actions.push(("files:up", "Up", icons::ui::ARROW_LEFT, false));
    }
    if flags.file_upload {
        actions.push(("files:upload", "Upload", icons::ui::FOLDER, true));
    }
    actions.push(("files:open", "Refresh", icons::ui::REPEAT, false));

    let count = actions.len().max(1);
    let action_w = ((body[2] - gap * ((count - 1) as f32)) / (count as f32)).max(60.0);
    for (idx, (id, label, icon, primary)) in actions.into_iter().enumerate() {
        let bx = body[0] + (idx as f32) * (action_w + gap);
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id,
                role: ElementRole::Button,
                label,
                icon: Some(icon),
                rect: [bx, toolbar_y, action_w, btn_h],
                focused: focused_id == Some(id),
                active: state.hovered_id.as_deref() == Some(id),
                primary,
            },
        );
    }

    let list_y = toolbar_y + btn_h + gap;
    let list_h = (body[1] + body[3] - list_y).max(0.0);
    if list_h < 24.0 {
        return;
    }

    if state.files.loading {
        let msg = fit_text("Loading directory...", body[2], 13.0);
        let _ = canvas.text_clipped_face(
            [body[0], list_y + 4.0, body[2], 22.0],
            13.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    if let Some(err) = &state.files.error {
        let msg = fit_text(err, body[2], 13.0);
        let _ = canvas.text_clipped_face(
            [body[0], list_y + 4.0, body[2], 22.0],
            13.0,
            Face::Bold,
            palette.danger,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    if state.files.entries.is_empty() {
        let msg = fit_text("No files in this directory.", body[2], 13.0);
        let _ = canvas.text_clipped_face(
            [body[0], list_y + 4.0, body[2], 22.0],
            13.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let row_h = if metrics.touch { 48.0 } else { 36.0 };
    let max_rows = ((list_h + gap) / (row_h + gap)).floor().max(0.0) as usize;
    let row_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        9.0
    };

    for (idx, entry) in state.files.entries.iter().take(max_rows).enumerate() {
        let y = list_y + (idx as f32) * (row_h + gap);
        let rect = [body[0], y, body[2], row_h];
        let action_id = if entry.is_dir {
            format!("files:cd:{}", entry.path)
        } else {
            format!("files:download:{}", entry.path)
        };
        let interactive = entry.is_dir || flags.file_download;
        let is_focused = focused_id == Some(action_id.as_str());
        let is_hovered = state.hovered_id.as_deref() == Some(action_id.as_str());
        let bg = if is_focused || is_hovered {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let ink = contrast_ink(bg, palette);
        if is_focused {
            canvas.focus_glow(rect, row_radius, 8.0, palette.focus_halo.with_alpha(138));
        }
        draw_elevated_panel(
            canvas,
            shell,
            rect,
            PanelStyle {
                radius: row_radius,
                fill_top: bg.lerp(Color::WHITE, if state.theme_dark { 0.05 } else { 0.25 }),
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: 18,
                shadow: Color::TRANSPARENT,
                accent_bar: if entry.is_dir {
                    Some(palette.accent)
                } else {
                    None
                },
            },
        );
        if interactive {
            canvas.tag_element(
                &action_id,
                ElementRole::ListItem,
                &entry.name,
                rect,
                is_focused,
                true,
                Some(ink),
                Some(bg),
            );
        }
        let icon = if entry.is_dir {
            icons::ui::FOLDER
        } else {
            icons::ui::LIST
        };
        canvas.icon(
            [rect[0] + 10.0, rect[1] + (row_h - 15.0) * 0.5, 15.0, 15.0],
            15.0,
            icon,
            if entry.is_dir { palette.accent } else { ink },
        );

        let meta = if entry.is_dir {
            "DIR".to_owned()
        } else {
            entry.size.map_or_else(String::new, format_bytes)
        };
        let meta_w = if rect[2] >= 260.0 && !meta.is_empty() {
            72.0
        } else {
            0.0
        };
        let name_w = (rect[2] - 38.0 - meta_w).max(24.0);
        let fitted_name = fit_text_face(Face::Regular, &entry.name, name_w, 12.5);
        let _ = canvas.text_clipped_face(
            [rect[0] + 32.0, rect[1] + 4.0, name_w, row_h - 8.0],
            12.5,
            Face::Regular,
            ink,
            TextAlign::Left,
            &fitted_name,
        );
        if meta_w > 0.0 {
            let fitted_meta = fit_text_face(Face::Mono, &meta, meta_w, 11.0);
            let _ = canvas.text_clipped_face(
                [
                    rect[0] + rect[2] - meta_w - 10.0,
                    rect[1] + 4.0,
                    meta_w,
                    row_h - 8.0,
                ],
                11.0,
                Face::Mono,
                palette.text_muted,
                TextAlign::Right,
                &fitted_meta,
            );
        }
    }
}

/// Renders the live remote applications catalog modal backed by [`UiState::apps`].
fn draw_apps_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h: f32 = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 8.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);

    let count_tag = format!("{} APPS", state.apps.entries.len());
    let kicker_h = 20.0_f32;
    ui_kit::section_kicker(
        canvas,
        [body[0], body[1], body[2], kicker_h],
        "SERVER APPLICATIONS",
        Some((&count_tag, palette.text_secondary)),
        palette.text_muted,
    );

    let toolbar_y = body[1] + kicker_h + 6.0;
    let refresh_w = clamp_f32(body[2], 120.0, 172.0);
    draw_button(
        canvas,
        palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: "apps:refresh",
            role: ElementRole::Button,
            label: "Refresh Catalog",
            icon: Some(icons::ui::REPEAT),
            rect: [body[0], toolbar_y, refresh_w, btn_h],
            focused: focused_id == Some("apps:refresh"),
            active: state.hovered_id.as_deref() == Some("apps:refresh"),
            primary: true,
        },
    );

    let list_y = toolbar_y + btn_h + gap;
    let list_h = (body[1] + body[3] - list_y).max(0.0);
    if list_h < 24.0 {
        return;
    }

    if state.apps.loading {
        let msg = fit_text("Loading server applications...", body[2], 13.0);
        let _ = canvas.text_clipped_face(
            [body[0], list_y + 4.0, body[2], 22.0],
            13.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let visible: Vec<_> = state
        .apps
        .entries
        .iter()
        .filter(|app| {
            state.apps.category_filter.is_empty()
                || app
                    .category
                    .eq_ignore_ascii_case(&state.apps.category_filter)
        })
        .collect();

    if visible.is_empty() {
        let msg = fit_text(
            "No remote applications advertised by server.",
            body[2],
            13.0,
        );
        let _ = canvas.text_clipped_face(
            [body[0], list_y + 4.0, body[2], 22.0],
            13.0,
            Face::Regular,
            palette.text_muted,
            TextAlign::Left,
            &msg,
        );
        return;
    }

    let row_h = if metrics.touch { 52.0 } else { 46.0 };
    let max_rows = ((list_h + gap) / (row_h + gap)).floor().max(0.0) as usize;
    let row_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };

    for (idx, app) in visible.into_iter().take(max_rows).enumerate() {
        let y = list_y + (idx as f32) * (row_h + gap);
        let rect = [body[0], y, body[2], row_h];
        let (action_id, action_label) = if let Some(job_id) = &app.running_job {
            (format!("apps:cancel:{job_id}"), "Cancel")
        } else if app.installed {
            (format!("apps:launch:{}", app.name), "Launch")
        } else {
            (format!("apps:install:{}", app.name), "Install")
        };
        let is_focused = focused_id == Some(action_id.as_str());
        let is_hovered = state.hovered_id.as_deref() == Some(action_id.as_str());
        let bg = if is_focused || is_hovered {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.focus_glow(rect, row_radius, 8.0, palette.focus_halo.with_alpha(140));
        }
        draw_elevated_panel(
            canvas,
            shell,
            rect,
            PanelStyle {
                radius: row_radius,
                fill_top: bg.lerp(Color::WHITE, if state.theme_dark { 0.05 } else { 0.25 }),
                fill_bot: bg,
                border: if is_focused {
                    palette.focus_halo
                } else if app.installed {
                    palette.border_strong
                } else {
                    palette.border_subtle
                },
                border_width: if is_focused { 2.0 } else { 1.0 },
                specular_alpha: 20,
                shadow: Color::TRANSPARENT,
                accent_bar: Some(if app.installed {
                    palette.success
                } else {
                    palette.accent
                }),
            },
        );
        let title = if app.full_name.is_empty() {
            app.name.as_str()
        } else {
            app.full_name.as_str()
        };
        canvas.tag_element(
            &action_id,
            ElementRole::ListItem,
            title,
            rect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );

        let badge_h = 20.0_f32;
        let badge_w = clamp_f32(badge_pill_width(canvas, action_label, badge_h), 58.0, 96.0);
        let text_w = (rect[2] - badge_w - 28.0).max(40.0);
        let fitted_title = fit_text_face(Face::Bold, title, text_w, 13.0);
        let _ = canvas.text_clipped_face(
            [rect[0] + 12.0, rect[1] + 5.0, text_w, 18.0],
            13.0,
            Face::Bold,
            ink,
            TextAlign::Left,
            &fitted_title,
        );
        let desc = if app.description.is_empty() {
            app.category.as_str()
        } else {
            app.description.as_str()
        };
        let fitted_desc = fit_text(desc, text_w, 11.0);
        let _ = canvas.text_clipped_face(
            [rect[0] + 12.0, rect[1] + 24.0, text_w, 16.0],
            11.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_desc,
        );
        let (bfg, bbg, bborder) = tinted_badge_colors(
            if app.running_job.is_some() {
                palette.warning
            } else if app.installed {
                palette.success
            } else {
                palette.accent
            },
            bg,
            palette,
        );
        ui_kit::badge_pill(
            canvas,
            [
                rect[0] + rect[2] - badge_w - 10.0,
                rect[1] + (row_h - badge_h) * 0.5,
                badge_w,
                badge_h,
            ],
            action_label,
            bfg,
            bbg,
            bborder,
        );
    }
}

/// Renders the universal draggable floating telemetry overlay across all four shells.
pub fn draw_stats_overlay(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let mode = state.stats_overlay.mode;
    if mode == StatsOverlayMode::Off {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }
    let snap = &state.snapshot.telemetry;
    let latest = state.telemetry.latest().copied().unwrap_or_default();

    let avail_w = (safe[2] - 16.0).max(40.0).min(safe[2]);
    let avail_h = (safe[3] - 16.0).max(40.0).min(safe[3]);
    let (w, h) = match mode {
        StatsOverlayMode::Off => return,
        StatsOverlayMode::CompactStrip => {
            let strip_h: f32 = if metrics.touch { 44.0 } else { 34.0 };
            let strip_w = clamp_f32(avail_w, 240.0_f32.min(avail_w), 480.0);
            (strip_w, strip_h.min(safe[3]))
        }
        StatsOverlayMode::FullPanel => {
            let panel_w = clamp_f32(avail_w, 260.0_f32.min(avail_w), 396.0);
            let panel_h = clamp_f32(avail_h, 180.0_f32.min(avail_h), 276.0);
            (panel_w, panel_h)
        }
    };

    let max_x = (safe[0] + safe[2] - w).max(safe[0]);
    let max_y = (safe[1] + safe[3] - h).max(safe[1]);
    let x = clamp_f32(
        safe[0] + clamp_f32(state.stats_overlay.x_frac, 0.0, 1.0) * safe[2],
        safe[0],
        max_x,
    );
    let y = clamp_f32(
        safe[1] + clamp_f32(state.stats_overlay.y_frac, 0.0, 1.0) * safe[3],
        safe[1],
        max_y,
    );
    let rect = [x, y, w, h];

    let panel_bot = palette.surface_1.blend_over(palette.bg_canvas);
    let panel_top = if state.theme_dark {
        palette
            .surface_2
            .blend_over(palette.bg_canvas)
            .lerp(panel_bot, 0.35)
    } else {
        Color::WHITE.lerp(panel_bot, 0.65)
    };
    let radius = match (shell, mode) {
        (UiShellId::Vector01, _) => 6.0,
        (_, StatsOverlayMode::CompactStrip) => h * 0.5,
        _ => 14.0,
    };

    canvas.begin_region(RegionKind::Osd, "stats_overlay", rect);
    draw_elevated_panel(
        canvas,
        shell,
        rect,
        PanelStyle {
            radius,
            fill_top: panel_top,
            fill_bot: panel_bot,
            border: palette.border_strong,
            border_width: 1.0,
            specular_alpha: if state.theme_dark { 40 } else { 88 },
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 156 } else { 64 }),
            accent_bar: None,
        },
    );

    let ctl_sz = if metrics.touch { 44.0 } else { 26.0 };
    let pad = if metrics.touch { 0.0 } else { 4.0 };
    let close_rect = [
        x + w - pad - ctl_sz,
        y + (if mode == StatsOverlayMode::CompactStrip {
            (h - ctl_sz) * 0.5
        } else {
            pad
        }),
        ctl_sz,
        ctl_sz,
    ];
    let expand_rect = [close_rect[0] - ctl_sz - 4.0, close_rect[1], ctl_sz, ctl_sz];
    let drag_w = (expand_rect[0] - x - 4.0).max(48.0);
    let header_h = if mode == StatsOverlayMode::CompactStrip {
        h
    } else {
        ctl_sz + pad * 2.0
    };
    let drag_rect = [x, y, drag_w, header_h];

    let drag_focused = focused_id == Some("stats_overlay:drag");
    canvas.tag_element(
        "stats_overlay:drag",
        ElementRole::Button,
        "Drag telemetry overlay",
        drag_rect,
        drag_focused,
        true,
        Some(palette.text_primary),
        Some(panel_bot),
    );

    let mbps = (snap.video_bitrate_kbps as f32) / 1000.0;
    let enc_short = if state.stream_info.encoder_name.is_empty() {
        match state.snapshot.transport {
            TransportKind::WebRtc => "RTC",
            TransportKind::WebSockets => "WS",
        }
    } else {
        state.stream_info.encoder_name.as_str()
    };

    if mode == StatsOverlayMode::CompactStrip {
        canvas.icon(
            [x + 10.0, y + (h - 14.0) * 0.5, 14.0, 14.0],
            14.0,
            icons::ui::ACTIVITY,
            palette.accent,
        );
        let summary = format!(
            "{:.0} FPS | {:.1} Mbps | {:.0} ms | {} | CPU {:.0}% GPU {:.0}%",
            snap.fps, mbps, snap.rtt_ms, enc_short, latest.cpu_pct, latest.gpu_pct
        );
        let text_w = (drag_w - 32.0).max(24.0);
        let fitted = fit_text_face(Face::MonoBold, &summary, text_w, 11.5);
        let _ = canvas.text_clipped_face(
            [x + 28.0, y + 4.0, text_w, h - 8.0],
            11.5,
            Face::MonoBold,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
    } else {
        canvas.icon(
            [x + 10.0, y + (header_h - 14.0) * 0.5, 14.0, 14.0],
            14.0,
            icons::ui::ACTIVITY,
            palette.accent,
        );
        let title_w = (drag_w - 30.0).max(24.0);
        let fitted = fit_text_face(Face::MonoBold, "LIVE TELEMETRY", title_w, 11.5);
        let _ = canvas.text_clipped_face(
            [x + 28.0, y + 4.0, title_w, header_h - 8.0],
            11.5,
            Face::MonoBold,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
        canvas.hairline_h(
            x + 10.0,
            y + header_h,
            (w - 20.0).max(0.0),
            palette.border_subtle,
        );

        let inner_x = x + 10.0;
        let inner_w = (w - 20.0).max(40.0);
        let mut cy = y + header_h + 8.0;

        // Dual sparkline row: FPS + RTT.
        let chart_h = 56.0_f32.min((y + h - cy - 96.0).max(32.0));
        let chart_gap = 8.0_f32;
        let chart_w = (inner_w - chart_gap) * 0.5;
        let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);

        let fps_box = [inner_x, cy, chart_w, chart_h];
        let rtt_box = [inner_x + chart_w + chart_gap, cy, chart_w, chart_h];
        for (cbox, label, val_str, series, max_v, col) in [
            (
                fps_box,
                "FPS",
                format!("{:.0}", snap.fps),
                state.telemetry.fps_series(),
                120.0_f32,
                palette.success,
            ),
            (
                rtt_box,
                "RTT",
                format!("{:.1} ms", snap.rtt_ms),
                state.telemetry.latency_series(),
                60.0_f32,
                palette.accent,
            ),
        ] {
            canvas.rounded_rect(cbox, 8.0, surface_2);
            canvas.outline(cbox, 8.0, 1.0, palette.border_subtle);
            let _ = canvas.text_clipped_face(
                [cbox[0] + 6.0, cbox[1] + 3.0, cbox[2] * 0.45, 14.0],
                10.0,
                Face::Mono,
                palette.text_muted,
                TextAlign::Left,
                label,
            );
            let _ = canvas.text_clipped_face(
                [
                    cbox[0] + cbox[2] * 0.45,
                    cbox[1] + 3.0,
                    cbox[2] * 0.55 - 6.0,
                    14.0,
                ],
                10.5,
                Face::MonoBold,
                col,
                TextAlign::Right,
                &val_str,
            );
            let graph_rect = [
                cbox[0] + 4.0,
                cbox[1] + 19.0,
                (cbox[2] - 8.0).max(8.0),
                (cbox[3] - 23.0).max(8.0),
            ];
            let peak = series.iter().copied().fold(max_v, f32::max).max(1.0);
            canvas.area_sparkline(graph_rect, &series, peak, col, col.with_alpha(90));
        }
        cy += chart_h + 8.0;

        // 5-stage pipeline latency waterfall bar.
        let stages = state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms.max(0.0)).sum();
        let wf_tag = format!("{total_ms:.1} ms");
        ui_kit::section_kicker(
            canvas,
            [inner_x, cy, inner_w, 15.0],
            "PIPELINE WATERFALL",
            Some((&wf_tag, palette.text_secondary)),
            palette.text_muted,
        );
        cy += 17.0;
        ui_kit::stacked_waterfall_bar(
            canvas,
            [inner_x, cy, inner_w, 10.0],
            &[
                (stages[0].duration_ms, palette.focus_halo),
                (stages[1].duration_ms, palette.accent),
                (stages[2].duration_ms, palette.warning),
                (stages[3].duration_ms, palette.success),
                (stages[4].duration_ms, palette.text_secondary),
            ],
            5.0,
        );
        cy += 16.0;

        // Real pipeline encoder/capture/decoder line.
        let cap_label = if state.stream_info.capture.is_empty() {
            "capture"
        } else {
            state.stream_info.capture.as_str()
        };
        let dec_label = if state.stream_info.decoder_name.is_empty() {
            "decoder"
        } else {
            state.stream_info.decoder_name.as_str()
        };
        let pipe_str = format!(
            "{cap_label} -> {enc_short} -> {dec_label}{}",
            if state.stream_info.zero_copy {
                " [0-COPY]"
            } else {
                ""
            }
        );
        let fitted_pipe = fit_text_face(Face::Mono, &pipe_str, inner_w, 10.5);
        let _ = canvas.text_clipped_face(
            [inner_x, cy, inner_w, 15.0],
            10.5,
            Face::Mono,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_pipe,
        );
        cy += 18.0;

        // Host CPU / GPU / RAM utilization bars.
        let bar_gap = 6.0_f32;
        let bar_w = (inner_w - bar_gap * 2.0) / 3.0;
        let bar_h = clamp_f32(y + h - cy - 8.0, 24.0, 38.0);
        for (idx, (lbl, pct, col)) in [
            ("CPU", latest.cpu_pct, palette.focus_halo),
            ("GPU", latest.gpu_pct, palette.accent),
            ("RAM", latest.mem_pct, palette.success),
        ]
        .into_iter()
        .enumerate()
        {
            let bx = inner_x + (idx as f32) * (bar_w + bar_gap);
            canvas.rounded_rect([bx, cy, bar_w, bar_h], 6.0, surface_2);
            let pct_clamped = clamp_f32(pct, 0.0, 100.0);
            let txt = format!("{lbl} {pct_clamped:.0}%");
            let fitted_txt = fit_text_face(Face::MonoBold, &txt, (bar_w - 8.0).max(0.0), 10.0);
            let _ = canvas.text_clipped_face(
                [bx + 4.0, cy + 3.0, (bar_w - 8.0).max(0.0), 14.0],
                10.0,
                Face::MonoBold,
                palette.text_primary,
                TextAlign::Left,
                &fitted_txt,
            );
            let track = [bx + 4.0, cy + bar_h - 9.0, (bar_w - 8.0).max(4.0), 5.0];
            canvas.rounded_rect(track, 2.5, palette.surface_3);
            let fw = clamp_f32(track[2] * (pct_clamped / 100.0), 0.0, track[2]);
            if fw > 1.0 {
                canvas.rounded_rect([track[0], track[1], fw, track[3]], 2.5, col);
            }
        }
    }

    // Expand/collapse and close icon buttons.
    let expand_icon = if mode == StatsOverlayMode::CompactStrip {
        icons::ui::FULLSCREEN
    } else {
        icons::ui::EXIT_FULLSCREEN
    };
    for (id, label, icon, brect) in [
        (
            "stats_overlay:expand",
            "Toggle stats detail",
            expand_icon,
            expand_rect,
        ),
        (
            "stats_overlay:close",
            "Close stats overlay",
            icons::ui::CLOSE,
            close_rect,
        ),
    ] {
        let is_focused = focused_id == Some(id);
        let is_hovered = state.hovered_id.as_deref() == Some(id);
        let fill = if is_focused || is_hovered {
            palette.accent_soft.blend_over(panel_bot)
        } else {
            palette.surface_2.blend_over(palette.bg_canvas)
        };
        let ink = contrast_ink(fill, &palette);
        let br = if shell == UiShellId::Vector01 {
            4.0
        } else {
            7.0
        };
        if is_focused {
            canvas.focus_glow(brect, br, 6.0, palette.focus_halo.with_alpha(132));
        }
        canvas.rounded_rect(brect, br, fill);
        canvas.outline(
            brect,
            br,
            1.0,
            if is_focused {
                palette.focus_halo
            } else {
                palette.border_subtle
            },
        );
        canvas.tag_element(
            id,
            ElementRole::Button,
            label,
            brect,
            is_focused,
            true,
            Some(ink),
            Some(fill),
        );
        canvas.icon(brect, 13.0, icon, ink);
    }

    canvas.end_region();
}

/// Renders the open floating dropdown popover anchored inside safe-area insets.
pub fn draw_dropdown(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let Some(dd) = &state.open_dropdown else {
        return;
    };

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }
    let row_h = if metrics.touch { 46.0 } else { 34.0 };
    let header_h = 28.0_f32;
    let pad = 8.0_f32;
    let gap = 4.0_f32;

    let max_visible = dd.options.len().clamp(1, 8);
    let list_h = (max_visible as f32) * row_h + ((max_visible.saturating_sub(1)) as f32) * gap;
    let pop_w = clamp_f32(dd.anchor[2], 180.0, 280.0).min((safe[2] - 16.0).max(40.0).min(safe[2]));
    let pop_h = (header_h + pad * 2.0 + list_h + 4.0).min((safe[3] - 16.0).max(40.0).min(safe[3]));

    let slide_offset = (1.0 - clamp_f32(state.motion.dropdown_spring.current, 0.0, 1.0)) * 8.0;
    let mut x = if dd.anchor[2] > 0.0 {
        dd.anchor[0]
    } else {
        safe[0] + (safe[2] - pop_w) * 0.5
    };
    let below_y = dd.anchor[1] + dd.anchor[3] + 6.0;
    let mut y = if dd.anchor[3] > 0.0 && below_y + pop_h <= safe[1] + safe[3] - 4.0 {
        below_y
    } else if dd.anchor[3] > 0.0 && dd.anchor[1] - pop_h - 6.0 >= safe[1] + 4.0 {
        dd.anchor[1] - pop_h - 6.0
    } else {
        safe[1] + (safe[3] - pop_h) * 0.5
    };
    x = clamp_f32(
        x,
        safe[0] + 4.0,
        (safe[0] + safe[2] - pop_w - 4.0).max(safe[0] + 4.0),
    );
    y = clamp_f32(
        y + slide_offset,
        safe[1] + 4.0,
        (safe[1] + safe[3] - pop_h - 4.0).max(safe[1] + 4.0),
    );
    let pop_rect = [x, y, pop_w, pop_h];

    let panel_bot = palette.surface_1.blend_over(palette.bg_canvas);
    let panel_top = if state.theme_dark {
        palette
            .surface_2
            .blend_over(palette.bg_canvas)
            .lerp(panel_bot, 0.35)
    } else {
        Color::WHITE.lerp(panel_bot, 0.65)
    };
    let radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        12.0
    };

    canvas.begin_region(RegionKind::Modal, "dropdown", pop_rect);
    draw_elevated_panel(
        canvas,
        shell,
        pop_rect,
        PanelStyle {
            radius,
            fill_top: panel_top,
            fill_bot: panel_bot,
            border: palette.border_strong,
            border_width: 1.25,
            specular_alpha: if state.theme_dark { 46 } else { 96 },
            shadow: Color::rgba(0, 0, 0, if state.theme_dark { 188 } else { 78 }),
            accent_bar: None,
        },
    );

    let title_fitted = fit_text_face(Face::MonoBold, &dd.title, pop_w - pad * 2.0, 11.0);
    let _ = canvas.text_clipped_face(
        [x + pad, y + 6.0, pop_w - pad * 2.0, 18.0],
        11.0,
        Face::MonoBold,
        palette.text_muted,
        TextAlign::Left,
        &title_fitted,
    );
    canvas.hairline_h(
        x + pad,
        y + header_h,
        (pop_w - pad * 2.0).max(0.0),
        palette.border_subtle,
    );

    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let item_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        8.0
    };
    let mut cy = y + header_h + 6.0;
    for opt in dd.options.iter().take(max_visible) {
        if cy + row_h > y + pop_h - 4.0 {
            break;
        }
        let item_rect = [x + pad, cy, pop_w - pad * 2.0, row_h];
        let item_id = format!("dropdown:pick:{}:{}", dd.setting_key, opt.value);
        let is_selected = opt.value == dd.selected;
        let is_focused = focused_id == Some(item_id.as_str());
        let is_hovered = state.hovered_id.as_deref() == Some(item_id.as_str());

        let bg = if is_selected || is_focused || is_hovered {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let ink = if opt.disabled {
            palette.text_muted
        } else {
            contrast_ink(bg, &palette)
        };

        if is_focused {
            canvas.focus_glow(
                item_rect,
                item_radius,
                7.0,
                palette.focus_halo.with_alpha(138),
            );
        }
        canvas.rounded_rect(item_rect, item_radius, bg);
        if is_focused || is_selected {
            canvas.outline(
                item_rect,
                item_radius,
                if is_focused { 1.75 } else { 1.0 },
                if is_focused {
                    palette.focus_halo
                } else {
                    palette.accent
                },
            );
        }
        canvas.tag_element(
            &item_id,
            ElementRole::ListItem,
            &opt.label,
            item_rect,
            is_focused,
            !opt.disabled,
            Some(ink),
            Some(bg),
        );

        let check_w = 18.0_f32;
        if is_selected {
            canvas.icon(
                [
                    item_rect[0] + 8.0,
                    item_rect[1] + (row_h - 14.0) * 0.5,
                    14.0,
                    14.0,
                ],
                14.0,
                icons::ui::CHECK,
                palette.accent,
            );
        }
        let detail_w = opt.detail.as_ref().map_or(0.0, |_| 58.0);
        let label_w = (item_rect[2] - check_w - detail_w - 18.0).max(24.0);
        let face = if is_selected || is_focused {
            Face::Bold
        } else {
            Face::Regular
        };
        let fitted_lbl = fit_text_face(face, &opt.label, label_w, 12.5);
        let _ = canvas.text_clipped_face(
            [
                item_rect[0] + 8.0 + check_w,
                item_rect[1] + 4.0,
                label_w,
                row_h - 8.0,
            ],
            12.5,
            face,
            ink,
            TextAlign::Left,
            &fitted_lbl,
        );
        if let Some(detail) = &opt.detail {
            let fitted_det = fit_text_face(Face::Mono, detail, detail_w, 10.5);
            let _ = canvas.text_clipped_face(
                [
                    item_rect[0] + item_rect[2] - detail_w - 8.0,
                    item_rect[1] + 4.0,
                    detail_w,
                    row_h - 8.0,
                ],
                10.5,
                Face::Mono,
                palette.text_muted,
                TextAlign::Right,
                &fitted_det,
            );
        }
        cy += row_h + gap;
    }

    canvas.end_region();
}

/// Renders the four-way directional secondary display (`#display2`) placement picker overlay.
pub fn draw_screen_placement(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    if !state.screen_placement.open {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }
    let scrim = if state.theme_dark {
        Color::rgba(4, 6, 14, 152)
    } else {
        Color::rgba(12, 16, 28, 112)
    };
    canvas.fill_rect(metrics.viewport_rect(), scrim);
    canvas.begin_region(RegionKind::Modal, "screen_placement", safe);

    let pad = 16.0_f32;
    let btn_w = 136.0_f32.min((safe[2] - pad * 2.0) * 0.42).max(88.0);
    let btn_h = 52.0_f32;
    let cx = safe[0] + safe[2] * 0.5;
    let cy = safe[1] + safe[3] * 0.5;

    let dirs = [
        (
            0_usize,
            "display2:launch:up",
            "Up",
            [cx - btn_w * 0.5, safe[1] + pad, btn_w, btn_h],
        ),
        (
            1_usize,
            "display2:launch:down",
            "Down",
            [
                cx - btn_w * 0.5,
                safe[1] + safe[3] - pad - btn_h,
                btn_w,
                btn_h,
            ],
        ),
        (
            2_usize,
            "display2:launch:left",
            "Left",
            [safe[0] + pad, cy - btn_h * 0.5, btn_w, btn_h],
        ),
        (
            3_usize,
            "display2:launch:right",
            "Right",
            [
                safe[0] + safe[2] - pad - btn_w,
                cy - btn_h * 0.5,
                btn_w,
                btn_h,
            ],
        ),
    ];

    for (idx, id, label, rect) in dirs {
        if !state.screen_placement.available_sides[idx] {
            continue;
        }
        draw_button(
            canvas,
            &palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id,
                role: ElementRole::Button,
                label,
                icon: Some(icons::ui::MONITOR),
                rect,
                focused: focused_id == Some(id),
                active: state.hovered_id.as_deref() == Some(id),
                primary: true,
            },
        );
    }

    // Center cancel button inside the placement frame.
    let cancel_w = 132.0_f32.min((safe[2] - btn_w * 2.0 - pad * 4.0).max(96.0));
    let cancel_rect = [cx - cancel_w * 0.5, cy - 24.0, cancel_w, 48.0];
    draw_button(
        canvas,
        &palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: "display2:close",
            role: ElementRole::Button,
            label: "Cancel",
            icon: Some(icons::ui::CLOSE),
            rect: cancel_rect,
            focused: focused_id == Some("display2:close"),
            active: state.hovered_id.as_deref() == Some("display2:close"),
            primary: false,
        },
    );

    canvas.end_region();
}

/// Helper trait for clamping subtraction cleanly on `f32`.
trait SubSatMin {
    fn sub_sat_min(self, rhs: f32) -> f32;
}

impl SubSatMin for f32 {
    fn sub_sat_min(self, rhs: f32) -> f32 {
        (self - rhs).max(0.0)
    }
}

/// Draws the transient toast stack inside safe-area insets using elevated glass pills, severity
/// Phosphor icons, and crisp typography.
pub fn draw_toasts(canvas: &mut Canvas, state: &UiState, metrics: &DisplayMetrics) {
    if state.toasts.is_empty() {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }
    let margin = 12.0_f32;
    let max_toast_w = (safe[2] - margin * 2.0).max(40.0).min(safe[2]);
    let toast_w = clamp_f32(max_toast_w, 160.0_f32.min(max_toast_w), 340.0);
    let toast_h = 36.0_f32;
    let gap = 6.0_f32;
    let count = state.toasts.len().min(3);
    let stack_h = (count as f32) * toast_h + ((count.saturating_sub(1)) as f32) * gap;

    let x = if metrics.is_compact() {
        safe[0] + (safe[2] - toast_w) * 0.5
    } else {
        safe[0] + safe[2] - margin - toast_w
    };
    let y_start = (safe[1] + safe[3] - margin - stack_h).max(safe[1] + margin);
    let bg = palette.surface_2.blend_over(palette.bg_canvas);
    let bg_top = if state.theme_dark {
        bg.lerp(Color::WHITE, 0.06)
    } else {
        Color::WHITE.lerp(bg, 0.72)
    };

    canvas.begin_region(RegionKind::Osd, "toasts", [x, y_start, toast_w, stack_h]);

    let start_idx = state.toasts.len().saturating_sub(count);
    for (slot, toast) in state.toasts[start_idx..].iter().enumerate() {
        let ty = y_start + (slot as f32) * (toast_h + gap);
        let rect = [x, ty, toast_w, toast_h];
        let (accent, glyph) = match toast.level {
            ToastLevel::Info => (palette.accent, icons::ui::INFO),
            ToastLevel::Success => (palette.success, icons::ui::CHECK_CIRCLE),
            ToastLevel::Warn => (palette.warning, icons::ui::WARNING),
            ToastLevel::Error => (palette.danger, icons::ui::WARNING),
        };
        let radius = if shell == UiShellId::Vector01 {
            4.0
        } else {
            10.0
        };
        draw_elevated_panel(
            canvas,
            shell,
            rect,
            PanelStyle {
                radius,
                fill_top: bg_top,
                fill_bot: bg,
                border: accent.with_alpha(110),
                border_width: 1.0,
                specular_alpha: if state.theme_dark { 34 } else { 72 },
                shadow: Color::rgba(0, 0, 0, if state.theme_dark { 132 } else { 52 }),
                accent_bar: Some(accent),
            },
        );
        if shell != UiShellId::Vector01 {
            canvas.rounded_rect([x + 3.0, ty + 6.0, 3.0, toast_h - 12.0], 1.5, accent);
        }
        canvas.icon(
            [x + 12.0, ty + (toast_h - 16.0) * 0.5, 16.0, 16.0],
            15.0,
            glyph,
            accent,
        );

        let text_rect = [x + 34.0, ty + 4.0, (toast_w - 44.0).max(0.0), toast_h - 8.0];
        let fitted = fit_text(&toast.message, text_rect[2], 12.0);
        let toast_id = format!("toast:{}", toast.id);
        canvas.tag_element(
            &toast_id,
            ElementRole::Label,
            &toast.message,
            rect,
            false,
            false,
            Some(palette.text_primary),
            Some(bg),
        );
        let _ = canvas.text_clipped_face(
            text_rect,
            12.0,
            Face::Regular,
            palette.text_primary,
            TextAlign::Left,
            &fitted,
        );
    }

    canvas.end_region();
}

/// Builds a live [`DropdownState`] popover for `setting_key` anchored to `anchor_rect`.
fn build_dropdown(setting_key: &str, anchor_rect: [f32; 4], state: &UiState) -> DropdownState {
    let ctx = ConditionalContext {
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    };
    match setting_key {
        "encoder" => {
            let selected = state
                .settings
                .resolve("encoder", &ctx)
                .value
                .as_str()
                .unwrap_or("h264enc")
                .to_owned();
            let options = state
                .allowed_encoders()
                .into_iter()
                .map(|enc| {
                    let label = match enc.as_str() {
                        "h264enc" | "x264enc" => "H.264",
                        "h265enc" => "H.265 / HEVC",
                        "av1enc" => "AV1",
                        "vp9enc" => "VP9",
                        "vp8enc" => "VP8",
                        "jpeg" => "JPEG Stripes",
                        other => other,
                    }
                    .to_owned();
                    DropdownOption {
                        detail: Some(enc.clone()),
                        value: enc,
                        label,
                        disabled: false,
                    }
                })
                .collect();
            DropdownState {
                setting_key: "encoder".to_owned(),
                title: "VIDEO ENCODER".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        "rate_control_mode" => {
            let selected = state
                .settings
                .resolve("rate_control_mode", &ctx)
                .value
                .as_str()
                .unwrap_or("cbr")
                .to_owned();
            let options = state
                .allowed_rate_controls()
                .into_iter()
                .map(|mode| {
                    let label = match mode.as_str() {
                        "cbr" => "CBR (Constant Bitrate)",
                        "crf" => "CRF (Constant Quality)",
                        "vbr" => "VBR (Variable Bitrate)",
                        other => other,
                    }
                    .to_owned();
                    DropdownOption {
                        value: mode,
                        label,
                        detail: None,
                        disabled: false,
                    }
                })
                .collect();
            DropdownState {
                setting_key: "rate_control_mode".to_owned(),
                title: "RATE CONTROL".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        "scaling_dpi" => {
            let selected_dpi = state
                .settings
                .resolve("scaling_dpi", &ctx)
                .value
                .as_u64()
                .unwrap_or(96);
            let options = state
                .allowed_dpi_stops()
                .into_iter()
                .map(|dpi| {
                    let pct = ((f64::from(dpi) / 96.0) * 100.0).round() as u32;
                    DropdownOption {
                        value: dpi.to_string(),
                        label: format!("{pct}%"),
                        detail: Some(format!("{dpi} DPI")),
                        disabled: false,
                    }
                })
                .collect();
            DropdownState {
                setting_key: "scaling_dpi".to_owned(),
                title: "DESKTOP SCALING".to_owned(),
                anchor: anchor_rect,
                options,
                selected: selected_dpi.to_string(),
            }
        }
        "resolution" => {
            let manual = state
                .settings
                .resolve("manual_resolution", &ctx)
                .value
                .as_bool()
                .unwrap_or(false);
            let selected = if manual {
                let mw = state
                    .settings
                    .resolve("manual_width", &ctx)
                    .value
                    .as_u64()
                    .unwrap_or(1920);
                let mh = state
                    .settings
                    .resolve("manual_height", &ctx)
                    .value
                    .as_u64()
                    .unwrap_or(1080);
                format!("{mw}x{mh}")
            } else {
                "auto".to_owned()
            };
            let mut options = vec![DropdownOption {
                value: "auto".to_owned(),
                label: "Match Window".to_owned(),
                detail: Some("AUTO".to_owned()),
                disabled: false,
            }];
            for &preset in RESOLUTION_PRESETS {
                options.push(DropdownOption {
                    value: preset.to_owned(),
                    label: preset.to_owned(),
                    detail: None,
                    disabled: false,
                });
            }
            DropdownState {
                setting_key: "resolution".to_owned(),
                title: "RESOLUTION".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        "webcam_encoder" => {
            let selected = state
                .settings
                .resolve("webcam_encoder", &ctx)
                .value
                .as_str()
                .unwrap_or("auto")
                .to_owned();
            let options = WEBCAM_ENCODER_OPTIONS
                .iter()
                .map(|&enc| DropdownOption {
                    value: enc.to_owned(),
                    label: enc.to_uppercase(),
                    detail: None,
                    disabled: false,
                })
                .collect();
            DropdownState {
                setting_key: "webcam_encoder".to_owned(),
                title: "WEBCAM CODEC".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        "audio_input" => {
            let mut options: Vec<DropdownOption> = state
                .audio_devices
                .inputs
                .iter()
                .map(|dev| DropdownOption {
                    value: dev.id.clone(),
                    label: if dev.label.is_empty() {
                        dev.id.clone()
                    } else {
                        dev.label.clone()
                    },
                    detail: None,
                    disabled: false,
                })
                .collect();
            if options.is_empty() {
                options.push(DropdownOption {
                    value: "default".to_owned(),
                    label: "System Default".to_owned(),
                    detail: None,
                    disabled: false,
                });
            }
            let selected = if state.audio_devices.selected_input.is_empty() {
                "default".to_owned()
            } else {
                state.audio_devices.selected_input.clone()
            };
            DropdownState {
                setting_key: "audio_input".to_owned(),
                title: "AUDIO INPUT".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        "audio_output" => {
            let mut options: Vec<DropdownOption> = state
                .audio_devices
                .outputs
                .iter()
                .map(|dev| DropdownOption {
                    value: dev.id.clone(),
                    label: if dev.label.is_empty() {
                        dev.id.clone()
                    } else {
                        dev.label.clone()
                    },
                    detail: None,
                    disabled: false,
                })
                .collect();
            if options.is_empty() {
                options.push(DropdownOption {
                    value: "default".to_owned(),
                    label: "System Default".to_owned(),
                    detail: None,
                    disabled: false,
                });
            }
            let selected = if state.audio_devices.selected_output.is_empty() {
                "default".to_owned()
            } else {
                state.audio_devices.selected_output.clone()
            };
            DropdownState {
                setting_key: "audio_output".to_owned(),
                title: "AUDIO OUTPUT".to_owned(),
                anchor: anchor_rect,
                options,
                selected,
            }
        }
        other => DropdownState {
            setting_key: other.to_owned(),
            title: other.to_uppercase(),
            anchor: anchor_rect,
            options: Vec::new(),
            selected: String::new(),
        },
    }
}

/// Dispatches a shared semantic UI action identifier against `state` and returns outbound host
/// [`UiCommand`] intents.
pub fn dispatch_action(id: &str, state: &mut UiState) -> Vec<UiCommand> {
    dispatch_action_with_rect(id, [0.0; 4], state)
}

/// Dispatches a shared semantic UI action identifier with its trigger bounding rectangle
/// `anchor_rect` (used to anchor floating dropdown popovers) and returns outbound [`UiCommand`]s.
pub fn dispatch_action_with_rect(
    id: &str,
    anchor_rect: [f32; 4],
    state: &mut UiState,
) -> Vec<UiCommand> {
    let mut cmds = Vec::new();

    match id {
        "activator" | "gesture_pill" | "idle_beacon" | "micro_ticker" | "corner_notch" => {
            state.dashboard_open = true;
            state.motion.open_spring.set_target(1.0);
            state.snapshot.input_ownership = InputOwnership::OsdCaptured;
            cmds.push(UiCommand::SetInputOwnership(InputOwnership::OsdCaptured));
            return cmds;
        }
        "close_dashboard" => {
            state.dashboard_open = false;
            state.drawer_open = false;
            state.modal = ModalKind::None;
            state.open_dropdown = None;
            state.screen_placement.open = false;
            state.motion.open_spring.set_target(0.0);
            state.motion.drawer_spring.set_target(0.0);
            state.motion.modal_spring.set_target(0.0);
            state.motion.dropdown_spring.set_target(0.0);
            if !state.is_in_hub() {
                state.snapshot.input_ownership = InputOwnership::Streaming;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Streaming));
            }
            return cmds;
        }
        "recording:toggle" => {
            if state.recording.available && state.snapshot.capabilities.supports_recording {
                let next = !state.recording.active;
                state.recording.active = next;
                state.snapshot.recording_active = next;
                if next {
                    state.recording.elapsed_secs = 0;
                }
                state.motion.set_toggle_target("recording", next);
                cmds.push(UiCommand::SetRecording(next));
            }
            return cmds;
        }
        "theme:toggle" => {
            state.theme_dark = !state.theme_dark;
            state
                .motion
                .set_toggle_target("theme_dark", state.theme_dark);
            return cmds;
        }
        "translucency:cycle" => {
            state.translucency = if state.translucency >= 98 {
                94
            } else if state.translucency >= 90 {
                85
            } else if state.translucency >= 80 {
                75
            } else {
                100
            };
            return cmds;
        }
        "drawer:toggle" => {
            state.drawer_open = !state.drawer_open;
            state
                .motion
                .drawer_spring
                .set_target(if state.drawer_open { 1.0 } else { 0.0 });
            return cmds;
        }
        "osd:cycle" => {
            state.perf_osd = match state.perf_osd {
                PerfOsdLevel::Off => PerfOsdLevel::CompactFps,
                PerfOsdLevel::CompactFps => PerfOsdLevel::TelemetryBar,
                PerfOsdLevel::TelemetryBar => PerfOsdLevel::FullGraph,
                PerfOsdLevel::FullGraph => PerfOsdLevel::Off,
            };
            return cmds;
        }
        "stats_overlay:cycle" => {
            state.stats_overlay.mode = state.stats_overlay.mode.next();
            state.motion.stats_spring.set_target(
                if state.stats_overlay.mode == StatsOverlayMode::Off {
                    0.0
                } else {
                    1.0
                },
            );
            cmds.push(UiCommand::SetStatsOverlay {
                mode: state.stats_overlay.mode.as_u8(),
                x_frac: state.stats_overlay.x_frac,
                y_frac: state.stats_overlay.y_frac,
            });
            return cmds;
        }
        "stats_overlay:expand" => {
            state.stats_overlay.mode = match state.stats_overlay.mode {
                StatsOverlayMode::CompactStrip => StatsOverlayMode::FullPanel,
                StatsOverlayMode::FullPanel | StatsOverlayMode::Off => {
                    StatsOverlayMode::CompactStrip
                }
            };
            state.motion.stats_spring.set_target(1.0);
            cmds.push(UiCommand::SetStatsOverlay {
                mode: state.stats_overlay.mode.as_u8(),
                x_frac: state.stats_overlay.x_frac,
                y_frac: state.stats_overlay.y_frac,
            });
            return cmds;
        }
        "stats_overlay:close" => {
            state.stats_overlay.mode = StatsOverlayMode::Off;
            state.motion.stats_spring.set_target(0.0);
            cmds.push(UiCommand::SetStatsOverlay {
                mode: 0,
                x_frac: state.stats_overlay.x_frac,
                y_frac: state.stats_overlay.y_frac,
            });
            return cmds;
        }
        "pad_overlay:cycle" => {
            state.touch_gamepad = match state.touch_gamepad {
                TouchGamepadProfile::Off => TouchGamepadProfile::EightBit,
                TouchGamepadProfile::EightBit => TouchGamepadProfile::SixteenBit,
                TouchGamepadProfile::SixteenBit => TouchGamepadProfile::Modern,
                TouchGamepadProfile::Modern => TouchGamepadProfile::Off,
            };
            return cmds;
        }
        "gamepad:touch_toggle" => {
            state.touch_gamepad_open = !state.touch_gamepad_open;
            state.touch_gamepad = if state.touch_gamepad_open {
                TouchGamepadProfile::Modern
            } else {
                TouchGamepadProfile::Off
            };
            state
                .motion
                .set_toggle_target("touch_gamepad", state.touch_gamepad_open);
            cmds.push(UiCommand::SetTouchGamepad(state.touch_gamepad_open));
            return cmds;
        }
        "gamepad:rumble_toggle" => {
            state.gamepad_rumble = !state.gamepad_rumble;
            state
                .motion
                .set_toggle_target("gamepad_rumble", state.gamepad_rumble);
            cmds.push(UiCommand::SetGamepadRumble(state.gamepad_rumble));
            return cmds;
        }
        "display2:open_picker" => {
            state.screen_placement.open = true;
            return cmds;
        }
        "display2:close" => {
            state.screen_placement.open = false;
            return cmds;
        }
        "dropdown:close" => {
            state.open_dropdown = None;
            state.motion.dropdown_spring.set_target(0.0);
            return cmds;
        }
        "files:open" | "modal:files" => {
            if !state.snapshot.capabilities.is_native {
                state.open_dropdown = None;
                state.modal = ModalKind::None;
                state.dashboard_open = false;
                state.motion.dropdown_spring.set_target(0.0);
                state.motion.modal_spring.set_target(0.0);
                state.motion.open_spring.set_target(0.0);
                cmds.push(UiCommand::BrowseFiles {
                    path: "__open_dialog__".to_owned(),
                });
            } else {
                state.modal = ModalKind::Files;
                state.motion.modal_spring.set_target(1.0);
                state.files.loading = true;
                state.files.error = None;
                cmds.push(UiCommand::BrowseFiles {
                    path: state.files.cwd.clone(),
                });
            }
            return cmds;
        }
        "files:upload" | "modal:action:files_upload" => {
            cmds.push(UiCommand::UploadFile);
            return cmds;
        }
        "files:up" => {
            let trimmed = state.files.cwd.trim_end_matches('/');
            let parent = match trimmed.rfind('/') {
                Some(0) | None => "/".to_owned(),
                Some(pos) => trimmed[..pos].to_owned(),
            };
            state.files.cwd.clone_from(&parent);
            state.files.loading = true;
            state.files.error = None;
            cmds.push(UiCommand::BrowseFiles { path: parent });
            return cmds;
        }
        "apps:open" | "modal:apps" => {
            if !state.snapshot.capabilities.is_native {
                state.open_dropdown = None;
                state.modal = ModalKind::None;
                state.dashboard_open = false;
                state.motion.dropdown_spring.set_target(0.0);
                state.motion.modal_spring.set_target(0.0);
                state.motion.open_spring.set_target(0.0);
                cmds.push(UiCommand::AppsAction {
                    op: "open_dialog".to_owned(),
                    app: None,
                    job_id: None,
                });
            } else {
                state.modal = ModalKind::Apps;
                state.motion.modal_spring.set_target(1.0);
                state.apps.loading = true;
                cmds.push(UiCommand::AppsAction {
                    op: "refresh".to_owned(),
                    app: None,
                    job_id: None,
                });
            }
            return cmds;
        }
        "apps:refresh" => {
            state.apps.loading = true;
            cmds.push(UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            });
            return cmds;
        }
        "apps:clear" => {
            cmds.push(UiCommand::AppsAction {
                op: "clear".to_owned(),
                app: None,
                job_id: None,
            });
            return cmds;
        }
        "clipboard:copy_local" => {
            cmds.push(UiCommand::CopyClipboardSecret);
            state.push_toast(ToastLevel::Info, "Copied secret to local clipboard", 2500);
            return cmds;
        }
        "modal:palette" => {
            state.modal = ModalKind::CommandPalette;
            state.motion.modal_spring.set_target(1.0);
            state.palette_query.clear();
            return cmds;
        }
        "modal:diagnostics" => {
            state.modal = ModalKind::Diagnostics;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:pair" => {
            state.modal = ModalKind::PairQr;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:file_dialog" => {
            state.modal = ModalKind::FileDialog;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:print" => {
            state.modal = ModalKind::Print;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:pelorus" => {
            state.modal = ModalKind::Pelorus;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:presets" => {
            state.modal = ModalKind::Presets;
            state.motion.modal_spring.set_target(1.0);
            return cmds;
        }
        "modal:close" => {
            state.modal = ModalKind::None;
            state.motion.modal_spring.set_target(0.0);
            return cmds;
        }
        "hub:open" => {
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.dashboard_open = false;
                state.drawer_open = false;
                state.modal = ModalKind::None;
                state.open_dropdown = None;
                state.snapshot.input_ownership = InputOwnership::Hub;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Hub));
            }
            return cmds;
        }
        "hub:resume" => {
            if matches!(
                state.snapshot.status,
                ConnectionStatus::Connected | ConnectionStatus::Reconnecting
            ) {
                state.modal = ModalKind::None;
                state.open_dropdown = None;
                state.snapshot.input_ownership = InputOwnership::Streaming;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Streaming));
            }
            return cmds;
        }
        "disconnect" => {
            state.dashboard_open = false;
            state.drawer_open = false;
            state.modal = ModalKind::None;
            state.open_dropdown = None;
            state.screen_placement.open = false;
            state.snapshot.status = ConnectionStatus::Disconnected;
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.snapshot.input_ownership = InputOwnership::Hub;
            }
            cmds.push(UiCommand::Disconnect);
            return cmds;
        }
        _ => {}
    }

    // Direct-value setters (`set:<key>:<value>`).
    if let Some(rest) = id.strip_prefix("set:") {
        return dispatch_direct_set(rest, state);
    }

    // Dropdown open and pick.
    if let Some(key) = id.strip_prefix("dropdown:open:") {
        let already_same = state
            .open_dropdown
            .as_ref()
            .is_some_and(|dd| dd.setting_key == key);
        if already_same {
            state.open_dropdown = None;
            state.motion.dropdown_spring.set_target(0.0);
        } else {
            state.open_dropdown = Some(build_dropdown(key, anchor_rect, state));
            state.motion.dropdown_spring.snap(0.0);
            state.motion.dropdown_spring.set_target(1.0);
        }
        return cmds;
    }

    if let Some(rest) = id.strip_prefix("dropdown:pick:") {
        state.open_dropdown = None;
        state.motion.dropdown_spring.set_target(0.0);
        return dispatch_direct_set(rest, state);
    }

    if let Some(dir) = id.strip_prefix("display2:launch:") {
        state.screen_placement.open = false;
        cmds.push(UiCommand::LaunchSecondDisplay {
            direction: dir.to_owned(),
        });
        return cmds;
    }

    if let Some(action) = id.strip_prefix("media:") {
        cmds.push(UiCommand::MediaControl {
            action: action.to_owned(),
            value: None,
        });
        return cmds;
    }

    if let Some(path) = id.strip_prefix("files:cd:") {
        path.clone_into(&mut state.files.cwd);
        state.files.loading = true;
        state.files.error = None;
        cmds.push(UiCommand::BrowseFiles {
            path: path.to_owned(),
        });
        return cmds;
    }

    if let Some(path) = id.strip_prefix("files:download:") {
        cmds.push(UiCommand::DownloadFile {
            path: path.to_owned(),
        });
        return cmds;
    }

    if let Some(app) = id.strip_prefix("apps:launch:") {
        cmds.push(UiCommand::AppsAction {
            op: "launch".to_owned(),
            app: Some(app.to_owned()),
            job_id: None,
        });
        return cmds;
    }

    if let Some(app) = id.strip_prefix("apps:install:") {
        cmds.push(UiCommand::AppsAction {
            op: "install".to_owned(),
            app: Some(app.to_owned()),
            job_id: None,
        });
        return cmds;
    }

    if let Some(app) = id.strip_prefix("apps:remove:") {
        cmds.push(UiCommand::AppsAction {
            op: "remove".to_owned(),
            app: Some(app.to_owned()),
            job_id: None,
        });
        return cmds;
    }

    if let Some(app) = id.strip_prefix("apps:update:") {
        cmds.push(UiCommand::AppsAction {
            op: "update".to_owned(),
            app: Some(app.to_owned()),
            job_id: None,
        });
        return cmds;
    }

    if let Some(job_id) = id.strip_prefix("apps:cancel:") {
        cmds.push(UiCommand::AppsAction {
            op: "cancel".to_owned(),
            app: None,
            job_id: Some(job_id.to_owned()),
        });
        return cmds;
    }

    if let Some(slot) = id.strip_prefix("share:copy:") {
        cmds.push(UiCommand::CopyShareLink {
            slot: slot.to_owned(),
        });
        state.push_toast(ToastLevel::Success, format!("Copied {slot} link"), 2500);
        return cmds;
    }

    if let Some(rest) = id.strip_prefix("tab:") {
        if let Ok(tab_idx) = rest.parse::<usize>() {
            state.active_tab = tab_idx;
            state.motion.tab_spring.set_target(tab_idx as f32);
        }
        return cmds;
    }

    if let Some(rest) = id.strip_prefix("shell:") {
        if let Some(target) = UiShellId::parse(rest)
            && state.shell_policy.can_switch()
            && state.shell_policy.admit(target) == target
            && state.switch_shell(target)
        {
            cmds.push(UiCommand::SwitchShell(target));
        }
        return cmds;
    }

    if let Some(preset_id) = id.strip_prefix("preset:") {
        let applied = state.apply_preset(preset_id);
        if !applied.is_empty() && state.modal == ModalKind::Presets {
            state.modal = ModalKind::None;
        }
        return applied;
    }

    if let Some(stream_name) = id.strip_prefix("stream:") {
        return dispatch_stream_toggle(stream_name, state);
    }

    if let Some(mode_name) = id.strip_prefix("mode:") {
        let mode = match mode_name {
            "windowed" => Some(DisplayMode::Windowed),
            "fullscreen" => Some(DisplayMode::Fullscreen),
            "seamless" => Some(DisplayMode::Seamless),
            _ => None,
        };
        if let Some(mode) = mode
            && let Some(cmd) = state.set_display_mode(mode)
        {
            cmds.push(cmd);
        }
        return cmds;
    }

    if let Some(client_id) = id.strip_prefix("grant_input:") {
        if let Some(entry) = state
            .viewer_grants
            .iter_mut()
            .find(|g| g.client_id == client_id)
        {
            entry.has_input = !entry.has_input;
            cmds.push(UiCommand::SetSetting {
                key: "viewer_grant_input".to_owned(),
                value: json!({
                    "client_id": client_id,
                    "enabled": entry.has_input,
                }),
            });
        }
        return cmds;
    }

    if let Some(client_id) = id.strip_prefix("grant_pad:") {
        if let Some(entry) = state
            .viewer_grants
            .iter_mut()
            .find(|g| g.client_id == client_id)
        {
            entry.has_pad = !entry.has_pad;
            entry.pad_slot = if entry.has_pad {
                Some(entry.pad_slot.unwrap_or(1))
            } else {
                None
            };
            cmds.push(UiCommand::SetSetting {
                key: "viewer_grant_pad".to_owned(),
                value: json!({
                    "client_id": client_id,
                    "enabled": entry.has_pad,
                    "slot": entry.pad_slot,
                }),
            });
        }
        return cmds;
    }

    if let Some(rest) = id.strip_prefix("hub:") {
        return dispatch_hub_action(rest, state);
    }

    if let Some(action) = id.strip_prefix("modal:action:") {
        cmds.push(UiCommand::SetSetting {
            key: format!("modal_action_{action}"),
            value: json!(true),
        });
        state.push_toast(ToastLevel::Info, format!("Triggered {action}"), 2500);
        return cmds;
    }

    if let Some(control_id) = id.strip_prefix("control:") {
        let was_palette = state.modal == ModalKind::CommandPalette;
        let out = dispatch_control(control_id, state);
        if was_palette && state.modal == ModalKind::CommandPalette {
            state.modal = ModalKind::None;
        }
        return out;
    }

    cmds
}

/// Dispatches direct-value setting mutations (`<key>:<value>`).
fn dispatch_direct_set(rest: &str, state: &mut UiState) -> Vec<UiCommand> {
    let Some((key, val)) = rest.split_once(':') else {
        return Vec::new();
    };
    let mut cmds = Vec::new();

    match key {
        "encoder" => {
            if state
                .settings
                .server_setting("encoder")
                .is_some_and(|s| s.locked)
            {
                return cmds;
            }
            let allowed = state.allowed_encoders();
            if !allowed.iter().any(|enc| enc == val) {
                return cmds;
            }
            state
                .settings
                .set_client_override("encoder", json!(val), true);
            cmds.push(UiCommand::SetSetting {
                key: "encoder".to_owned(),
                value: json!(val),
            });
        }
        "transport" => {
            let next = if val.eq_ignore_ascii_case("webrtc") {
                Some(TransportKind::WebRtc)
            } else if val.eq_ignore_ascii_case("websockets") {
                Some(TransportKind::WebSockets)
            } else {
                None
            };
            if let Some(transport) = next {
                state.snapshot.transport = transport;
                let canonical = match transport {
                    TransportKind::WebRtc => "webrtc",
                    TransportKind::WebSockets => "websockets",
                };
                state
                    .settings
                    .set_client_override("transport", json!(canonical), true);
                cmds.push(UiCommand::SetSetting {
                    key: "transport".to_owned(),
                    value: json!(canonical),
                });
            }
        }
        "rate_control_mode" => {
            if state
                .settings
                .server_setting("rate_control_mode")
                .is_some_and(|s| s.locked)
            {
                return cmds;
            }
            let lower = val.to_ascii_lowercase();
            if matches!(lower.as_str(), "cbr" | "crf" | "vbr") {
                state
                    .settings
                    .set_client_override("rate_control_mode", json!(lower), true);
                cmds.push(UiCommand::SetSetting {
                    key: "rate_control_mode".to_owned(),
                    value: json!(lower),
                });
            }
        }
        "translucency" => {
            state.translucency = match val {
                "0" => 100,
                "1" => 88,
                "2" => 76,
                "3" => 64,
                _ => state.translucency,
            };
        }
        "stats_overlay" => {
            if let Ok(mode_num) = val.parse::<u8>() {
                state.stats_overlay.mode = StatsOverlayMode::from_u8(mode_num);
                state.motion.stats_spring.set_target(
                    if state.stats_overlay.mode == StatsOverlayMode::Off {
                        0.0
                    } else {
                        1.0
                    },
                );
                cmds.push(UiCommand::SetStatsOverlay {
                    mode: state.stats_overlay.mode.as_u8(),
                    x_frac: state.stats_overlay.x_frac,
                    y_frac: state.stats_overlay.y_frac,
                });
            }
        }
        "scaling_dpi" => {
            if state
                .settings
                .server_setting("scaling_dpi")
                .is_some_and(|s| s.locked)
            {
                return cmds;
            }
            if let Ok(dpi) = val.parse::<u32>() {
                state
                    .settings
                    .set_client_override("scaling_dpi", json!(dpi), true);
                cmds.push(UiCommand::SetSetting {
                    key: "scaling_dpi".to_owned(),
                    value: json!(dpi),
                });
            }
        }
        "resolution" => {
            if val.eq_ignore_ascii_case("auto") {
                state
                    .settings
                    .set_client_override("manual_resolution", Value::Bool(false), true);
                cmds.push(UiCommand::SetSetting {
                    key: "manual_resolution".to_owned(),
                    value: Value::Bool(false),
                });
            } else if let Some((w_str, h_str)) = val.split_once('x')
                && let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>())
                && w > 0
                && h > 0
            {
                state
                    .settings
                    .set_client_override("manual_width", json!(w), true);
                state
                    .settings
                    .set_client_override("manual_height", json!(h), true);
                state
                    .settings
                    .set_client_override("manual_resolution", Value::Bool(true), true);
                cmds.push(UiCommand::SetSetting {
                    key: "manual_width".to_owned(),
                    value: json!(w),
                });
                cmds.push(UiCommand::SetSetting {
                    key: "manual_height".to_owned(),
                    value: json!(h),
                });
                cmds.push(UiCommand::SetSetting {
                    key: "manual_resolution".to_owned(),
                    value: Value::Bool(true),
                });
            }
        }
        "webcam_encoder" => {
            if state
                .settings
                .server_setting("webcam_encoder")
                .is_some_and(|s| s.locked)
            {
                return cmds;
            }
            state
                .settings
                .set_client_override("webcam_encoder", json!(val), true);
            cmds.push(UiCommand::SetSetting {
                key: "webcam_encoder".to_owned(),
                value: json!(val),
            });
        }
        "audio_input" => {
            val.clone_into(&mut state.audio_devices.selected_input);
            cmds.push(UiCommand::SelectAudioDevice {
                kind: "input".to_owned(),
                device_id: val.to_owned(),
            });
        }
        "audio_output" => {
            val.clone_into(&mut state.audio_devices.selected_output);
            cmds.push(UiCommand::SelectAudioDevice {
                kind: "output".to_owned(),
                device_id: val.to_owned(),
            });
        }
        _ => {}
    }

    cmds
}

/// Toggles a named media or peripheral stream and emits the matching [`UiCommand`].
fn dispatch_stream_toggle(stream_name: &str, state: &mut UiState) -> Vec<UiCommand> {
    let ctx = ConditionalContext {
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    };

    let (setting_key, default_enabled, stream_kind) = match stream_name {
        "video" => ("video_enabled", true, Some(StreamKind::Video)),
        "audio" => ("audio_enabled", true, Some(StreamKind::Audio)),
        "microphone" => ("microphone_enabled", false, Some(StreamKind::Microphone)),
        "webcam" => ("webcam_enabled", false, None),
        "gamepad" => ("gamepad_enabled", true, Some(StreamKind::Gamepad)),
        "clipboard" => ("clipboard_enabled", true, Some(StreamKind::Clipboard)),
        _ => return Vec::new(),
    };

    let current = state
        .settings
        .resolve(setting_key, &ctx)
        .value
        .as_bool()
        .unwrap_or(default_enabled);
    let next = !current;
    state
        .settings
        .set_client_override(setting_key, Value::Bool(next), true);
    state.motion.set_toggle_target(setting_key, next);

    match stream_kind {
        Some(kind) => vec![UiCommand::ToggleStream {
            kind,
            enabled: next,
        }],
        None => vec![UiCommand::SetSetting {
            key: setting_key.to_owned(),
            value: Value::Bool(next),
        }],
    }
}

/// Handles Session Hub tab switching, direct host connect, and SealSkin launch/reattach/stop.
fn dispatch_hub_action(rest: &str, state: &mut UiState) -> Vec<UiCommand> {
    let mut cmds = Vec::new();
    if let Some(tab_str) = rest.strip_prefix("tab:") {
        state.hub.active_tab = match tab_str {
            "0" => HubTab::DirectHosts,
            "1" => HubTab::SealSkinApps,
            "2" => HubTab::RunningSessions,
            "3" => HubTab::PairConnect,
            _ => state.hub.active_tab,
        };
        state.hub.selected_index = 0;
        return cmds;
    }

    if let Some(host_id) = rest.strip_prefix("connect:") {
        let matched = state
            .hub
            .saved_hosts
            .iter()
            .find(|h| h.id == host_id)
            .map(|h| (h.id.clone(), h.url.clone(), h.name.clone()));
        if let Some((id, url, name)) = matched {
            cmds.push(UiCommand::SetSetting {
                key: "hub_connect_host".to_owned(),
                value: json!({
                    "id": id,
                    "url": url,
                }),
            });
            state.snapshot.status = ConnectionStatus::Connecting;
            state.push_toast(ToastLevel::Info, format!("Connecting to {name}"), 2500);
        }
        return cmds;
    }

    if let Some(app_id) = rest.strip_prefix("launch:") {
        let launched_name = if let Some(ws) = state.hub.sealskin.as_mut() {
            let app_name = ws
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .map_or_else(|| app_id.to_owned(), |a| a.name.clone());
            ws.active_launch = Some(LaunchProgress {
                launch_id: format!("launch-{app_id}"),
                app_name: app_name.clone(),
                stage: "Starting container".to_owned(),
                pct: 25,
                error: None,
            });
            Some(app_name)
        } else {
            None
        };
        if let Some(app_name) = launched_name {
            cmds.push(UiCommand::SetSetting {
                key: "sealskin_launch_app".to_owned(),
                value: json!(app_id),
            });
            state.push_toast(ToastLevel::Info, format!("Launching {app_name}"), 2500);
        }
        return cmds;
    }

    if let Some(session_id) = rest.strip_prefix("reattach:") {
        cmds.push(UiCommand::SetSetting {
            key: "sealskin_reattach_session".to_owned(),
            value: json!(session_id),
        });
        state.snapshot.status = ConnectionStatus::Connecting;
        state.push_toast(
            ToastLevel::Info,
            format!("Attaching session {session_id}"),
            2500,
        );
        return cmds;
    }

    if let Some(session_id) = rest.strip_prefix("stop:") {
        if let Some(ws) = state.hub.sealskin.as_mut() {
            ws.running.retain(|s| s.session_id != session_id);
        }
        cmds.push(UiCommand::SetSetting {
            key: "sealskin_stop_session".to_owned(),
            value: json!(session_id),
        });
        state.push_toast(
            ToastLevel::Warn,
            format!("Stopping session {session_id}"),
            2500,
        );
        return cmds;
    }

    cmds
}

/// Dispatches a `CONTROL_CATALOG` control identifier (`"control:<id>"`).
fn dispatch_control(control_id: &str, state: &mut UiState) -> Vec<UiCommand> {
    match control_id {
        "video.stream_toggle" => return dispatch_action("stream:video", state),
        "audio.stream_toggle" => return dispatch_action("stream:audio", state),
        "audio.microphone_toggle" => return dispatch_action("stream:microphone", state),
        "media.webcam_toggle" => return dispatch_action("stream:webcam", state),
        "gamepad.enable" => return dispatch_action("stream:gamepad", state),
        "display.fullscreen" => {
            let next = if state.snapshot.display_mode == DisplayMode::Fullscreen {
                DisplayMode::Windowed
            } else {
                DisplayMode::Fullscreen
            };
            return state.set_display_mode(next).into_iter().collect();
        }
        "display.seamless_mode" => {
            let next = if state.snapshot.display_mode == DisplayMode::Seamless {
                DisplayMode::Windowed
            } else {
                DisplayMode::Seamless
            };
            return state.set_display_mode(next).into_iter().collect();
        }
        "collab.recording" => return dispatch_action("recording:toggle", state),
        "telemetry.theme" => return dispatch_action("theme:toggle", state),
        "telemetry.translucency" => return dispatch_action("translucency:cycle", state),
        "telemetry.perf_osd" => return dispatch_action("osd:cycle", state),
        "gamepad.touch_profile" => return dispatch_action("pad_overlay:cycle", state),
        "telemetry.export_diagnostics" => return dispatch_action("modal:diagnostics", state),
        "telemetry.presets" => return dispatch_action("modal:presets", state),
        "workspace.apps" => return dispatch_action("modal:apps", state),
        "workspace.pelorus" => return dispatch_action("modal:pelorus", state),
        "workspace.disconnect" => return dispatch_action("disconnect", state),
        "files.upload" | "files.download" => return dispatch_action("modal:files", state),
        "files.portal" => return dispatch_action("modal:file_dialog", state),
        "files.print" => return dispatch_action("modal:print", state),
        "telemetry.shell_switch" => {
            if state.shell_policy.can_switch() {
                let allowed = state.shell_policy.normalized().allowed;
                if let Some(pos) = allowed.iter().position(|&s| s == state.active_shell) {
                    let next = allowed[(pos + 1) % allowed.len()];
                    if state.switch_shell(next) {
                        return vec![UiCommand::SwitchShell(next)];
                    }
                }
            }
            return Vec::new();
        }
        _ => {}
    }

    let Some(spec) = CONTROL_CATALOG.iter().find(|c| c.id == control_id) else {
        return Vec::new();
    };
    let key = spec.setting_key.unwrap_or(spec.id);
    if state.settings.server_setting(key).is_some_and(|s| s.locked) {
        return Vec::new();
    }
    let ctx = ConditionalContext {
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    };
    let resolved = state.settings.resolve(key, &ctx);

    let next_value = match spec.widget {
        ControlWidgetKind::Toggle => {
            let cur = resolved.value.as_bool().unwrap_or(false);
            let next = !cur;
            state.motion.set_toggle_target(key, next);
            Value::Bool(next)
        }
        ControlWidgetKind::Select { options } => {
            if options.is_empty() {
                return Vec::new();
            }
            let cur = resolved.value.as_str().unwrap_or("");
            let next_idx = options
                .iter()
                .position(|&opt| opt == cur)
                .map_or(0, |idx| (idx + 1) % options.len());
            json!(options[next_idx])
        }
        ControlWidgetKind::Slider { min, max, step, .. } => {
            let cur = resolved.value.as_f64().unwrap_or(min);
            let stepped = cur + step.max(1.0);
            let next = if stepped > max { min } else { stepped };
            json!(next)
        }
        ControlWidgetKind::Action => json!(true),
        ControlWidgetKind::Readout | ControlWidgetKind::TextInput => return Vec::new(),
    };

    state
        .settings
        .set_client_override(key, next_value.clone(), true);
    vec![UiCommand::SetSetting {
        key: key.to_owned(),
        value: next_value,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::state::ViewerGrantEntry;

    #[test]
    fn all_modals_render_with_zero_lints_and_full_gamepad_reachability_across_viewports() {
        use crate::agent::AgentHost;
        use crate::runtime::SelkiesUi;

        let modals = [
            ModalKind::CommandPalette,
            ModalKind::Presets,
            ModalKind::PairQr,
            ModalKind::Diagnostics,
            ModalKind::Files,
            ModalKind::FileDialog,
            ModalKind::Print,
            ModalKind::Apps,
            ModalKind::Pelorus,
        ];

        for modal in modals {
            let mut state = UiState::new();
            state.snapshot.capabilities = ClientCapabilities::desktop_native();
            state.modal = modal;
            state.push_toast(ToastLevel::Success, "Preset applied", 3000);
            state.push_toast(ToastLevel::Warn, "Network jitter spike", 3000);

            for preset in ViewportPreset::ALL {
                let metrics = preset.metrics();
                let mut canvas = Canvas::new_inspect(metrics);
                let palette = palette_for_state(&state);
                canvas.clear(palette.bg_canvas);
                draw_modal(&mut canvas, &state, &metrics, Some("modal:close"));
                draw_toasts(&mut canvas, &state, &metrics);
                let tree = canvas.into_inspect_tree();
                let lints = tree.lints();
                assert!(
                    lints.is_empty(),
                    "modal {modal:?} on {preset:?} emitted lints: {lints:?}"
                );

                // Verify GPU path emits real elevated shadow/glass commands.
                let mut gpu = Canvas::new_gpu(metrics);
                gpu.clear(palette.bg_canvas);
                draw_modal(&mut gpu, &state, &metrics, Some("modal:close"));
                draw_toasts(&mut gpu, &state, &metrics);
                let frame = gpu.into_gpu_frame().expect("gpu frame");
                assert!(!frame.is_empty());

                // Verify 100% 4-way gamepad reachability inside every modal.
                let mut rt = SelkiesUi::new(state.clone(), metrics);
                let nav = rt.audit_nav();
                assert_eq!(
                    nav.reachable, nav.total_interactive,
                    "modal {modal:?} on {preset:?} unreachable elements: {nav:?}"
                );
                assert!(
                    nav.mouse_only.is_empty(),
                    "modal {modal:?} on {preset:?} mouse-only: {:?}",
                    nav.mouse_only
                );
                assert!(
                    nav.dead_ends.is_empty(),
                    "modal {modal:?} on {preset:?} dead-ends: {:?}",
                    nav.dead_ends
                );
                assert_eq!(
                    nav.direction_mismatches, 0,
                    "modal {modal:?} on {preset:?} direction mismatches: {nav:?}"
                );
            }
        }
    }

    #[test]
    fn dispatch_action_enforces_shell_policy_capabilities_presets_and_grants() {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::locked(UiShellId::Tactile);
        assert!(dispatch_action("shell:aura", &mut state).is_empty());
        assert_eq!(state.active_shell, UiShellId::Tactile);

        state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        assert_eq!(
            dispatch_action("shell:vector01", &mut state),
            vec![UiCommand::SwitchShell(UiShellId::Vector01)]
        );
        assert_eq!(state.active_shell, UiShellId::Vector01);

        // Seamless denied on web, allowed on desktop native.
        state.snapshot.capabilities = ClientCapabilities::web();
        assert!(dispatch_action("mode:seamless", &mut state).is_empty());
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        assert_eq!(
            dispatch_action("mode:seamless", &mut state),
            vec![UiCommand::SetDisplayMode(DisplayMode::Seamless)]
        );

        // Preset applies and emits commands.
        let preset_cmds = dispatch_action("preset:placeholder_crisp", &mut state);
        assert!(preset_cmds.contains(&UiCommand::ApplyPreset("placeholder_crisp".to_owned())));

        // Viewer grants toggle.
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "v1".to_owned(),
            label: "Viewer 1".to_owned(),
            has_input: false,
            has_pad: false,
            pad_slot: None,
        });
        assert!(!dispatch_action("grant_input:v1", &mut state).is_empty());
        assert!(state.viewer_grants[0].has_input);
        assert!(!dispatch_action("grant_pad:v1", &mut state).is_empty());
        assert!(state.viewer_grants[0].has_pad);
        assert_eq!(state.viewer_grants[0].pad_slot, Some(1));
    }

    #[test]
    fn direct_set_actions_sliders_and_dropdowns_update_exact_values() {
        let mut state = UiState::new();
        state.snapshot.transport = TransportKind::WebSockets;

        // Direct encoder selection sets exact encoder (no +1 cycling).
        let enc_cmds = dispatch_action("set:encoder:av1enc", &mut state);
        assert_eq!(
            enc_cmds,
            vec![UiCommand::SetSetting {
                key: "encoder".to_owned(),
                value: json!("av1enc"),
            }]
        );

        // Direct transport, rate control, translucency, DPI, resolution, and audio devices.
        let tr_cmds = dispatch_action("set:transport:webrtc", &mut state);
        assert_eq!(state.snapshot.transport, TransportKind::WebRtc);
        assert_eq!(
            tr_cmds,
            vec![UiCommand::SetSetting {
                key: "transport".to_owned(),
                value: json!("webrtc"),
            }]
        );

        let rc_cmds = dispatch_action("set:rate_control_mode:crf", &mut state);
        assert_eq!(
            rc_cmds,
            vec![UiCommand::SetSetting {
                key: "rate_control_mode".to_owned(),
                value: json!("crf"),
            }]
        );

        let _ = dispatch_action("set:translucency:3", &mut state);
        assert_eq!(state.translucency, 64);

        let dpi_cmds = dispatch_action("set:scaling_dpi:144", &mut state);
        assert_eq!(
            dpi_cmds,
            vec![UiCommand::SetSetting {
                key: "scaling_dpi".to_owned(),
                value: json!(144),
            }]
        );

        let res_cmds = dispatch_action("set:resolution:2560x1440", &mut state);
        assert_eq!(res_cmds.len(), 3);

        let audio_cmds = dispatch_action("set:audio_output:hdmi-1", &mut state);
        assert_eq!(
            audio_cmds,
            vec![UiCommand::SelectAudioDevice {
                kind: "output".to_owned(),
                device_id: "hdmi-1".to_owned(),
            }]
        );

        // Proportional slider mapping to Selkies stops.
        let fps_low = apply_slider_fraction("slider:framerate", 0.0, &mut state);
        assert_eq!(
            fps_low,
            vec![UiCommand::SetSetting {
                key: "framerate".to_owned(),
                value: json!(FRAMERATE_STOPS[0]),
            }]
        );
        let fps_high = apply_slider_fraction("slider:framerate", 1.0, &mut state);
        assert_eq!(
            fps_high,
            vec![UiCommand::SetSetting {
                key: "framerate".to_owned(),
                value: json!(*FRAMERATE_STOPS.last().expect("last fps stop")),
            }]
        );
        let crf_high_quality = apply_slider_fraction("slider:video_crf", 1.0, &mut state);
        assert_eq!(
            crf_high_quality,
            vec![UiCommand::SetSetting {
                key: "video_crf".to_owned(),
                value: json!(5),
            }]
        );

        // Files, apps, sharing, clipboard, gamepad, media, and second-display commands.
        // Web hosts delegate files/apps to host portals; native hosts open the built-in modals.
        assert_eq!(
            dispatch_action("files:open", &mut state),
            vec![UiCommand::BrowseFiles {
                path: "__open_dialog__".to_owned()
            }]
        );
        assert_eq!(
            dispatch_action("apps:open", &mut state),
            vec![UiCommand::AppsAction {
                op: "open_dialog".to_owned(),
                app: None,
                job_id: None,
            }]
        );
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        assert_eq!(
            dispatch_action("files:open", &mut state),
            vec![UiCommand::BrowseFiles {
                path: String::new()
            }]
        );
        assert_eq!(
            dispatch_action("apps:open", &mut state),
            vec![UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            }]
        );
        assert_eq!(
            dispatch_action("files:upload", &mut state),
            vec![UiCommand::UploadFile]
        );
        assert_eq!(
            dispatch_action("apps:launch:firefox", &mut state),
            vec![UiCommand::AppsAction {
                op: "launch".to_owned(),
                app: Some("firefox".to_owned()),
                job_id: None,
            }]
        );
        assert_eq!(
            dispatch_action("share:copy:player2", &mut state),
            vec![UiCommand::CopyShareLink {
                slot: "player2".to_owned()
            }]
        );
        assert_eq!(
            dispatch_action("clipboard:copy_local", &mut state),
            vec![UiCommand::CopyClipboardSecret]
        );
        assert_eq!(
            dispatch_action("gamepad:touch_toggle", &mut state),
            vec![UiCommand::SetTouchGamepad(true)]
        );
        assert_eq!(
            dispatch_action("gamepad:rumble_toggle", &mut state),
            vec![UiCommand::SetGamepadRumble(false)]
        );
        assert_eq!(
            dispatch_action("media:next", &mut state),
            vec![UiCommand::MediaControl {
                action: "next".to_owned(),
                value: None,
            }]
        );
        assert!(dispatch_action("display2:open_picker", &mut state).is_empty());
        assert!(state.screen_placement.open);
        assert_eq!(
            dispatch_action("display2:launch:right", &mut state),
            vec![UiCommand::LaunchSecondDisplay {
                direction: "right".to_owned()
            }]
        );
        assert!(!state.screen_placement.open);

        // Dropdown open + pick workflow.
        let _ = dispatch_action_with_rect(
            "dropdown:open:encoder",
            [120.0, 200.0, 200.0, 36.0],
            &mut state,
        );
        let dd = state.open_dropdown.as_ref().expect("dropdown opened");
        assert_eq!(dd.setting_key, "encoder");
        assert_eq!(dd.options.len(), 5);

        let pick_cmds = dispatch_action("dropdown:pick:encoder:vp9enc", &mut state);
        assert!(state.open_dropdown.is_none());
        assert_eq!(
            pick_cmds,
            vec![UiCommand::SetSetting {
                key: "encoder".to_owned(),
                value: json!("vp9enc"),
            }]
        );
    }

    #[test]
    fn floating_stats_overlay_dropdown_and_placement_render_cleanly_in_all_four_shells() {
        use crate::state::{AppEntry, FileEntry, StreamPipelineInfo};

        let mut state = UiState::new();
        state.stream_info = StreamPipelineInfo {
            backend: "wayland".to_owned(),
            capture: "pipewire".to_owned(),
            zero_copy: true,
            encoder_name: "nvenc_h264".to_owned(),
            hardware_encode: true,
            decoder_name: "WebCodecs H.264".to_owned(),
            hardware_decode: true,
            gpu_name: "RTX 4080".to_owned(),
            resolution_label: "1920x1080 @ 60 Hz".to_owned(),
        };
        state.files.cwd = "/home/user".to_owned();
        state.files.entries = vec![
            FileEntry {
                name: "Documents".to_owned(),
                path: "/home/user/Documents".to_owned(),
                is_dir: true,
                size: None,
                mtime: "2026-01-01".to_owned(),
            },
            FileEntry {
                name: "notes.txt".to_owned(),
                path: "/home/user/notes.txt".to_owned(),
                is_dir: false,
                size: Some(2048),
                mtime: "2026-01-02".to_owned(),
            },
        ];
        state.apps.entries = vec![AppEntry {
            name: "firefox".to_owned(),
            full_name: "Mozilla Firefox".to_owned(),
            description: "Web browser".to_owned(),
            category: "Internet".to_owned(),
            installed: true,
            running_job: None,
        }];

        for shell in UiShellId::ALL {
            state.active_shell = shell;
            for mode in [StatsOverlayMode::CompactStrip, StatsOverlayMode::FullPanel] {
                state.stats_overlay.mode = mode;
                for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
                    let metrics = preset.metrics();
                    let mut canvas = Canvas::new_inspect(metrics);
                    draw_stats_overlay(&mut canvas, &state, &metrics, None);
                    let tree = canvas.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "stats overlay {mode:?} in {shell:?} on {preset:?} lints: {:?}",
                        tree.lints()
                    );
                }
            }
        }

        // Verify live Files and Apps modals render cleanly.
        for modal in [ModalKind::Files, ModalKind::Apps] {
            state.modal = modal;
            let metrics = ViewportPreset::Desktop1080p.metrics();
            let mut canvas = Canvas::new_inspect(metrics);
            draw_modal(&mut canvas, &state, &metrics, Some("modal:close"));
            let tree = canvas.into_inspect_tree();
            assert!(
                tree.lints().is_empty(),
                "populated {modal:?} modal lints: {:?}",
                tree.lints()
            );
        }

        // Verify dropdown and screen placement overlays render with zero lints.
        state.modal = ModalKind::None;
        let _ = dispatch_action_with_rect(
            "dropdown:open:encoder",
            [120.0, 120.0, 220.0, 36.0],
            &mut state,
        );
        state.screen_placement.open = true;
        for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
            let metrics = preset.metrics();
            let mut dd_canvas = Canvas::new_inspect(metrics);
            draw_dropdown(&mut dd_canvas, &state, &metrics, None);
            assert!(dd_canvas.into_inspect_tree().lints().is_empty());

            let mut pl_canvas = Canvas::new_inspect(metrics);
            draw_screen_placement(&mut pl_canvas, &state, &metrics, None);
            assert!(pl_canvas.into_inspect_tree().lints().is_empty());
        }
    }
}
