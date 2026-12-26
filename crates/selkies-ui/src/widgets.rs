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
    AppEntry, AppJobInfo, DropdownOption, DropdownState, FileEntry, HubTab, LaunchProgress,
    ModalKind, PerfOsdLevel, StatsOverlayMode, ToastLevel, TouchGamepadProfile, UiState, clamp_f32,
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

/// Computes the minimum logical button width needed for [`draw_button`] to display `label` (with
/// an optional leading icon) without ellipsis truncation.
fn button_min_width(canvas: &Canvas, label: &str, with_icon: bool, height: f32) -> f32 {
    let font_size: f32 = if height >= 44.0 { 13.0 } else { 12.0 };
    let text_w = canvas.measure_text_face(Face::Bold, font_size, label).0;
    let icon_extra = if with_icon {
        (font_size + 2.0).min(16.0) + 6.0
    } else {
        0.0
    };
    let min_floor = if with_icon { 76.0 } else { 48.0 };
    (text_w + icon_extra + 26.0).ceil().max(min_floor)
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
    let compact_h = safe[3] < 460.0;
    let pad = if metrics.is_compact() || compact_h {
        8.0
    } else {
        16.0
    };
    let avail_w = (safe[2] - pad * 2.0).max(180.0_f32.min(safe[2]));
    let avail_h = (safe[3] - pad * 2.0).max(160.0_f32.min(safe[3]));
    let card_w = avail_w.min(modal_preferred_width(state.modal));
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
            accent_bar: if shell == UiShellId::Vector01 {
                Some(palette.accent)
            } else {
                None
            },
        },
    );

    if shell == UiShellId::Vector01 {
        canvas.dot_grid(
            [
                card_x + 8.0,
                card_y + 8.0,
                (card_w - 16.0).max(0.0),
                (card_h - 16.0).max(0.0),
            ],
            22.0,
            palette
                .accent
                .with_alpha(if state.theme_dark { 18 } else { 14 }),
        );
    } else if matches!(shell, UiShellId::Pulse | UiShellId::Tactile)
        && matches!(state.modal, ModalKind::Apps | ModalKind::Files)
    {
        let inset = radius.min(card_w * 0.2);
        let bar_w = (card_w - inset * 2.0).max(0.0);
        if bar_w > 4.0 {
            canvas.grad_h(
                [card_x + inset, card_y + 1.5, bar_w, 2.5],
                1.25,
                palette.accent,
                palette.focus_halo,
            );
        }
    }

    let inner = if compact_h { 10.0_f32 } else { 14.0_f32 };
    let btn_h: f32 = if metrics.touch {
        if compact_h { 44.0 } else { 46.0 }
    } else {
        36.0
    };
    let close_w = if metrics.touch { 92.0 } else { 88.0 };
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

    let header_subtitle = match state.modal {
        ModalKind::Apps => {
            if state.apps.loading && state.apps.entries.is_empty() {
                Some("Loading catalog...".to_owned())
            } else {
                let installed = state.apps.entries.iter().filter(|a| a.installed).count();
                Some(format!(
                    "{} catalog \u{00B7} {} installed",
                    state.apps.entries.len(),
                    installed
                ))
            }
        }
        ModalKind::Files => {
            if state.files.loading {
                Some("Loading directory...".to_owned())
            } else {
                let visible = filtered_file_entries(state);
                let folders = visible.iter().filter(|e| e.is_dir).count();
                Some(format!(
                    "{} items \u{00B7} {} folders",
                    visible.len(),
                    folders
                ))
            }
        }
        _ => None,
    };

    if let Some(sub) = header_subtitle
        && title_w >= 210.0
    {
        let title_nat_w = (canvas.measure_text_face(Face::Bold, 16.0, title).0 + 10.0)
            .min(title_w * 0.45)
            .max(48.0);
        let fitted_title = fit_text_face(Face::Bold, title, title_nat_w, 16.0);
        let _ = canvas.text_clipped_face(
            [title_x, header_y, title_nat_w, btn_h],
            16.0,
            Face::Bold,
            palette.text_primary,
            TextAlign::Left,
            &fitted_title,
        );
        let sub_x = title_x + title_nat_w + 4.0;
        let sub_avail = (title_x + title_w - sub_x).max(0.0);
        if sub_avail >= 80.0 {
            let pill_h = 22.0_f32;
            let pill_w = badge_pill_width(canvas, &sub, pill_h).min(sub_avail);
            let pill_y = header_y + (btn_h - pill_h) * 0.5;
            ui_kit::badge_pill(
                canvas,
                [sub_x, pill_y, pill_w, pill_h],
                &sub,
                palette.text_secondary,
                palette.surface_2.blend_over(palette.bg_canvas),
                palette.border_subtle,
            );
        }
    } else {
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
    }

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

/// Returns the preferred logical width for `kind` so Apps and Files get generous desktop
/// workspaces while compact dialogs stay tightly composed.
const fn modal_preferred_width(kind: ModalKind) -> f32 {
    match kind {
        ModalKind::Apps => 960.0,
        ModalKind::Files => 880.0,
        _ => 640.0,
    }
}

/// Returns the preferred logical height for `kind` so compact dialogs stay tightly composed.
const fn modal_preferred_height(kind: ModalKind, touch: bool) -> f32 {
    let extra = if touch { 28.0 } else { 0.0 };
    match kind {
        ModalKind::None => 0.0,
        ModalKind::CommandPalette => 456.0 + extra,
        ModalKind::Presets => 340.0 + extra,
        ModalKind::Diagnostics => 352.0 + extra,
        ModalKind::Files => 580.0 + extra,
        ModalKind::Apps => 620.0 + extra,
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
        ModalKind::Apps => "Apps",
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

/// Formats a catalog category identifier into a clean display label (for example `"WebBrowser"`
/// becomes `"Web Browser"` and `""` or `"__all"` becomes `"All"`).
fn format_category_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "__all" {
        return "All".to_owned();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = String::with_capacity(trimmed.len() + 4);
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            continue;
        }
        if idx > 0 && ch.is_uppercase() {
            let prev = chars[idx - 1];
            let next_lower = chars.get(idx + 1).is_some_and(|c| c.is_lowercase());
            if (prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower))
                && !out.ends_with(' ')
            {
                out.push(' ');
            }
        }
        out.push(ch);
    }
    out
}

/// Collects sorted, deduplicated category keys from `entries` with `"All"` (`""`) first.
fn collect_app_categories(entries: &[AppEntry]) -> Vec<String> {
    let mut cats: Vec<String> = Vec::new();
    for entry in entries {
        let trimmed = entry.category.trim();
        if !trimmed.is_empty() && !cats.iter().any(|c| c.eq_ignore_ascii_case(trimmed)) {
            cats.push(trimmed.to_owned());
        }
    }
    cats.sort_by_key(|a| a.to_ascii_lowercase());
    let mut all = Vec::with_capacity(cats.len() + 1);
    all.push(String::new());
    all.extend(cats);
    all
}

/// Filters `state.apps.entries` by active category, installed-only toggle, and search query.
fn filtered_apps(state: &UiState) -> Vec<&AppEntry> {
    let cat = state.apps.category_filter.trim();
    let all_cats = cat.is_empty() || cat == "__all";
    let query = state.apps.search_query.trim().to_ascii_lowercase();
    state
        .apps
        .entries
        .iter()
        .filter(|app| {
            if !all_cats && !app.category.eq_ignore_ascii_case(cat) {
                return false;
            }
            if state.apps.installed_only && !app.installed {
                return false;
            }
            if !query.is_empty() {
                let matches_any = app.name.to_ascii_lowercase().contains(&query)
                    || app.full_name.to_ascii_lowercase().contains(&query)
                    || app.description.to_ascii_lowercase().contains(&query)
                    || app.category.to_ascii_lowercase().contains(&query);
                if !matches_any {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Returns the most relevant job for `app_name`, preferring active jobs and falling back to the
/// newest finished job.
fn job_for_app<'a>(jobs: &'a [AppJobInfo], app_name: &str) -> Option<&'a AppJobInfo> {
    jobs.iter()
        .rev()
        .find(|j| j.app == app_name && j.is_active())
        .or_else(|| jobs.iter().rev().find(|j| j.app == app_name))
}

/// Returns the most relevant banner job across the catalog (active first, else most recent).
fn active_banner_job(jobs: &[AppJobInfo]) -> Option<&AppJobInfo> {
    jobs.iter()
        .rev()
        .find(|j| j.is_active())
        .or_else(|| jobs.last())
}

/// Returns the semantic accent tint and Phosphor icon associated with an application category.
fn app_category_style(category: &str, name: &str, palette: &ShellPalette) -> (Color, &'static str) {
    let lower = category.trim().to_ascii_lowercase();
    if lower.contains("browser") || lower.contains("internet") || lower.contains("network") {
        (palette.accent, icons::ui::WIFI)
    } else if lower.contains("game") {
        (Color::hex(0x9333ea), icons::ui::GAMEPAD)
    } else if lower.contains("dev") || lower.contains("ide") || lower.contains("code") {
        (Color::hex(0x0284c7), icons::ui::TERMINAL)
    } else if lower.contains("creative") || lower.contains("graphic") || lower.contains("design") {
        (Color::hex(0xdb2777), icons::ui::PALETTE)
    } else if lower.contains("audio") || lower.contains("video") || lower.contains("media") {
        (Color::hex(0xd97706), icons::ui::VIDEO)
    } else if lower == "ai" || lower.contains("machine") {
        (Color::hex(0x059669), icons::ui::SPARKLE)
    } else if lower.contains("office") || lower.contains("product") {
        (Color::hex(0x4f46e5), icons::ui::LIST)
    } else if lower.contains("util") || lower.contains("system") || lower.contains("tool") {
        (Color::hex(0x475569), icons::ui::WRENCH)
    } else {
        const SWATCHES: [u32; 6] = [0x2563eb, 0x059669, 0x9333ea, 0xd97706, 0xdb2777, 0x0891b2];
        let hash = name
            .bytes()
            .fold(0_usize, |acc, b| acc.wrapping_add(usize::from(b)));
        (Color::hex(SWATCHES[hash % SWATCHES.len()]), icons::ui::GRID)
    }
}

/// Draws a real GPU RGBA8 application icon when available, or a themed color-coded medallion with
/// a crisp uppercase initial or category icon on CPU surfaces and before icons finish uploading.
fn draw_app_icon(
    canvas: &mut Canvas,
    rect: [f32; 4],
    entry: &AppEntry,
    palette: &ShellPalette,
    shell: UiShellId,
) {
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        (rect[2].min(rect[3]) * 0.24).clamp(6.0, 12.0)
    };
    if let Some(tex_id) = entry.icon_tex_id
        && canvas.is_gpu()
    {
        let backing = palette.surface_3.blend_over(palette.bg_canvas);
        canvas.rounded_rect(rect, radius, backing);
        canvas.image(rect, tex_id, radius, Color::WHITE);
        canvas.outline(rect, radius, 1.0, palette.border_subtle);
        return;
    }

    let (tint, cat_icon) = app_category_style(&entry.category, &entry.name, palette);
    let bottom = tint.lerp(palette.bg_canvas, 0.32);
    if shell == UiShellId::Vector01 {
        canvas.chamfer_rect(rect, 4.0, tint);
        canvas.chamfer_outline(rect, 4.0, 1.0, Color::rgba(255, 255, 255, 64));
    } else {
        canvas.grad_v(rect, radius, tint.lerp(Color::WHITE, 0.14), bottom);
        canvas.outline(rect, radius, 1.0, Color::rgba(255, 255, 255, 58));
    }
    let ink = contrast_ink(tint, palette);
    let display = if entry.full_name.is_empty() {
        entry.name.as_str()
    } else {
        entry.full_name.as_str()
    };
    if let Some(first) = display.trim().chars().next() {
        let initial = first.to_uppercase().to_string();
        let font_sz = clamp_f32(rect[3] * 0.44, 12.0, 22.0);
        let _ =
            canvas.text_clipped_face(rect, font_sz, Face::Bold, ink, TextAlign::Center, &initial);
    } else {
        let icon_sz = clamp_f32(rect[3] * 0.52, 14.0, 26.0);
        canvas.icon(rect, icon_sz, cat_icon, ink);
    }
}

/// Filters and sorts `state.files.entries` with directories first, then files alphabetically,
/// honoring `show_hidden` and `search_query`.
fn filtered_file_entries(state: &UiState) -> Vec<&FileEntry> {
    let query = state.files.search_query.trim().to_ascii_lowercase();
    let mut items: Vec<&FileEntry> = state
        .files
        .entries
        .iter()
        .filter(|entry| {
            if !state.files.show_hidden && entry.name.starts_with('.') {
                return false;
            }
            if !query.is_empty() && !entry.name.to_ascii_lowercase().contains(&query) {
                return false;
            }
            true
        })
        .collect();
    items.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    items
}

/// Builds clickable `(label, path)` breadcrumb segments for a remote directory path.
fn file_breadcrumbs(cwd: &str) -> Vec<(String, String)> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed == "/" {
        let root_path = if trimmed == "/" {
            "/".to_owned()
        } else {
            String::new()
        };
        return vec![("Home".to_owned(), root_path)];
    }
    let absolute = trimmed.starts_with('/');
    let mut crumbs = vec![(
        "Home".to_owned(),
        if absolute {
            "/".to_owned()
        } else {
            String::new()
        },
    )];
    let mut acc = String::new();
    for seg in trimmed.split('/').filter(|s| !s.is_empty()) {
        if absolute {
            acc.push('/');
            acc.push_str(seg);
        } else {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
        }
        crumbs.push((seg.to_owned(), acc.clone()));
    }
    crumbs
}

/// Computes the modal body rectangle `[x, y, w, h]` for `kind` inside `metrics`, matching
/// [`draw_modal`].
fn modal_body_rect(kind: ModalKind, metrics: &DisplayMetrics) -> [f32; 4] {
    let safe = metrics.safe_rect();
    let compact_h = safe[3] < 460.0;
    let pad = if metrics.is_compact() || compact_h {
        8.0
    } else {
        16.0
    };
    let avail_w = (safe[2] - pad * 2.0).max(180.0_f32.min(safe[2]));
    let avail_h = (safe[3] - pad * 2.0).max(160.0_f32.min(safe[3]));
    let card_w = avail_w.min(modal_preferred_width(kind));
    let card_h = avail_h.min(modal_preferred_height(kind, metrics.touch));
    let card_x = safe[0] + (safe[2] - card_w) * 0.5;
    let card_y = safe[1] + (safe[3] - card_h) * 0.5;
    let inner = if compact_h { 10.0_f32 } else { 14.0_f32 };
    let btn_h: f32 = if metrics.touch {
        if compact_h { 44.0 } else { 46.0 }
    } else {
        36.0
    };
    let body_y = card_y + inner + btn_h + 18.0;
    let body_w = (card_w - inner * 2.0).max(40.0);
    let body_h = (card_y + card_h - inner - body_y).max(40.0);
    [card_x + inner, body_y, body_w, body_h]
}

/// Computes `(cols, visible_rows, card_h)` for the Apps modal catalog grid.
fn apps_grid_metrics(body_w: f32, grid_h: f32, touch: bool) -> (usize, usize, f32) {
    let cols = if body_w >= 900.0 {
        4
    } else if body_w >= 640.0 {
        3
    } else if body_w >= 460.0 {
        2
    } else {
        1
    };
    let gap = 8.0_f32;
    let target_h = if touch { 92.0 } else { 88.0 };
    let card_h = if grid_h < target_h {
        grid_h.clamp(48.0, target_h)
    } else {
        target_h
    };
    let rows = ((grid_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
    (cols, rows, card_h)
}

/// Computes the maximum valid row scroll offset for the Apps catalog grid.
pub fn apps_max_scroll_offset(state: &UiState, metrics: &DisplayMetrics) -> usize {
    let body = modal_body_rect(ModalKind::Apps, metrics);
    let filtered_len = filtered_apps(state).len();
    if filtered_len == 0 {
        return 0;
    }
    let btn_h = if metrics.touch {
        if metrics.is_phone_landscape() {
            44.0
        } else {
            48.0
        }
    } else {
        32.0
    };
    let gap = if metrics.is_phone_landscape() {
        6.0_f32
    } else {
        8.0_f32
    };
    let toolbar_rows = if body[2] < 520.0 { 2.0 } else { 1.0 };
    let mut used = toolbar_rows * (btn_h + gap);
    if active_banner_job(&state.apps.jobs).is_some() {
        used += btn_h + gap;
    }
    if collect_app_categories(&state.apps.entries).len() > 1 {
        used += btn_h + gap;
    }
    let grid_h = (body[3] - used).max(48.0);
    let (cols, visible_rows, _) = apps_grid_metrics(body[2], grid_h, metrics.touch);
    let total_rows = filtered_len.div_ceil(cols);
    total_rows.saturating_sub(visible_rows)
}

/// Computes `(cols, visible_rows, item_h)` for the Files modal directory listing.
fn files_list_metrics(
    body_w: f32,
    list_h: f32,
    grid_view: bool,
    touch: bool,
) -> (usize, usize, f32) {
    let gap = 6.0_f32;
    if grid_view {
        let cols = if body_w >= 740.0 {
            4
        } else if body_w >= 520.0 {
            3
        } else if body_w >= 320.0 {
            2
        } else {
            1
        };
        let target_h = if touch { 84.0 } else { 82.0 };
        let card_h = if list_h < target_h {
            list_h.clamp(48.0, target_h)
        } else {
            target_h
        };
        let rows = ((list_h + gap) / (card_h + gap)).floor().max(1.0) as usize;
        (cols, rows, card_h)
    } else {
        let row_h = if touch { 46.0 } else { 36.0 };
        let rows = ((list_h + gap) / (row_h + gap)).floor().max(1.0) as usize;
        (1, rows, row_h)
    }
}

/// Computes the maximum valid row scroll offset for the Files directory listing.
pub fn files_max_scroll_offset(state: &UiState, metrics: &DisplayMetrics) -> usize {
    let body = modal_body_rect(ModalKind::Files, metrics);
    let filtered_len = filtered_file_entries(state).len();
    if filtered_len == 0 {
        return 0;
    }
    let btn_h = if metrics.touch {
        if metrics.is_phone_landscape() {
            44.0
        } else {
            46.0
        }
    } else {
        32.0
    };
    let gap = 6.0_f32;
    let toolbar_rows = if body[2] < 520.0 { 4.0 } else { 2.0 };
    let mut used = toolbar_rows * (btn_h + gap) + (btn_h + gap);
    if state.files.new_folder_open {
        used += btn_h + gap;
    }
    let list_h = (body[3] - used).max(44.0);
    let (cols, visible_rows, _) =
        files_list_metrics(body[2], list_h, state.files.grid_view, metrics.touch);
    let total_rows = filtered_len.div_ceil(cols);
    total_rows.saturating_sub(visible_rows)
}

/// Draws a themed recessed search or text input box with optional right-aligned Clear button.
#[expect(
    clippy::too_many_arguments,
    reason = "reusable search input helper takes id, clear id, text, placeholder, and layout bounds"
)]
fn draw_search_input_box(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
    input_id: &str,
    clear_id: Option<&str>,
    value: &str,
    placeholder: &str,
    icon: &str,
    focused_id: Option<&str>,
    touch: bool,
) {
    let shell = state.active_shell;
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);
    let clear_w = if clear_id.is_some() && !value.is_empty() {
        if touch { 44.0 } else { 34.0 }
    } else {
        0.0
    };
    let clear_gap = if clear_w > 0.0 { 6.0 } else { 0.0 };
    let input_rect = [
        rect[0],
        rect[1],
        (rect[2] - clear_w - clear_gap).max(44.0),
        rect[3],
    ];
    let is_focused = focused_id == Some(input_id);
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        9.0
    };

    if is_focused {
        canvas.focus_glow(input_rect, radius, 8.0, palette.focus_halo.with_alpha(140));
    }
    draw_elevated_panel(
        canvas,
        shell,
        input_rect,
        PanelStyle {
            radius,
            fill_top: surface_3,
            fill_bot: surface_3,
            border: if is_focused {
                palette.focus_halo
            } else {
                palette.border_strong
            },
            border_width: if is_focused { 2.0 } else { 1.0 },
            specular_alpha: 16,
            shadow: Color::TRANSPARENT,
            accent_bar: None,
        },
    );

    let icon_sz = 15.0_f32;
    canvas.icon(
        [
            input_rect[0] + 10.0,
            input_rect[1] + (input_rect[3] - icon_sz) * 0.5,
            icon_sz,
            icon_sz,
        ],
        icon_sz,
        icon,
        if is_focused {
            palette.focus_halo
        } else {
            palette.text_muted
        },
    );

    let (face, display_text, ink) = if value.is_empty() {
        (Face::Regular, placeholder, palette.text_muted)
    } else {
        (Face::MonoBold, value, palette.text_primary)
    };
    let text_x = input_rect[0] + 30.0;
    let text_w = (input_rect[2] - 38.0).max(12.0);
    let fitted = fit_text_face(face, display_text, text_w, 12.5);
    canvas.tag_element(
        input_id,
        ElementRole::Input,
        placeholder,
        input_rect,
        is_focused,
        true,
        Some(ink),
        Some(surface_3),
    );
    let _ = canvas.text_clipped_face(
        [
            text_x,
            input_rect[1] + 2.0,
            text_w,
            (input_rect[3] - 4.0).max(16.0),
        ],
        12.5,
        face,
        ink,
        TextAlign::Left,
        &fitted,
    );

    if let Some(cid) = clear_id
        && clear_w > 0.0
    {
        let clear_rect = [
            input_rect[0] + input_rect[2] + clear_gap,
            rect[1],
            clear_w,
            rect[3],
        ];
        let clear_focused = focused_id == Some(cid);
        let bg = if clear_focused || state.hovered_id.as_deref() == Some(cid) {
            palette.accent_soft.blend_over(surface_3)
        } else {
            palette.surface_2.blend_over(palette.bg_canvas)
        };
        let cink = contrast_ink(bg, palette);
        if clear_focused {
            canvas.focus_glow(clear_rect, radius, 7.0, palette.focus_halo.with_alpha(138));
        }
        draw_elevated_panel(
            canvas,
            shell,
            clear_rect,
            PanelStyle {
                radius,
                fill_top: bg,
                fill_bot: bg,
                border: if clear_focused {
                    palette.focus_halo
                } else {
                    palette.border_subtle
                },
                border_width: if clear_focused { 2.0 } else { 1.0 },
                specular_alpha: 16,
                shadow: Color::TRANSPARENT,
                accent_bar: None,
            },
        );
        canvas.tag_element(
            cid,
            ElementRole::Button,
            "Clear search",
            clear_rect,
            clear_focused,
            true,
            Some(cink),
            Some(bg),
        );
        canvas.icon(clear_rect, 14.0, icons::ui::CLOSE, cink);
    }
}

/// Draws a themed centered empty, loading, or error state panel with an optional action button.
#[expect(
    clippy::too_many_arguments,
    reason = "empty/error state helper accepts icon, tint, title, subtitle, and optional CTA button"
)]
fn draw_modal_state_card(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
    icon: &str,
    tint: Color,
    heading: &str,
    detail: &str,
    action: Option<(&str, &str)>,
    focused_id: Option<&str>,
    touch: bool,
) {
    let shell = state.active_shell;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let radius = if shell == UiShellId::Vector01 {
        5.0
    } else {
        12.0
    };
    draw_elevated_panel(
        canvas,
        shell,
        rect,
        PanelStyle {
            radius,
            fill_top: surface_2.lerp(Color::WHITE, if state.theme_dark { 0.04 } else { 0.22 }),
            fill_bot: surface_2,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: 20,
            shadow: Color::TRANSPARENT,
            accent_bar: Some(tint),
        },
    );

    let btn_h = if touch { 44.0 } else { 34.0 };
    let pad = 16.0_f32;
    let inner_w = (rect[2] - pad * 2.0).max(40.0);
    let has_action = action.is_some();
    let show_medallion = rect[3] >= 136.0;
    let medallion_h = if show_medallion { 36.0 } else { 0.0 };
    let content_h = if has_action {
        medallion_h + 22.0 + 22.0 + btn_h + 6.0
    } else {
        medallion_h + 22.0 + 18.0
    };
    let mut cy = rect[1] + ((rect[3] - content_h) * 0.5).max(8.0);

    if show_medallion {
        let med_sz = 28.0_f32;
        let med_rect = [rect[0] + (rect[2] - med_sz) * 0.5, cy, med_sz, med_sz];
        let (ifg, ibg, iborder) = tinted_badge_colors(tint, surface_2, palette);
        canvas.rounded_rect(med_rect, 8.0, ibg);
        canvas.outline(med_rect, 8.0, 1.0, iborder);
        canvas.icon(med_rect, 15.0, icon, ifg);
        cy += med_sz + 8.0;
    }

    let h_fit = fit_text_face(Face::Bold, heading, inner_w, 13.5);
    let _ = canvas.text_clipped_face(
        [rect[0] + pad, cy, inner_w, 20.0],
        13.5,
        Face::Bold,
        palette.text_primary,
        TextAlign::Center,
        &h_fit,
    );
    cy += 22.0;

    if !detail.is_empty() && cy + 18.0 <= rect[1] + rect[3] - 6.0 {
        let d_fit = fit_text(detail, inner_w, 11.5);
        let _ = canvas.text_clipped_face(
            [rect[0] + pad, cy, inner_w, 18.0],
            11.5,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Center,
            &d_fit,
        );
        cy += 22.0;
    }

    if let Some((aid, alabel)) = action
        && cy + btn_h <= rect[1] + rect[3] - 4.0
    {
        let bw = clamp_f32(inner_w, 112.0, 168.0);
        let bx = rect[0] + (rect[2] - bw) * 0.5;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: aid,
                role: ElementRole::Button,
                label: alabel,
                icon: Some(icons::ui::REPEAT),
                rect: [bx, cy, bw, btn_h],
                focused: focused_id == Some(aid),
                active: state.hovered_id.as_deref() == Some(aid),
                primary: true,
            },
        );
    }
}

/// Splits `text` into up to `max_lines` word-wrapped lines that fit within `max_width`.
fn wrap_text_lines(
    canvas: &Canvas,
    face: Face,
    font_size: f32,
    text: &str,
    max_width: f32,
    max_lines: usize,
) -> Vec<String> {
    if text.trim().is_empty() || max_width <= 8.0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if canvas.measure_text_face(face, font_size, &candidate).0 <= max_width {
            current = candidate;
        } else {
            if !current.is_empty() {
                lines.push(current);
                if lines.len() >= max_lines {
                    return lines;
                }
            }
            current = fit_text_face(face, word, max_width, font_size);
        }
    }
    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    if lines.len() == max_lines
        && let Some(last) = lines.last_mut()
    {
        *last = fit_text_face(face, last, max_width, font_size);
    }
    lines
}

/// Renders the pure-Rust themed remote file manager modal backed by [`UiState::files`].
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
    let touch = metrics.touch;
    let btn_h: f32 = if touch {
        if metrics.is_phone_landscape() {
            44.0
        } else {
            46.0
        }
    } else {
        32.0
    };
    let gap = 6.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let mut cursor_y = body[1];

    // Responsive 2-row (wide/landscape) or stacked 2-column (narrow portrait) toolbar so every
    // button label reads cleanly without ellipsis truncation across desktop and mobile.
    let view_label = if state.files.grid_view {
        "List"
    } else {
        "Grid"
    };
    let view_icon = if state.files.grid_view {
        icons::ui::LIST
    } else {
        icons::ui::GRID
    };
    let zip_cwd_id = format!("files:download_zip:{}", state.files.cwd);
    let mut action_btns: Vec<(&str, &str, &str, bool, bool)> = vec![(
        "files:mkdir_open",
        "New Folder",
        icons::ui::FOLDER,
        state.files.new_folder_open,
        false,
    )];
    if flags.file_upload {
        action_btns.push((
            "files:upload",
            "Upload",
            icons::ui::FOLDER,
            state.hovered_id.as_deref() == Some("files:upload"),
            true,
        ));
    }
    if flags.file_download {
        action_btns.push((
            zip_cwd_id.as_str(),
            "Download ZIP",
            icons::ui::FOLDER,
            state.hovered_id.as_deref() == Some(zip_cwd_id.as_str()),
            false,
        ));
    }
    action_btns.push((
        "files:refresh",
        "Refresh",
        icons::ui::REPEAT,
        state.hovered_id.as_deref() == Some("files:refresh"),
        false,
    ));

    if body[2] >= 520.0 {
        // Row 1: Search bar + View toggle + Hidden toggle.
        let view_w = button_min_width(canvas, "Grid", true, btn_h)
            .max(button_min_width(canvas, "List", true, btn_h));
        let hidden_w = button_min_width(canvas, "Hidden", true, btn_h);
        let search_w = (body[2] - view_w - hidden_w - gap * 2.0).max(120.0);
        draw_search_input_box(
            canvas,
            state,
            palette,
            [body[0], cursor_y, search_w, btn_h],
            "files:search",
            Some("files:clear_search"),
            &state.files.search_query,
            "Type to filter files...",
            icons::ui::SEARCH,
            focused_id,
            touch,
        );

        let view_x = body[0] + search_w + gap;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:toggle_view",
                role: ElementRole::Button,
                label: view_label,
                icon: Some(view_icon),
                rect: [view_x, cursor_y, view_w, btn_h],
                focused: focused_id == Some("files:toggle_view"),
                active: state.files.grid_view,
                primary: false,
            },
        );
        let hidden_x = view_x + view_w + gap;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:toggle_hidden",
                role: ElementRole::Toggle,
                label: "Hidden",
                icon: Some(icons::ui::EYE),
                rect: [
                    hidden_x,
                    cursor_y,
                    (body[0] + body[2] - hidden_x).max(hidden_w),
                    btn_h,
                ],
                focused: focused_id == Some("files:toggle_hidden"),
                active: state.files.show_hidden,
                primary: false,
            },
        );
        cursor_y += btn_h + gap;

        // Row 2: New Folder + Upload + Download ZIP + Refresh evenly spaced with full labels.
        let cnt = action_btns.len();
        let bw = (body[2] - gap * ((cnt - 1) as f32)) / (cnt as f32);
        for (idx, (id, lbl, icon, active, primary)) in action_btns.into_iter().enumerate() {
            let bx = body[0] + (idx as f32) * (bw + gap);
            let w = if idx + 1 == cnt {
                (body[0] + body[2] - bx).max(bw)
            } else {
                bw
            };
            draw_button(
                canvas,
                palette,
                shell,
                state.theme_dark,
                ModalButtonSpec {
                    id,
                    role: ElementRole::Button,
                    label: lbl,
                    icon: Some(icon),
                    rect: [bx, cursor_y, w, btn_h],
                    focused: focused_id == Some(id),
                    active,
                    primary,
                },
            );
        }
        cursor_y += btn_h + gap;
    } else {
        // Compact mobile portrait layout: full-width search bar followed by spacious 2-column
        // rows so every button keeps >= 46px height and zero truncated text.
        draw_search_input_box(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], btn_h],
            "files:search",
            Some("files:clear_search"),
            &state.files.search_query,
            "Type to filter files...",
            icons::ui::SEARCH,
            focused_id,
            touch,
        );
        cursor_y += btn_h + gap;

        let half_w = (body[2] - gap) * 0.5;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:toggle_view",
                role: ElementRole::Button,
                label: view_label,
                icon: Some(view_icon),
                rect: [body[0], cursor_y, half_w, btn_h],
                focused: focused_id == Some("files:toggle_view"),
                active: state.files.grid_view,
                primary: false,
            },
        );
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:toggle_hidden",
                role: ElementRole::Toggle,
                label: "Hidden",
                icon: Some(icons::ui::EYE),
                rect: [
                    body[0] + half_w + gap,
                    cursor_y,
                    body[2] - half_w - gap,
                    btn_h,
                ],
                focused: focused_id == Some("files:toggle_hidden"),
                active: state.files.show_hidden,
                primary: false,
            },
        );
        cursor_y += btn_h + gap;

        for row in action_btns.chunks(2) {
            let cnt = row.len();
            let bw = (body[2] - gap * ((cnt - 1) as f32)) / (cnt as f32);
            for (idx, &(id, lbl, icon, active, primary)) in row.iter().enumerate() {
                let bx = body[0] + (idx as f32) * (bw + gap);
                let w = if idx + 1 == cnt {
                    (body[0] + body[2] - bx).max(bw)
                } else {
                    bw
                };
                draw_button(
                    canvas,
                    palette,
                    shell,
                    state.theme_dark,
                    ModalButtonSpec {
                        id,
                        role: ElementRole::Button,
                        label: lbl,
                        icon: Some(icon),
                        rect: [bx, cursor_y, w, btn_h],
                        focused: focused_id == Some(id),
                        active,
                        primary,
                    },
                );
            }
            cursor_y += btn_h + gap;
        }
    }

    // Row 2: Breadcrumb navigation bar (`Up` + clickable `Home -> sub -> inner` pills).
    let crumb_h = if touch { 44.0 } else { 30.0 };
    let can_up = !state.files.cwd.is_empty() && state.files.cwd != "/";
    let mut cx = body[0];
    if can_up {
        let up_w = if touch { 58.0 } else { 54.0 };
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:up",
                role: ElementRole::Button,
                label: "Up",
                icon: None,
                rect: [cx, cursor_y, up_w, crumb_h],
                focused: focused_id == Some("files:up"),
                active: state.hovered_id.as_deref() == Some("files:up"),
                primary: false,
            },
        );
        cx += up_w + gap;
    }

    let crumbs = file_breadcrumbs(&state.files.cwd);
    let max_right = body[0] + body[2];
    let min_crumb_w = if touch { 52.0 } else { 44.0 };
    let sep_w = 12.0_f32;
    let mut visible_crumbs: Vec<(String, String, f32)> = Vec::new();
    for (label, path) in &crumbs {
        let natural =
            (canvas.measure_text_face(Face::Bold, 11.5, label).0 + 20.0).clamp(min_crumb_w, 150.0);
        visible_crumbs.push((label.clone(), path.clone(), natural));
    }
    // Keep Home + trailing segments if path is deeply nested.
    while visible_crumbs.len() > 2 {
        let total: f32 = visible_crumbs.iter().map(|c| c.2).sum::<f32>()
            + sep_w * ((visible_crumbs.len() - 1) as f32);
        if cx + total <= max_right {
            break;
        }
        visible_crumbs.remove(1);
    }

    let crumb_len = visible_crumbs.len();
    for (idx, (label, path, mut cw)) in visible_crumbs.into_iter().enumerate() {
        let avail = (max_right - cx).max(0.0);
        if avail < min_crumb_w {
            break;
        }
        cw = cw.min(avail);
        let cid = format!("files:cd:{path}");
        let is_last = idx + 1 == crumb_len;
        let is_focused = focused_id == Some(cid.as_str());
        let bg = if is_last || is_focused {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let ink = contrast_ink(bg, palette);
        let radius = if shell == UiShellId::Vector01 {
            4.0
        } else {
            8.0
        };
        let crect = [cx, cursor_y, cw, crumb_h];
        if is_focused {
            canvas.focus_glow(crect, radius, 6.0, palette.focus_halo.with_alpha(132));
        }
        canvas.rounded_rect(crect, radius, bg);
        canvas.outline(
            crect,
            radius,
            if is_focused { 2.0 } else { 1.0 },
            if is_focused {
                palette.focus_halo
            } else if is_last {
                palette.accent
            } else {
                palette.border_subtle
            },
        );
        canvas.tag_element(
            &cid,
            ElementRole::Chip,
            &label,
            crect,
            is_focused,
            true,
            Some(ink),
            Some(bg),
        );
        let fitted = fit_text_face(
            if is_last { Face::Bold } else { Face::Regular },
            &label,
            (cw - 12.0).max(8.0),
            11.5,
        );
        let _ = canvas.text_clipped_face(
            [
                crect[0] + 6.0,
                crect[1] + 2.0,
                (cw - 12.0).max(8.0),
                crumb_h - 4.0,
            ],
            11.5,
            if is_last { Face::Bold } else { Face::Regular },
            ink,
            TextAlign::Center,
            &fitted,
        );
        cx += cw;
        if !is_last && cx + sep_w + min_crumb_w <= max_right {
            canvas.icon(
                [cx, cursor_y + (crumb_h - 11.0) * 0.5, sep_w, 11.0],
                11.0,
                icons::ui::CHEVRON_RIGHT,
                palette.text_muted,
            );
            cx += sep_w;
        }
    }
    cursor_y += crumb_h + gap;

    // Optional Row 3: Inline New Folder creation bar.
    if state.files.new_folder_open {
        let cancel_w = if touch { 80.0 } else { 74.0 };
        let create_w = if touch { 84.0 } else { 78.0 };
        let input_w = (body[2] - create_w - cancel_w - gap * 2.0).max(96.0);
        draw_search_input_box(
            canvas,
            state,
            palette,
            [body[0], cursor_y, input_w, btn_h],
            "files:mkdir_input",
            None,
            &state.files.new_folder_name,
            "New folder name...",
            icons::ui::FOLDER,
            focused_id,
            touch,
        );
        let create_x = body[0] + input_w + gap;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:mkdir_confirm",
                role: ElementRole::Button,
                label: "Create",
                icon: None,
                rect: [create_x, cursor_y, create_w, btn_h],
                focused: focused_id == Some("files:mkdir_confirm"),
                active: false,
                primary: true,
            },
        );
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "files:mkdir_cancel",
                role: ElementRole::Button,
                label: "Cancel",
                icon: None,
                rect: [create_x + create_w + gap, cursor_y, cancel_w, btn_h],
                focused: focused_id == Some("files:mkdir_cancel"),
                active: false,
                primary: false,
            },
        );
        cursor_y += btn_h + gap;
    }

    let rem_h = (body[1] + body[3] - cursor_y).max(0.0);
    if rem_h < 44.0 {
        return;
    }

    if state.files.loading {
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::FOLDER,
            palette.accent,
            "Loading directory...",
            "Fetching files from remote session.",
            None,
            focused_id,
            touch,
        );
        return;
    }

    if let Some(err) = &state.files.error {
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::WARNING,
            palette.danger,
            "Unable to open directory",
            err,
            Some(("files:refresh", "Retry")),
            focused_id,
            touch,
        );
        return;
    }

    let visible = filtered_file_entries(state);
    if visible.is_empty() {
        let (heading, detail, action) = if !state.files.search_query.trim().is_empty() {
            (
                "No matching files",
                "Adjust or clear your filter to see all directory items.",
                Some(("files:clear_search", "Clear Filter")),
            )
        } else {
            (
                "This folder is empty",
                "Upload files or create a new folder to get started.",
                Some(("files:refresh", "Refresh")),
            )
        };
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::FOLDER,
            palette.accent,
            heading,
            detail,
            action,
            focused_id,
            touch,
        );
        return;
    }

    // Smooth continuous pixel scrolling with rubber-band bounce and O(1) viewport culling.
    let list_viewport = [body[0], cursor_y, body[2], rem_h];
    let (cols, item_h) = if state.files.grid_view {
        let cols = if body[2] >= 740.0 {
            4
        } else if body[2] >= 520.0 {
            3
        } else if body[2] >= 320.0 {
            2
        } else {
            1
        };
        let target_h = if touch { 84.0 } else { 82.0 };
        (cols, target_h)
    } else {
        let row_h = if touch {
            if metrics.is_phone_landscape() {
                44.0
            } else {
                46.0
            }
        } else {
            36.0
        };
        (1, row_h)
    };
    let total_rows = visible.len().div_ceil(cols);
    let row_stride = item_h + gap;
    let total_content_h = if total_rows == 0 {
        0.0
    } else {
        (total_rows as f32) * item_h + ((total_rows - 1) as f32) * gap
    };
    canvas.register_scroll_area("files", list_viewport, total_content_h);

    let scrollbar_gutter = if total_content_h > list_viewport[3] + 1.0 {
        10.0
    } else {
        0.0
    };
    let content_w = (list_viewport[2] - scrollbar_gutter).max(60.0);
    let scroll_y = state.files_scroll.visual_offset();
    let cull_top = list_viewport[1] - 40.0;
    let cull_bot = list_viewport[1] + list_viewport[3] + 40.0;
    let first_row = (((cull_top - list_viewport[1] + scroll_y) / row_stride)
        .floor()
        .max(0.0) as usize)
        .min(total_rows);
    let last_row = (((cull_bot - list_viewport[1] + scroll_y) / row_stride)
        .ceil()
        .max(0.0) as usize)
        .clamp(first_row, total_rows);

    let row_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };

    canvas.push_clip(list_viewport);
    if state.files.grid_view {
        let card_w = (content_w - gap * ((cols - 1) as f32)) / (cols as f32);
        let zip_w = if touch { 48.0 } else { 44.0 };
        for row in first_row..last_row {
            let y = list_viewport[1] + (row as f32) * row_stride - scroll_y;
            if y + item_h < cull_top || y > cull_bot {
                continue;
            }
            let row_start = row * cols;
            let row_end = (row_start + cols).min(visible.len());
            for (col, entry) in visible[row_start..row_end].iter().enumerate() {
                let x = list_viewport[0] + (col as f32) * (card_w + gap);
                let show_zip = entry.is_dir && flags.file_download && card_w >= 120.0;
                let main_w = if show_zip {
                    (card_w - zip_w - 4.0).max(52.0)
                } else {
                    card_w
                };
                let main_rect = [x, y, main_w, item_h];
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
                    canvas.focus_glow(
                        main_rect,
                        row_radius,
                        8.0,
                        palette.focus_halo.with_alpha(138),
                    );
                }
                draw_elevated_panel(
                    canvas,
                    shell,
                    main_rect,
                    PanelStyle {
                        radius: row_radius,
                        fill_top: bg.lerp(Color::WHITE, if state.theme_dark { 0.05 } else { 0.24 }),
                        fill_bot: bg,
                        border: if is_focused {
                            palette.focus_halo
                        } else {
                            palette.border_subtle
                        },
                        border_width: if is_focused { 2.0 } else { 1.0 },
                        specular_alpha: 20,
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
                        ElementRole::Card,
                        &entry.name,
                        main_rect,
                        is_focused,
                        true,
                        Some(ink),
                        Some(bg),
                    );
                }
                let icon_sz = if item_h >= 72.0 { 26.0 } else { 20.0 };
                let (ifg, ibg, iborder) = tinted_badge_colors(
                    if entry.is_dir {
                        palette.accent
                    } else {
                        palette.focus_halo
                    },
                    bg,
                    palette,
                );
                let icon_box = [x + 10.0, y + 8.0, icon_sz, icon_sz];
                canvas.rounded_rect(icon_box, 6.0, ibg);
                canvas.outline(icon_box, 6.0, 1.0, iborder);
                canvas.icon(
                    icon_box,
                    14.0,
                    if entry.is_dir {
                        icons::ui::FOLDER
                    } else {
                        icons::ui::LIST
                    },
                    ifg,
                );

                let name_y = if item_h >= 72.0 { y + 38.0 } else { y + 6.0 };
                let name_x = if item_h >= 72.0 {
                    x + 10.0
                } else {
                    x + 14.0 + icon_sz
                };
                let name_w = (x + main_w - 8.0 - name_x).max(20.0);
                let fitted_name = fit_text_face(Face::Bold, &entry.name, name_w, 12.0);
                let _ = canvas.text_clipped_face(
                    [name_x, name_y, name_w, 17.0],
                    12.0,
                    Face::Bold,
                    ink,
                    TextAlign::Left,
                    &fitted_name,
                );

                let meta_y = name_y + 18.0;
                if meta_y + 15.0 <= y + item_h - 4.0 {
                    let meta = if entry.is_dir {
                        "Folder".to_owned()
                    } else {
                        let sz = entry.size.map_or_else(String::new, format_bytes);
                        if flags.file_download {
                            if sz.is_empty() {
                                "Download".to_owned()
                            } else {
                                format!("{sz} \u{00B7} DL")
                            }
                        } else {
                            sz
                        }
                    };
                    let fitted_meta = fit_text_face(Face::Mono, &meta, name_w, 10.5);
                    let _ = canvas.text_clipped_face(
                        [name_x, meta_y, name_w, 15.0],
                        10.5,
                        Face::Mono,
                        palette.text_secondary,
                        TextAlign::Left,
                        &fitted_meta,
                    );
                }

                if show_zip {
                    let zip_id = format!("files:download_zip:{}", entry.path);
                    draw_button(
                        canvas,
                        palette,
                        shell,
                        state.theme_dark,
                        ModalButtonSpec {
                            id: &zip_id,
                            role: ElementRole::Button,
                            label: "ZIP",
                            icon: None,
                            rect: [x + main_w + 4.0, y, zip_w, item_h],
                            focused: focused_id == Some(zip_id.as_str()),
                            active: state.hovered_id.as_deref() == Some(zip_id.as_str()),
                            primary: false,
                        },
                    );
                }
            }
        }
    } else {
        // Details List view.
        let zip_w = if touch { 68.0 } else { 64.0 };
        for (row, entry) in visible
            .iter()
            .enumerate()
            .skip(first_row)
            .take(last_row.saturating_sub(first_row))
        {
            let y = list_viewport[1] + (row as f32) * row_stride - scroll_y;
            if y + item_h < cull_top || y > cull_bot {
                continue;
            }
            let show_zip = entry.is_dir && flags.file_download;
            let row_w = if show_zip {
                (content_w - zip_w - gap).max(80.0)
            } else {
                content_w
            };
            let rect = [list_viewport[0], y, row_w, item_h];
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
                [rect[0] + 10.0, rect[1] + (item_h - 15.0) * 0.5, 15.0, 15.0],
                15.0,
                icon,
                if entry.is_dir { palette.accent } else { ink },
            );

            let mut right_edge = rect[0] + rect[2] - 10.0;
            if !entry.is_dir && flags.file_download && rect[2] >= 260.0 {
                let dl_h = 20.0_f32;
                let dl_w = badge_pill_width(canvas, "Download", dl_h).min(80.0);
                let (bfg, bbg, bborder) = tinted_badge_colors(palette.accent, bg, palette);
                ui_kit::badge_pill(
                    canvas,
                    [
                        right_edge - dl_w,
                        rect[1] + (item_h - dl_h) * 0.5,
                        dl_w,
                        dl_h,
                    ],
                    "Download",
                    bfg,
                    bbg,
                    bborder,
                );
                right_edge -= dl_w + 8.0;
            }

            let mtime_w = if rect[2] >= 520.0 && !entry.mtime.is_empty() {
                104.0
            } else {
                0.0
            };
            if mtime_w > 0.0 {
                let fitted_date = fit_text_face(Face::Mono, &entry.mtime, mtime_w, 10.5);
                let _ = canvas.text_clipped_face(
                    [
                        right_edge - mtime_w,
                        rect[1] + 4.0,
                        mtime_w,
                        (item_h - 8.0).max(15.0),
                    ],
                    10.5,
                    Face::Mono,
                    palette.text_muted,
                    TextAlign::Right,
                    &fitted_date,
                );
                right_edge -= mtime_w + 8.0;
            }

            let size_text = if entry.is_dir {
                "Folder".to_owned()
            } else {
                entry.size.map_or_else(String::new, format_bytes)
            };
            let size_w = if rect[2] >= 240.0 && !size_text.is_empty() {
                68.0
            } else {
                0.0
            };
            if size_w > 0.0 {
                let fitted_sz = fit_text_face(Face::Mono, &size_text, size_w, 11.0);
                let _ = canvas.text_clipped_face(
                    [
                        right_edge - size_w,
                        rect[1] + 4.0,
                        size_w,
                        (item_h - 8.0).max(15.0),
                    ],
                    11.0,
                    Face::Mono,
                    palette.text_secondary,
                    TextAlign::Right,
                    &fitted_sz,
                );
                right_edge -= size_w + 8.0;
            }

            let name_x = rect[0] + 32.0;
            let name_w = (right_edge - name_x).max(24.0);
            let name_face = if entry.is_dir {
                Face::Bold
            } else {
                Face::Regular
            };
            let fitted_name = fit_text_face(name_face, &entry.name, name_w, 12.5);
            let _ = canvas.text_clipped_face(
                [name_x, rect[1] + 4.0, name_w, (item_h - 8.0).max(16.0)],
                12.5,
                name_face,
                ink,
                TextAlign::Left,
                &fitted_name,
            );

            if show_zip {
                let zip_id = format!("files:download_zip:{}", entry.path);
                draw_button(
                    canvas,
                    palette,
                    shell,
                    state.theme_dark,
                    ModalButtonSpec {
                        id: &zip_id,
                        role: ElementRole::Button,
                        label: "ZIP",
                        icon: None,
                        rect: [list_viewport[0] + row_w + gap, y, zip_w, item_h],
                        focused: focused_id == Some(zip_id.as_str()),
                        active: state.hovered_id.as_deref() == Some(zip_id.as_str()),
                        primary: false,
                    },
                );
            }
        }
    }
    canvas.pop_clip();

    if total_content_h > list_viewport[3] + 1.0 {
        ui_kit::draw_scrollbar(
            canvas,
            list_viewport,
            state.files_scroll.pos,
            state.files_scroll.overscroll.offset,
            total_content_h,
            palette.accent.with_alpha(180),
            palette.surface_3.with_alpha(96),
        );
    }
}

/// Draws the compact active/recent job progress banner at the top of the Apps modal.
fn draw_apps_job_banner(
    canvas: &mut Canvas,
    state: &UiState,
    palette: &ShellPalette,
    rect: [f32; 4],
    job: &AppJobInfo,
    focused_id: Option<&str>,
    touch: bool,
) {
    let shell = state.active_shell;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let tint = if job.state.eq_ignore_ascii_case("failed") {
        palette.danger
    } else if job.state.eq_ignore_ascii_case("done") {
        palette.success
    } else if job.state.eq_ignore_ascii_case("canceled") {
        palette.warning
    } else {
        palette.accent
    };
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        10.0
    };
    let action_w = if touch { 84.0 } else { 78.0 };
    let info_w = (rect[2] - action_w - 6.0).max(80.0);
    let info_rect = [rect[0], rect[1], info_w, rect[3]];

    draw_elevated_panel(
        canvas,
        shell,
        info_rect,
        PanelStyle {
            radius,
            fill_top: surface_2,
            fill_bot: surface_2,
            border: tint.with_alpha(120),
            border_width: 1.0,
            specular_alpha: 18,
            shadow: Color::TRANSPARENT,
            accent_bar: Some(tint),
        },
    );

    let phase_str = job
        .phase
        .as_deref()
        .filter(|p| !p.is_empty())
        .unwrap_or(job.state.as_str());
    let pct_str = job
        .progress
        .map(|p| format!(" {:.0}%", clamp_f32(p * 100.0, 0.0, 100.0)))
        .unwrap_or_default();
    let title = format!(
        "{} {} \u{00B7} {}{}",
        job.op.to_uppercase(),
        job.app,
        phase_str,
        pct_str
    );
    let text_w = (info_w - 20.0).max(24.0);
    let fitted = fit_text_face(Face::MonoBold, &title, text_w, 11.0);
    let _ = canvas.text_clipped_face(
        [info_rect[0] + 10.0, info_rect[1] + 4.0, text_w, 16.0],
        11.0,
        Face::MonoBold,
        palette.text_primary,
        TextAlign::Left,
        &fitted,
    );

    // Compact progress bar along the lower edge of the banner.
    let bar_rect = [
        info_rect[0] + 10.0,
        info_rect[1] + info_rect[3] - 10.0,
        text_w,
        5.0,
    ];
    canvas.rounded_rect(
        bar_rect,
        2.5,
        palette.surface_3.blend_over(palette.bg_canvas),
    );
    let frac = if let Some(p) = job.progress {
        clamp_f32(p, 0.04, 1.0)
    } else if job.state.eq_ignore_ascii_case("done") {
        1.0
    } else if job.is_active() {
        0.45
    } else {
        1.0
    };
    let fill_w = (bar_rect[2] * frac).max(4.0);
    canvas.grad_h(
        [bar_rect[0], bar_rect[1], fill_w, bar_rect[3]],
        2.5,
        tint,
        palette.focus_halo,
    );

    let (btn_id, btn_label) = if job.is_active() {
        (format!("apps:job_cancel:{}", job.id), "Cancel")
    } else {
        (format!("apps:job_clear:{}", job.id), "Clear")
    };
    draw_button(
        canvas,
        palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: &btn_id,
            role: ElementRole::Button,
            label: btn_label,
            icon: None,
            rect: [rect[0] + info_w + 6.0, rect[1], action_w, rect[3]],
            focused: focused_id == Some(btn_id.as_str()),
            active: state.hovered_id.as_deref() == Some(btn_id.as_str()),
            primary: false,
        },
    );
}

/// Renders the per-application detail view and live package job console inside the Apps modal.
fn draw_apps_detail_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    app: &AppEntry,
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let touch = metrics.touch;
    let btn_h: f32 = if touch { 44.0 } else { 34.0 };
    let gap = 8.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);
    let mut cursor_y = body[1];

    // Top row: Back to Catalog + category and installed status badges.
    let back_w = clamp_f32(body[2] * 0.42, 136.0, 176.0);
    draw_button(
        canvas,
        palette,
        shell,
        state.theme_dark,
        ModalButtonSpec {
            id: "apps:back",
            role: ElementRole::Button,
            label: "Back to Catalog",
            icon: Some(icons::ui::ARROW_LEFT),
            rect: [body[0], cursor_y, back_w, btn_h],
            focused: focused_id == Some("apps:back"),
            active: state.hovered_id.as_deref() == Some("apps:back"),
            primary: false,
        },
    );

    let mut badge_right = body[0] + body[2];
    let badge_h = 22.0_f32;
    let badge_y = cursor_y + (btn_h - badge_h) * 0.5;
    let status_lbl = if app.installed {
        "INSTALLED"
    } else {
        "AVAILABLE"
    };
    let status_w = badge_pill_width(canvas, status_lbl, badge_h);
    if badge_right - status_w >= body[0] + back_w + 8.0 {
        let (bfg, bbg, bborder) = tinted_badge_colors(
            if app.installed {
                palette.success
            } else {
                palette.accent
            },
            surface_2,
            palette,
        );
        ui_kit::badge_pill(
            canvas,
            [badge_right - status_w, badge_y, status_w, badge_h],
            status_lbl,
            bfg,
            bbg,
            bborder,
        );
        badge_right -= status_w + 6.0;
    }
    let cat_lbl = format_category_label(&app.category);
    if !app.category.trim().is_empty() {
        let cat_w = badge_pill_width(canvas, &cat_lbl, badge_h);
        if badge_right - cat_w >= body[0] + back_w + 8.0 {
            ui_kit::badge_pill(
                canvas,
                [badge_right - cat_w, badge_y, cat_w, badge_h],
                &cat_lbl,
                palette.text_secondary,
                surface_2,
                palette.border_subtle,
            );
        }
    }
    cursor_y += btn_h + gap;

    // Hero card: large icon + title + package identifier + wrapped description.
    let compact_h = body[3] < 320.0;
    let hero_h = if compact_h { 76.0 } else { 112.0 };
    let hero_rect = [body[0], cursor_y, body[2], hero_h];
    let panel_r = if shell == UiShellId::Vector01 {
        5.0
    } else {
        12.0
    };
    draw_elevated_panel(
        canvas,
        shell,
        hero_rect,
        PanelStyle {
            radius: panel_r,
            fill_top: surface_2.lerp(Color::WHITE, if state.theme_dark { 0.05 } else { 0.24 }),
            fill_bot: surface_2,
            border: palette.border_subtle,
            border_width: 1.0,
            specular_alpha: 24,
            shadow: Color::TRANSPARENT,
            accent_bar: Some(if app.installed {
                palette.success
            } else {
                palette.accent
            }),
        },
    );

    let icon_sz = if compact_h { 48.0 } else { 64.0 };
    let icon_rect = [
        hero_rect[0] + 12.0,
        hero_rect[1] + (hero_h - icon_sz) * 0.5,
        icon_sz,
        icon_sz,
    ];
    draw_app_icon(canvas, icon_rect, app, palette, shell);

    let text_x = icon_rect[0] + icon_sz + 14.0;
    let text_w = (hero_rect[0] + hero_rect[2] - 12.0 - text_x).max(40.0);
    let title = if app.full_name.is_empty() {
        app.name.as_str()
    } else {
        app.full_name.as_str()
    };
    let fitted_title = fit_text_face(Face::Bold, title, text_w, 16.0);
    let _ = canvas.text_clipped_face(
        [text_x, hero_rect[1] + 10.0, text_w, 22.0],
        16.0,
        Face::Bold,
        palette.text_primary,
        TextAlign::Left,
        &fitted_title,
    );

    let pkg_line = format!("package: {}", app.name);
    let fitted_pkg = fit_text_face(Face::Mono, &pkg_line, text_w, 11.0);
    let _ = canvas.text_clipped_face(
        [text_x, hero_rect[1] + 34.0, text_w, 16.0],
        11.0,
        Face::Mono,
        palette.text_muted,
        TextAlign::Left,
        &fitted_pkg,
    );

    let desc_y = hero_rect[1] + 52.0;
    let desc_avail = (hero_rect[1] + hero_rect[3] - 6.0 - desc_y).max(0.0);
    let max_desc_lines = ((desc_avail / 17.0).floor() as usize).clamp(0, 3);
    if max_desc_lines > 0 && !app.description.trim().is_empty() {
        let wrapped = wrap_text_lines(
            canvas,
            Face::Regular,
            12.0,
            &app.description,
            text_w,
            max_desc_lines,
        );
        for (lidx, line) in wrapped.into_iter().enumerate() {
            let _ = canvas.text_clipped_face(
                [text_x, desc_y + (lidx as f32) * 17.0, text_w, 17.0],
                12.0,
                Face::Regular,
                palette.text_secondary,
                TextAlign::Left,
                &line,
            );
        }
    }
    cursor_y += hero_h + gap;

    // Action buttons gated on `state.apps.command_enabled`.
    if state.apps.command_enabled {
        let mut actions: Vec<(String, &str, &str, bool)> = Vec::new();
        if app.installed {
            actions.push((
                format!("apps:launch:{}", app.name),
                "Launch",
                icons::ui::PLAY,
                true,
            ));
            actions.push((
                format!("apps:update:{}", app.name),
                "Update",
                icons::ui::REPEAT,
                false,
            ));
            actions.push((
                format!("apps:remove:{}", app.name),
                "Remove",
                icons::ui::CLOSE,
                false,
            ));
        } else {
            actions.push((
                format!("apps:install:{}", app.name),
                "Install",
                icons::ui::SPARKLE,
                true,
            ));
        }
        let count = actions.len();
        let max_btn_w = if count == 1 { 188.0 } else { 164.0 };
        let bw = ((body[2] - gap * ((count - 1) as f32)) / (count as f32)).min(max_btn_w);
        for (idx, (aid, label, icon, primary)) in actions.into_iter().enumerate() {
            let bx = body[0] + (idx as f32) * (bw + gap);
            draw_button(
                canvas,
                palette,
                shell,
                state.theme_dark,
                ModalButtonSpec {
                    id: &aid,
                    role: ElementRole::Button,
                    label,
                    icon: Some(icon),
                    rect: [bx, cursor_y, bw, btn_h],
                    focused: focused_id == Some(aid.as_str()),
                    active: state.hovered_id.as_deref() == Some(aid.as_str()),
                    primary,
                },
            );
        }
    } else {
        let notice_rect = [body[0], cursor_y, body[2], btn_h];
        canvas.rounded_rect(notice_rect, panel_r, surface_3);
        canvas.outline(notice_rect, panel_r, 1.0, palette.border_subtle);
        canvas.icon(
            [
                notice_rect[0] + 12.0,
                notice_rect[1] + (btn_h - 15.0) * 0.5,
                15.0,
                15.0,
            ],
            15.0,
            icons::ui::LOCK,
            palette.text_muted,
        );
        let msg = fit_text(
            "App install and launch commands are disabled by server policy.",
            (body[2] - 42.0).max(20.0),
            12.0,
        );
        let _ = canvas.text_clipped_face(
            [
                notice_rect[0] + 34.0,
                notice_rect[1] + 4.0,
                (body[2] - 42.0).max(20.0),
                (btn_h - 8.0).max(16.0),
            ],
            12.0,
            Face::Regular,
            palette.text_secondary,
            TextAlign::Left,
            &msg,
        );
    }
    cursor_y += btn_h + gap;

    // Live Job Progress & Monospace Console Box when a job exists for this app.
    let rem_h = (body[1] + body[3] - cursor_y).max(0.0);
    if let Some(job) = job_for_app(&state.apps.jobs, &app.name)
        && rem_h >= btn_h + 12.0
    {
        draw_apps_job_banner(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], btn_h],
            job,
            focused_id,
            touch,
        );
        cursor_y += btn_h + gap;

        let console_h = (body[1] + body[3] - cursor_y).max(0.0);
        if console_h >= 34.0 {
            let console_rect = [body[0], cursor_y, body[2], console_h];
            draw_elevated_panel(
                canvas,
                shell,
                console_rect,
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
                    specular_alpha: 12,
                    shadow: Color::TRANSPARENT,
                    accent_bar: Some(palette.accent),
                },
            );

            let mut all_lines: Vec<&str> = job.lines.iter().map(String::as_str).collect();
            if !job.current.trim().is_empty() {
                all_lines.push(job.current.as_str());
            }
            if all_lines.is_empty() {
                all_lines.push("Waiting for job output...");
            }
            let line_h = 16.0_f32;
            let max_lines = ((console_h - 14.0) / line_h).floor().max(1.0) as usize;
            let skip = all_lines.len().saturating_sub(max_lines);
            let inner_w = (console_rect[2] - 24.0).max(20.0);
            for (idx, line) in all_lines.into_iter().skip(skip).enumerate() {
                let fitted = fit_text_face(Face::Mono, line, inner_w, 11.0);
                let _ = canvas.text_clipped_face(
                    [
                        console_rect[0] + 12.0,
                        console_rect[1] + 7.0 + (idx as f32) * line_h,
                        inner_w,
                        line_h,
                    ],
                    11.0,
                    Face::Mono,
                    palette.text_primary,
                    TextAlign::Left,
                    &fitted,
                );
            }
        }
    }
}

/// Renders the pure-Rust themed remote applications catalog modal backed by [`UiState::apps`].
fn draw_apps_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    // If an app is selected, render its Detail View + Live Job Console.
    if let Some(selected_name) = state.apps.selected_app.as_deref()
        && let Some(app) = state.apps.entries.iter().find(|e| e.name == selected_name)
    {
        draw_apps_detail_body(canvas, state, metrics, palette, body, app, focused_id);
        return;
    }

    let shell = state.active_shell;
    let touch = metrics.touch;
    let btn_h: f32 = if touch {
        if metrics.is_phone_landscape() {
            44.0
        } else {
            48.0
        }
    } else {
        32.0
    };
    let gap = if metrics.is_phone_landscape() {
        6.0_f32
    } else {
        8.0_f32
    };
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let mut cursor_y = body[1];

    // Toolbar Row: Live Search input + Installed filter pill + Refresh button.
    // Wraps cleanly into 2 spacious rows on narrow mobile portrait (< 520px) so no button
    // label is cramped or ellipsized and every touch target stays >= 48px.
    if body[2] >= 520.0 {
        let refresh_w = button_min_width(canvas, "Refresh", true, btn_h);
        let installed_w = button_min_width(canvas, "Installed", true, btn_h);
        let search_w = (body[2] - installed_w - refresh_w - gap * 2.0).max(120.0);
        draw_search_input_box(
            canvas,
            state,
            palette,
            [body[0], cursor_y, search_w, btn_h],
            "apps:search",
            Some("apps:clear_search"),
            &state.apps.search_query,
            "Type to search apps...",
            icons::ui::SEARCH,
            focused_id,
            touch,
        );
        let ix = body[0] + search_w + gap;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "apps:installed_only",
                role: ElementRole::Toggle,
                label: "Installed",
                icon: Some(icons::ui::CHECK_CIRCLE),
                rect: [ix, cursor_y, installed_w, btn_h],
                focused: focused_id == Some("apps:installed_only"),
                active: state.apps.installed_only,
                primary: false,
            },
        );
        let rx = ix + installed_w + gap;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "apps:refresh",
                role: ElementRole::Button,
                label: "Refresh",
                icon: Some(icons::ui::REPEAT),
                rect: [rx, cursor_y, (body[0] + body[2] - rx).max(refresh_w), btn_h],
                focused: focused_id == Some("apps:refresh"),
                active: state.hovered_id.as_deref() == Some("apps:refresh"),
                primary: false,
            },
        );
        cursor_y += btn_h + gap;
    } else {
        // Two-row compact toolbar on narrow portrait screens.
        draw_search_input_box(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], btn_h],
            "apps:search",
            Some("apps:clear_search"),
            &state.apps.search_query,
            "Type to search apps...",
            icons::ui::SEARCH,
            focused_id,
            touch,
        );
        cursor_y += btn_h + gap;
        let half_w = (body[2] - gap) * 0.5;
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "apps:installed_only",
                role: ElementRole::Toggle,
                label: "Installed",
                icon: Some(icons::ui::CHECK_CIRCLE),
                rect: [body[0], cursor_y, half_w, btn_h],
                focused: focused_id == Some("apps:installed_only"),
                active: state.apps.installed_only,
                primary: false,
            },
        );
        draw_button(
            canvas,
            palette,
            shell,
            state.theme_dark,
            ModalButtonSpec {
                id: "apps:refresh",
                role: ElementRole::Button,
                label: "Refresh",
                icon: Some(icons::ui::REPEAT),
                rect: [
                    body[0] + half_w + gap,
                    cursor_y,
                    body[2] - half_w - gap,
                    btn_h,
                ],
                focused: focused_id == Some("apps:refresh"),
                active: state.hovered_id.as_deref() == Some("apps:refresh"),
                primary: false,
            },
        );
        cursor_y += btn_h + gap;
    }

    // Active / Recent Jobs Banner.
    if let Some(job) = active_banner_job(&state.apps.jobs)
        && body[1] + body[3] - cursor_y >= btn_h + gap + 64.0
    {
        draw_apps_job_banner(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], btn_h],
            job,
            focused_id,
            touch,
        );
        cursor_y += btn_h + gap;
    }

    // Dynamic Category Tab Strip.
    let categories = collect_app_categories(&state.apps.entries);
    if categories.len() > 1 && body[1] + body[3] - cursor_y >= btn_h + gap + 56.0 {
        let tab_h = if touch { 44.0 } else { 30.0 };
        let tab_gap = 6.0_f32;
        let min_tab_w = if touch { 52.0 } else { 44.0 };
        let active_cat = if state.apps.category_filter == "__all" {
            ""
        } else {
            state.apps.category_filter.as_str()
        };

        let mut tabs: Vec<(String, String, f32)> = Vec::new();
        let mut used_w = 0.0_f32;
        let mut active_included = false;
        for cat in &categories {
            let label = format_category_label(cat);
            let tw = (canvas.measure_text_face(Face::Bold, 11.5, &label).0 + 22.0)
                .clamp(min_tab_w, 152.0);
            let next_w = if tabs.is_empty() {
                tw
            } else {
                used_w + tab_gap + tw
            };
            if next_w <= body[2] {
                if cat.eq_ignore_ascii_case(active_cat) {
                    active_included = true;
                }
                tabs.push((cat.clone(), label, tw));
                used_w = next_w;
            }
        }
        // Always ensure the currently selected category tab stays visible in the strip.
        if !active_included && !active_cat.is_empty() && tabs.len() >= 2 {
            let label = format_category_label(active_cat);
            let tw = (canvas.measure_text_face(Face::Bold, 11.5, &label).0 + 22.0)
                .clamp(min_tab_w, 152.0);
            while tabs.len() > 1 {
                tabs.pop();
                let cur_w: f32 =
                    tabs.iter().map(|t| t.2).sum::<f32>() + tab_gap * (tabs.len() as f32);
                if cur_w + tw <= body[2] {
                    tabs.push((active_cat.to_owned(), label, tw));
                    break;
                }
            }
        }

        let mut tx = body[0];
        let tab_r = if shell == UiShellId::Vector01 {
            4.0
        } else {
            tab_h * 0.5
        };
        for (cat, label, tw) in tabs {
            let tid = format!("apps:cat:{cat}");
            let is_active = cat.eq_ignore_ascii_case(active_cat);
            let is_focused = focused_id == Some(tid.as_str());
            let trect = [tx, cursor_y, tw, tab_h];
            let bg = if is_active {
                palette.accent
            } else if is_focused || state.hovered_id.as_deref() == Some(tid.as_str()) {
                palette.accent_soft.blend_over(surface_2)
            } else {
                surface_2
            };
            let ink = contrast_ink(bg, palette);

            if is_focused {
                canvas.focus_glow(trect, tab_r, 7.0, palette.focus_halo.with_alpha(145));
            }
            if is_active {
                if shell == UiShellId::Vector01 {
                    canvas.chamfer_rect(trect, 4.0, palette.accent);
                    canvas.chamfer_outline(
                        trect,
                        4.0,
                        if is_focused { 2.0 } else { 1.0 },
                        if is_focused {
                            palette.focus_halo
                        } else {
                            palette.accent
                        },
                    );
                } else {
                    canvas.grad_h(trect, tab_r, palette.accent, palette.focus_halo);
                    if is_focused {
                        canvas.outline(trect, tab_r, 2.0, Color::WHITE);
                    }
                }
            } else if shell == UiShellId::Vector01 {
                canvas.chamfer_rect(trect, 4.0, bg);
                canvas.chamfer_outline(
                    trect,
                    4.0,
                    if is_focused { 2.0 } else { 1.0 },
                    if is_focused {
                        palette.focus_halo
                    } else {
                        palette.border_subtle
                    },
                );
            } else {
                canvas.rounded_rect(trect, tab_r, bg);
                canvas.outline(
                    trect,
                    tab_r,
                    if is_focused { 2.0 } else { 1.0 },
                    if is_focused {
                        palette.focus_halo
                    } else {
                        palette.border_subtle
                    },
                );
            }

            canvas.tag_element(
                &tid,
                ElementRole::Tab,
                &label,
                trect,
                is_focused,
                true,
                Some(ink),
                Some(bg),
            );
            let tface = if is_active || is_focused {
                Face::Bold
            } else {
                Face::Regular
            };
            let fitted = fit_text_face(tface, &label, (tw - 14.0).max(8.0), 11.5);
            let _ = canvas.text_clipped_face(
                [tx + 7.0, cursor_y + 2.0, (tw - 14.0).max(8.0), tab_h - 4.0],
                11.5,
                tface,
                ink,
                TextAlign::Center,
                &fitted,
            );
            tx += tw + tab_gap;
        }
        cursor_y += tab_h + gap;
    }

    let rem_h = (body[1] + body[3] - cursor_y).max(0.0);
    if rem_h < 48.0 {
        return;
    }

    if state.apps.loading && state.apps.entries.is_empty() {
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::GRID,
            palette.accent,
            "Loading application catalog...",
            "Querying remote applications and installed packages.",
            None,
            focused_id,
            touch,
        );
        return;
    }

    if let Some(err) = &state.apps.error {
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::WARNING,
            palette.danger,
            "Failed to load applications",
            err,
            Some(("apps:retry", "Retry")),
            focused_id,
            touch,
        );
        return;
    }

    let visible = filtered_apps(state);
    if visible.is_empty() {
        let has_filters = !state.apps.search_query.trim().is_empty()
            || (!state.apps.category_filter.is_empty() && state.apps.category_filter != "__all")
            || state.apps.installed_only;
        let (heading, detail, action) = if has_filters {
            (
                "No matching applications",
                "Try a different search term or reset your active filters.",
                Some(("apps:clear_filters", "Clear Filters")),
            )
        } else {
            (
                "No applications in catalog",
                "Refresh to check for applications advertised by the server.",
                Some(("apps:retry", "Refresh Catalog")),
            )
        };
        draw_modal_state_card(
            canvas,
            state,
            palette,
            [body[0], cursor_y, body[2], rem_h],
            icons::ui::SEARCH,
            palette.accent,
            heading,
            detail,
            action,
            focused_id,
            touch,
        );
        return;
    }

    // Smooth continuous pixel scrolling with rubber-band bounce and O(1) viewport culling.
    let grid_viewport = [body[0], cursor_y, body[2], rem_h];
    let (cols, _, card_h) = apps_grid_metrics(body[2], rem_h, touch);
    let total_rows = visible.len().div_ceil(cols);
    let row_stride = card_h + gap;
    let total_content_h = if total_rows == 0 {
        0.0
    } else {
        (total_rows as f32) * card_h + ((total_rows - 1) as f32) * gap
    };
    canvas.register_scroll_area("apps", grid_viewport, total_content_h);

    let scrollbar_gutter = if total_content_h > grid_viewport[3] + 1.0 {
        10.0
    } else {
        0.0
    };
    let content_w = (grid_viewport[2] - scrollbar_gutter).max(60.0);
    let card_w = (content_w - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_r = if shell == UiShellId::Vector01 {
        5.0
    } else {
        12.0
    };
    let scroll_y = state.apps_scroll.visual_offset();
    let cull_top = grid_viewport[1] - 40.0;
    let cull_bot = grid_viewport[1] + grid_viewport[3] + 40.0;
    let first_row = (((cull_top - grid_viewport[1] + scroll_y) / row_stride)
        .floor()
        .max(0.0) as usize)
        .min(total_rows);
    let last_row = (((cull_bot - grid_viewport[1] + scroll_y) / row_stride)
        .ceil()
        .max(0.0) as usize)
        .clamp(first_row, total_rows);

    canvas.push_clip(grid_viewport);
    for row in first_row..last_row {
        let y = grid_viewport[1] + (row as f32) * row_stride - scroll_y;
        if y + card_h < cull_top || y > cull_bot {
            continue;
        }
        let row_start = row * cols;
        let row_end = (row_start + cols).min(visible.len());
        for (col, app) in visible[row_start..row_end].iter().enumerate() {
            let x = grid_viewport[0] + (col as f32) * (card_w + gap);
            let rect = [x, y, card_w, card_h];
            let action_id = format!("apps:select:{}", app.name);
            let is_focused = focused_id == Some(action_id.as_str());
            let is_hovered = state.hovered_id.as_deref() == Some(action_id.as_str());
            let active_job = job_for_app(&state.apps.jobs, &app.name).filter(|j| j.is_active());

            let bg = if is_focused || is_hovered {
                palette.accent_soft.blend_over(surface_2)
            } else {
                surface_2
            };
            let ink = contrast_ink(bg, palette);
            let accent_strip = if active_job.is_some() || app.running_job.is_some() {
                palette.warning
            } else if app.installed {
                palette.success
            } else {
                palette.accent
            };

            if is_focused {
                canvas.focus_glow(rect, card_r, 9.0, palette.focus_halo.with_alpha(145));
            }
            draw_elevated_panel(
                canvas,
                shell,
                rect,
                PanelStyle {
                    radius: card_r,
                    fill_top: bg.lerp(Color::WHITE, if state.theme_dark { 0.06 } else { 0.28 }),
                    fill_bot: bg,
                    border: if is_focused {
                        palette.focus_halo
                    } else if app.installed {
                        palette.success.with_alpha(120)
                    } else {
                        palette.border_subtle
                    },
                    border_width: if is_focused { 2.0 } else { 1.0 },
                    specular_alpha: if is_focused { 42 } else { 22 },
                    shadow: Color::rgba(0, 0, 0, if state.theme_dark { 72 } else { 26 }),
                    accent_bar: Some(accent_strip),
                },
            );

            let title = if app.full_name.is_empty() {
                app.name.as_str()
            } else {
                app.full_name.as_str()
            };
            canvas.tag_element(
                &action_id,
                ElementRole::Card,
                title,
                rect,
                is_focused,
                true,
                Some(ink),
                Some(bg),
            );

            let pad_x = 10.0_f32;
            let icon_sz = if card_h >= 78.0 { 38.0 } else { 30.0 };
            let icon_rect = [x + pad_x, y + 10.0, icon_sz, icon_sz];
            draw_app_icon(canvas, icon_rect, app, palette, shell);

            let tx = icon_rect[0] + icon_sz + 10.0;
            let tw = (x + card_w - pad_x - tx).max(24.0);
            let fitted_title = fit_text_face(Face::Bold, title, tw, 12.5);
            let _ = canvas.text_clipped_face(
                [tx, y + 9.0, tw, 18.0],
                12.5,
                Face::Bold,
                ink,
                TextAlign::Left,
                &fitted_title,
            );

            // Category + Installed badge line.
            let cat_y = y + 29.0;
            let (status_lbl, status_tint) = if active_job.is_some() || app.running_job.is_some() {
                ("RUNNING", palette.warning)
            } else if app.installed {
                ("INSTALLED", palette.success)
            } else {
                ("INSTALL", palette.accent)
            };
            let badge_h = 17.0_f32;
            let badge_w = badge_pill_width(canvas, status_lbl, badge_h).min(tw * 0.62);
            let cat_label = format_category_label(&app.category);
            let cat_w = (tw - badge_w - 6.0).max(0.0);
            if cat_w >= 34.0 {
                let fitted_cat = fit_text_face(Face::Mono, &cat_label, cat_w, 10.0);
                let _ = canvas.text_clipped_face(
                    [tx, cat_y, cat_w, badge_h],
                    10.0,
                    Face::Mono,
                    palette.text_muted,
                    TextAlign::Left,
                    &fitted_cat,
                );
            }
            let (bfg, bbg, bborder) = tinted_badge_colors(status_tint, bg, palette);
            ui_kit::badge_pill(
                canvas,
                [x + card_w - pad_x - badge_w, cat_y, badge_w, badge_h],
                status_lbl,
                bfg,
                bbg,
                bborder,
            );

            // Bottom 1-line description (or live job progress bar when running).
            let desc_y = y + icon_sz + 16.0;
            if desc_y + 15.0 <= y + card_h - 4.0 {
                let full_w = (card_w - pad_x * 2.0).max(24.0);
                if let Some(job) = active_job {
                    let bar_rect = [x + pad_x, desc_y + 5.0, full_w, 5.0];
                    canvas.rounded_rect(
                        bar_rect,
                        2.5,
                        palette.surface_3.blend_over(palette.bg_canvas),
                    );
                    let frac = job.progress.map_or(0.45, |p| clamp_f32(p, 0.08, 1.0));
                    canvas.grad_h(
                        [bar_rect[0], bar_rect[1], (full_w * frac).max(4.0), 5.0],
                        2.5,
                        palette.warning,
                        palette.accent,
                    );
                } else {
                    let desc = if app.description.trim().is_empty() {
                        if app.installed {
                            "Click to launch or manage"
                        } else {
                            "Click to inspect and install"
                        }
                    } else {
                        app.description.as_str()
                    };
                    let fitted_desc = fit_text(desc, full_w, 11.0);
                    let _ = canvas.text_clipped_face(
                        [x + pad_x, desc_y, full_w, 16.0],
                        11.0,
                        Face::Regular,
                        palette.text_secondary,
                        TextAlign::Left,
                        &fitted_desc,
                    );
                }
            }
        }
    }
    canvas.pop_clip();

    if total_content_h > grid_viewport[3] + 1.0 {
        ui_kit::draw_scrollbar(
            canvas,
            grid_viewport,
            state.apps_scroll.pos,
            state.apps_scroll.overscroll.offset,
            total_content_h,
            palette.accent.with_alpha(180),
            palette.surface_3.with_alpha(96),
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
            let strip_w = clamp_f32(avail_w, 240.0_f32.min(avail_w), 480.0).min(safe[2]);
            (strip_w, strip_h.min(avail_h).min(safe[3]))
        }
        StatsOverlayMode::FullPanel => {
            let max_panel_h = if metrics.is_phone_landscape() {
                268.0
            } else {
                276.0
            };
            let panel_w = clamp_f32(avail_w, 260.0_f32.min(avail_w), 396.0).min(safe[2]);
            let panel_h = clamp_f32(avail_h, 180.0_f32.min(avail_h), max_panel_h).min(safe[3]);
            (panel_w, panel_h)
        }
    };

    let pad_x = (if metrics.is_mobile() {
        8.0_f32
    } else {
        0.0_f32
    })
    .min((safe[2] - w).max(0.0) * 0.5);
    let pad_y = (if metrics.is_mobile() {
        8.0_f32
    } else {
        0.0_f32
    })
    .min((safe[3] - h).max(0.0) * 0.5);
    let min_x = safe[0] + pad_x;
    let max_x = (safe[0] + safe[2] - w - pad_x).max(min_x);
    let min_y = safe[1] + pad_y;
    let max_y = (safe[1] + safe[3] - h - pad_y).max(min_y);
    let x = clamp_f32(
        safe[0] + clamp_f32(state.stats_overlay.x_frac, 0.0, 1.0) * safe[2],
        min_x,
        max_x,
    );
    let y = clamp_f32(
        safe[1] + clamp_f32(state.stats_overlay.y_frac, 0.0, 1.0) * safe[3],
        min_y,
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
        if cy + 31.0 <= y + h - 6.0 {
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
        }

        // Real pipeline encoder/capture/decoder line.
        if cy + 15.0 <= y + h - 6.0 {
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
        }

        // Host CPU / GPU / RAM utilization bars.
        let avail_bar_h = (y + h - cy - 8.0).max(0.0);
        if avail_bar_h >= 24.0 {
            let bar_gap = 6.0_f32;
            let bar_w = (inner_w - bar_gap * 2.0) / 3.0;
            let bar_h = avail_bar_h.min(38.0);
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

/// Renders the open floating dropdown popover anchored inside safe-area insets with smooth
/// continuous pixel scrolling and rubber-band bounce when options exceed available height.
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
    let row_h = if metrics.touch {
        if metrics.is_phone_landscape() {
            44.0
        } else {
            46.0
        }
    } else {
        34.0
    };
    let header_h = 28.0_f32;
    let pad = 8.0_f32;
    let gap = 4.0_f32;
    let count = dd.options.len();
    let row_stride = row_h + gap;
    let total_h = if count == 0 {
        0.0
    } else {
        (count as f32) * row_h + ((count - 1) as f32) * gap
    };
    let ideal_rows = count.clamp(1, 8);
    let ideal_list_h = (ideal_rows as f32) * row_h + ((ideal_rows - 1) as f32) * gap;
    let max_pop_w = (safe[2] - 16.0).max(40.0).min(safe[2]);
    let max_pop_h = (safe[3] - 16.0).max(40.0).min(safe[3]);
    let pop_w = clamp_f32(dd.anchor[2], 180.0_f32.min(max_pop_w), 280.0).min(max_pop_w);
    let pop_h = (header_h + 6.0 + ideal_list_h + pad).min(max_pop_h);

    let slide_offset = (1.0 - clamp_f32(state.motion.dropdown_spring.current, 0.0, 1.0)) * 8.0;
    let mut x = if dd.anchor[2] > 0.0 {
        dd.anchor[0]
    } else {
        safe[0] + (safe[2] - pop_w) * 0.5
    };
    let margin = 4.0_f32.min((safe[3] - pop_h).max(0.0) * 0.5);
    let margin_x = 4.0_f32.min((safe[2] - pop_w).max(0.0) * 0.5);
    let below_y = dd.anchor[1] + dd.anchor[3] + 6.0;
    let mut y = if dd.anchor[3] > 0.0 && below_y + pop_h <= safe[1] + safe[3] - margin {
        below_y
    } else if dd.anchor[3] > 0.0 && dd.anchor[1] - pop_h - 6.0 >= safe[1] + margin {
        dd.anchor[1] - pop_h - 6.0
    } else {
        safe[1] + (safe[3] - pop_h) * 0.5
    };
    x = clamp_f32(
        x,
        safe[0] + margin_x,
        (safe[0] + safe[2] - pop_w - margin_x).max(safe[0] + margin_x),
    );
    y = clamp_f32(
        y + slide_offset,
        safe[1] + margin,
        (safe[1] + safe[3] - pop_h - margin).max(safe[1] + margin),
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

    let list_y = y + header_h + 6.0;
    let list_h = (y + pop_h - pad - list_y).max(0.0);
    let list_viewport = [x + pad, list_y, (pop_w - pad * 2.0).max(0.0), list_h];
    canvas.register_scroll_area("dropdown", list_viewport, total_h);

    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let item_radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        8.0
    };
    let overflows = total_h > list_viewport[3] + 1.0;
    let scrollbar_gutter = if overflows { 10.0 } else { 0.0 };
    let item_w = (list_viewport[2] - scrollbar_gutter).max(24.0);
    let scroll_y = state.dropdown_scroll.visual_offset();
    let cull_top = list_viewport[1] - 40.0;
    let cull_bot = list_viewport[1] + list_viewport[3] + 40.0;
    let first_idx = (((cull_top - list_viewport[1] + scroll_y) / row_stride)
        .floor()
        .max(0.0) as usize)
        .min(count);
    let last_idx = (((cull_bot - list_viewport[1] + scroll_y) / row_stride)
        .ceil()
        .max(0.0) as usize)
        .clamp(first_idx, count);

    canvas.push_clip(list_viewport);
    for (rel_idx, opt) in dd.options[first_idx..last_idx].iter().enumerate() {
        let abs_idx = first_idx + rel_idx;
        let cy = list_viewport[1] + (abs_idx as f32) * row_stride - scroll_y;
        if cy + row_h < cull_top || cy > cull_bot {
            continue;
        }
        let item_rect = [list_viewport[0], cy, item_w, row_h];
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
    }
    canvas.pop_clip();

    if overflows {
        ui_kit::draw_scrollbar(
            canvas,
            list_viewport,
            state.dropdown_scroll.pos,
            state.dropdown_scroll.overscroll.offset,
            total_h,
            palette.accent.with_alpha(180),
            palette.surface_3.with_alpha(96),
        );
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
        "activator:auto_hide" => {
            state.activator.auto_hide = !state.activator.auto_hide;
            state.activator.wake();
            let enabled = state.activator.auto_hide;
            cmds.push(UiCommand::SetSetting {
                key: "activator_auto_hide".to_owned(),
                value: Value::Bool(enabled),
            });
            state.push_toast(
                ToastLevel::Info,
                if enabled {
                    "Auto-hide pill enabled (tap last spot to wake)"
                } else {
                    "Auto-hide pill disabled"
                },
                2600,
            );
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
            state.dropdown_scroll.reset();
            state.motion.dropdown_spring.set_target(0.0);
            return cmds;
        }
        "files:open" | "modal:files" => {
            state.open_dropdown = None;
            state.dropdown_scroll.reset();
            state.motion.dropdown_spring.set_target(0.0);
            state.modal = ModalKind::Files;
            state.motion.modal_spring.set_target(1.0);
            state.files.new_folder_open = false;
            state.files.new_folder_name.clear();
            state.files.scroll_offset = 0;
            state.files_scroll.reset();
            state.files.loading = true;
            state.files.error = None;
            cmds.push(UiCommand::BrowseFiles {
                path: state.files.cwd.clone(),
            });
            return cmds;
        }
        "files:refresh" => {
            state.files.loading = true;
            state.files.error = None;
            cmds.push(UiCommand::BrowseFiles {
                path: state.files.cwd.clone(),
            });
            return cmds;
        }
        "files:upload" | "modal:action:files_upload" => {
            cmds.push(UiCommand::UploadFileTo {
                directory: state.files.cwd.clone(),
            });
            return cmds;
        }
        "files:up" => {
            let trimmed = state.files.cwd.trim_end_matches('/');
            let parent = match trimmed.rfind('/') {
                Some(0) => "/".to_owned(),
                Some(pos) => trimmed[..pos].to_owned(),
                None => String::new(),
            };
            state.files.cwd.clone_from(&parent);
            state.files.scroll_offset = 0;
            state.files_scroll.reset();
            state.files.new_folder_open = false;
            state.files.new_folder_name.clear();
            state.files.loading = true;
            state.files.error = None;
            cmds.push(UiCommand::BrowseFiles { path: parent });
            return cmds;
        }
        "files:toggle_hidden" => {
            state.files.show_hidden = !state.files.show_hidden;
            state.files.scroll_offset = 0;
            state.files_scroll.reset();
            return cmds;
        }
        "files:toggle_view" => {
            state.files.grid_view = !state.files.grid_view;
            state.files.scroll_offset = 0;
            state.files_scroll.reset();
            return cmds;
        }
        "files:mkdir_open" => {
            state.files.new_folder_open = !state.files.new_folder_open;
            if state.files.new_folder_open {
                state.files.new_folder_name.clear();
            }
            return cmds;
        }
        "files:mkdir_cancel" => {
            state.files.new_folder_open = false;
            state.files.new_folder_name.clear();
            return cmds;
        }
        "files:mkdir_confirm" => {
            let folder = state.files.new_folder_name.trim();
            if !folder.is_empty()
                && !folder.contains('/')
                && !folder.contains('\\')
                && folder != "."
                && folder != ".."
            {
                let path = if state.files.cwd.is_empty() {
                    folder.to_owned()
                } else if state.files.cwd == "/" {
                    format!("/{folder}")
                } else {
                    format!("{}/{}", state.files.cwd.trim_end_matches('/'), folder)
                };
                state.files.new_folder_open = false;
                state.files.new_folder_name.clear();
                cmds.push(UiCommand::CreateFolder { path });
            }
            return cmds;
        }
        "files:clear_search" => {
            state.files.search_query.clear();
            state.files.scroll_offset = 0;
            state.files_scroll.reset();
            return cmds;
        }
        "files:scroll_up" => {
            state.files.scroll_offset = state.files.scroll_offset.saturating_sub(1);
            state.files_scroll.apply_wheel_delta(-220.0);
            return cmds;
        }
        "files:scroll_down" => {
            state.files.scroll_offset = state.files.scroll_offset.saturating_add(1);
            state.files_scroll.apply_wheel_delta(220.0);
            return cmds;
        }
        "files:search" | "files:mkdir_input" => {
            return cmds;
        }
        "apps:open" | "modal:apps" => {
            state.open_dropdown = None;
            state.dropdown_scroll.reset();
            state.motion.dropdown_spring.set_target(0.0);
            state.modal = ModalKind::Apps;
            state.motion.modal_spring.set_target(1.0);
            state.apps.selected_app = None;
            state.apps.scroll_offset = 0;
            state.apps_scroll.reset();
            state.apps.error = None;
            state.apps.loading = state.apps.entries.is_empty();
            cmds.push(UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            });
            return cmds;
        }
        "apps:refresh" | "apps:retry" => {
            state.apps.loading = true;
            state.apps.error = None;
            cmds.push(UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            });
            return cmds;
        }
        "apps:installed_only" => {
            state.apps.installed_only = !state.apps.installed_only;
            state.apps.scroll_offset = 0;
            state.apps_scroll.reset();
            return cmds;
        }
        "apps:clear_search" => {
            state.apps.search_query.clear();
            state.apps.scroll_offset = 0;
            state.apps_scroll.reset();
            return cmds;
        }
        "apps:clear_filters" => {
            state.apps.search_query.clear();
            state.apps.category_filter.clear();
            state.apps.installed_only = false;
            state.apps.scroll_offset = 0;
            state.apps_scroll.reset();
            return cmds;
        }
        "apps:back" => {
            state.apps.selected_app = None;
            return cmds;
        }
        "apps:scroll_up" | "apps:page_prev" => {
            state.apps.scroll_offset = state.apps.scroll_offset.saturating_sub(1);
            state.apps_scroll.apply_wheel_delta(-240.0);
            return cmds;
        }
        "apps:scroll_down" | "apps:page_next" => {
            state.apps.scroll_offset = state.apps.scroll_offset.saturating_add(1);
            state.apps_scroll.apply_wheel_delta(240.0);
            return cmds;
        }
        "apps:search" => {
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
                state.screen_placement.open = false;
                state.snapshot.input_ownership = InputOwnership::Hub;
                state.motion.open_spring.set_target(0.0);
                state.motion.drawer_spring.set_target(0.0);
                state.hub_transition.set_target(1.0);
                let prev_origin = state.hub.transition.origin_rect;
                let prev_target = state.hub.transition.session_id_or_app_id.clone();
                state
                    .hub
                    .transition
                    .start_zoom_out(prev_origin, prev_target);
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Hub));
            }
            return cmds;
        }
        "session:return_hub" => {
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.dashboard_open = false;
                state.drawer_open = false;
                state.modal = ModalKind::None;
                state.open_dropdown = None;
                state.screen_placement.open = false;
                state.snapshot.input_ownership = InputOwnership::Hub;
                state.motion.open_spring.set_target(0.0);
                state.motion.drawer_spring.set_target(0.0);
                state.motion.modal_spring.set_target(0.0);
                state.motion.dropdown_spring.set_target(0.0);
                state.hub_transition.set_target(1.0);
                let prev_origin = state.hub.transition.origin_rect;
                let prev_target = state.hub.transition.session_id_or_app_id.clone();
                state
                    .hub
                    .transition
                    .start_zoom_out(prev_origin, prev_target);
                cmds.push(UiCommand::ReturnToHub);
            }
            return cmds;
        }
        "hub:resume" | "hub:resume_session" => {
            if matches!(
                state.snapshot.status,
                ConnectionStatus::Connected | ConnectionStatus::Reconnecting
            ) {
                state.dashboard_open = false;
                state.drawer_open = false;
                state.modal = ModalKind::None;
                state.open_dropdown = None;
                state.snapshot.input_ownership = InputOwnership::Streaming;
                state.hub_transition.set_target(0.0);
                let target = if state.hub.transition.session_id_or_app_id.is_empty() {
                    "active_session".to_owned()
                } else {
                    state.hub.transition.session_id_or_app_id.clone()
                };
                state
                    .hub
                    .transition
                    .start_zoom_in(crate::contract::Rect::from_f32(anchor_rect), target);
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
        state.dropdown_scroll.reset();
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
        state.dropdown_scroll.reset();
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
        state.files.scroll_offset = 0;
        state.files_scroll.reset();
        state.files.new_folder_open = false;
        state.files.new_folder_name.clear();
        state.files.loading = true;
        state.files.error = None;
        cmds.push(UiCommand::BrowseFiles {
            path: path.to_owned(),
        });
        return cmds;
    }

    if let Some(path) = id.strip_prefix("files:download_zip:") {
        cmds.push(UiCommand::DownloadFolder {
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

    if let Some(cat) = id.strip_prefix("apps:cat:") {
        if cat == "__all" {
            state.apps.category_filter.clear();
        } else {
            cat.clone_into(&mut state.apps.category_filter);
        }
        state.apps.scroll_offset = 0;
        state.apps_scroll.reset();
        return cmds;
    }

    if let Some(name) = id.strip_prefix("apps:select:") {
        state.apps.selected_app = Some(name.to_owned());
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

    if let Some(job_id) = id
        .strip_prefix("apps:job_cancel:")
        .or_else(|| id.strip_prefix("apps:cancel:"))
    {
        cmds.push(UiCommand::AppsAction {
            op: "cancel".to_owned(),
            app: None,
            job_id: Some(job_id.to_owned()),
        });
        return cmds;
    }

    if let Some(job_id) = id.strip_prefix("apps:job_clear:") {
        if let Ok(parsed_id) = job_id.parse::<u32>() {
            state.apps.jobs.retain(|j| j.id != parsed_id);
        }
        cmds.push(UiCommand::AppsAction {
            op: "clear".to_owned(),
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
        return dispatch_hub_action(rest, anchor_rect, state);
    }

    if let Some(action) = id.strip_prefix("modal:action:") {
        if action == "copy_pair" {
            let target = resolve_pair_target(state);
            cmds.push(UiCommand::HubPairSealSkin { target });
            state.push_toast(ToastLevel::Info, "Pairing target copied", 2500);
            return cmds;
        }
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
        "grab_shortcut" => {
            if let Some(cmd) = state.set_grab_shortcut(val) {
                cmds.push(cmd);
            }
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

/// Resolves the active SealSkin or direct pairing target URL for Session Hub pairing commands.
fn resolve_pair_target(state: &UiState) -> String {
    state
        .hub
        .sealskin
        .as_ref()
        .filter(|ws| !ws.server_url.trim().is_empty())
        .map(|ws| ws.server_url.trim().to_owned())
        .or_else(|| {
            state
                .hub
                .saved_hosts
                .first()
                .filter(|h| !h.url.trim().is_empty())
                .map(|h| h.url.trim().to_owned())
        })
        .unwrap_or_else(|| "https://selkies.local:8080".to_owned())
}

/// Handles Session Hub tab switching, window CSD buttons, refresh, search, direct host connect,
/// and SealSkin launch/reattach/stop/pair actions.
fn dispatch_hub_action(rest: &str, anchor_rect: [f32; 4], state: &mut UiState) -> Vec<UiCommand> {
    let mut cmds = Vec::new();
    match rest {
        "refresh" => {
            cmds.push(UiCommand::HubRefresh);
            return cmds;
        }
        "win_min" => {
            cmds.push(UiCommand::WindowMinimize);
            return cmds;
        }
        "win_max" => {
            cmds.push(UiCommand::WindowToggleMaximize);
            return cmds;
        }
        "win_close" => {
            cmds.push(UiCommand::WindowClose);
            return cmds;
        }
        "search" => {
            return cmds;
        }
        "search_clear" => {
            state.hub.search_query.clear();
            return cmds;
        }
        _ => {}
    }

    if let Some(tab_str) = rest.strip_prefix("tab:") {
        state.hub.active_tab = match tab_str {
            "0" => HubTab::DirectHosts,
            "1" => HubTab::SealSkinApps,
            "2" => HubTab::RunningSessions,
            "3" => HubTab::PairConnect,
            _ => state.hub.active_tab,
        };
        state.hub.selected_index = 0;
        state
            .hub_tab_indicator
            .set_target(state.hub.active_tab.index() as f32);
        return cmds;
    }

    if let Some(host_id) = rest.strip_prefix("connect:") {
        let matched = state
            .hub
            .saved_hosts
            .iter()
            .find(|h| h.id == host_id)
            .map(|h| (h.url.clone(), h.name.clone()))
            .or_else(|| {
                let trimmed = host_id.trim();
                trimmed
                    .contains("://")
                    .then(|| (trimmed.to_owned(), trimmed.to_owned()))
            });
        if let Some((url, name)) = matched {
            state
                .hub
                .transition
                .start_zoom_in(crate::contract::Rect::from_f32(anchor_rect), host_id);
            cmds.push(UiCommand::HubConnectDirect {
                url,
                username: None,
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
            state
                .hub
                .transition
                .start_zoom_in(crate::contract::Rect::from_f32(anchor_rect), app_id);
            cmds.push(UiCommand::HubLaunchApp {
                app_id: app_id.to_owned(),
            });
            state.push_toast(ToastLevel::Info, format!("Launching {app_name}"), 2500);
        }
        return cmds;
    }

    if let Some(session_id) = rest.strip_prefix("reattach:") {
        state
            .hub
            .transition
            .start_zoom_in(crate::contract::Rect::from_f32(anchor_rect), session_id);
        cmds.push(UiCommand::HubAttachSession {
            session_id: session_id.to_owned(),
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
        state.remove_hub_session_preview(session_id);
        cmds.push(UiCommand::HubStopSession {
            session_id: session_id.to_owned(),
        });
        state.push_toast(
            ToastLevel::Warn,
            format!("Stopping session {session_id}"),
            2500,
        );
        return cmds;
    }

    if rest == "pair" || rest.starts_with("pair:") {
        let explicit = rest
            .strip_prefix("pair:")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let target = explicit.map_or_else(|| resolve_pair_target(state), str::to_owned);
        cmds.push(UiCommand::HubPairSealSkin { target });
        state.push_toast(ToastLevel::Info, "Pairing SealSkin workspace", 2500);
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
        // Both web and native hosts open the pure-Rust themed Files and Apps modals directly.
        assert_eq!(
            dispatch_action("files:open", &mut state),
            vec![UiCommand::BrowseFiles {
                path: String::new()
            }]
        );
        assert_eq!(state.modal, ModalKind::Files);
        assert_eq!(
            dispatch_action("apps:open", &mut state),
            vec![UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            }]
        );
        assert_eq!(state.modal, ModalKind::Apps);
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.files.cwd = "/home/user".to_owned();
        assert_eq!(
            dispatch_action("files:open", &mut state),
            vec![UiCommand::BrowseFiles {
                path: "/home/user".to_owned()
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
            vec![UiCommand::UploadFileTo {
                directory: "/home/user".to_owned()
            }]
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
            icon: String::new(),
            icon_tex_id: None,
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

    #[test]
    fn apps_modal_grid_categories_search_detail_and_job_console_pass_all_shells_and_presets() {
        use crate::agent::AgentHost;
        use crate::batch::{UiCmd, UiTextureFormat, UiTextureUpload};
        use crate::input::{KeyCode, Modifiers, UiInput};
        use crate::runtime::SelkiesUi;

        let mut state = UiState::new();
        state.snapshot.capabilities = ClientCapabilities::web();
        state.modal = ModalKind::Apps;
        state.apps.command_enabled = true;
        state.apps.entries = vec![
            AppEntry {
                name: "firefox".to_owned(),
                full_name: "Mozilla Firefox".to_owned(),
                description: "Fast, privacy-focused web browser for desktop sessions.".to_owned(),
                category: "WebBrowser".to_owned(),
                installed: true,
                running_job: None,
                icon: "/apps/icons/firefox.png".to_owned(),
                icon_tex_id: None,
            },
            AppEntry {
                name: "blender".to_owned(),
                full_name: "Blender 3D".to_owned(),
                description: "Open-source 3D modeling, animation, and rendering suite.".to_owned(),
                category: "Creative".to_owned(),
                installed: false,
                running_job: Some("7".to_owned()),
                icon: "/apps/icons/blender.png".to_owned(),
                icon_tex_id: None,
            },
            AppEntry {
                name: "vscode".to_owned(),
                full_name: "Visual Studio Code".to_owned(),
                description: "Extensible source code editor with integrated terminal.".to_owned(),
                category: "Development".to_owned(),
                installed: true,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            },
            AppEntry {
                name: "retroarch".to_owned(),
                full_name: "RetroArch".to_owned(),
                description: "Cross-platform frontend for emulators and game engines.".to_owned(),
                category: "Game".to_owned(),
                installed: false,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            },
            AppEntry {
                name: "obs".to_owned(),
                full_name: "OBS Studio".to_owned(),
                description: "Video recording and live streaming studio.".to_owned(),
                category: "AudioVideo".to_owned(),
                installed: false,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            },
            AppEntry {
                name: "ollama".to_owned(),
                full_name: "Ollama".to_owned(),
                description: "Local large language model runtime.".to_owned(),
                category: "AI".to_owned(),
                installed: false,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            },
        ];
        state.apps.jobs = vec![AppJobInfo {
            id: 7,
            app: "blender".to_owned(),
            op: "install".to_owned(),
            state: "running".to_owned(),
            phase: Some("downloading".to_owned()),
            progress: Some(0.64),
            code: None,
            lines: vec![
                "Resolving blender package dependencies...".to_owned(),
                "Fetching blender-4.2.tar.xz (210 MB)...".to_owned(),
                "Extracting archive into /opt/blender...".to_owned(),
            ],
            current: "Verifying checksums 64%".to_owned(),
        }];

        // Register a 2x2 RGBA8 icon texture and verify GPU upload flushing + WebGL restore.
        let tex_id = state.register_app_icon("firefox", 2, 2, vec![255; 16]);
        assert!(tex_id >= 100);
        assert_eq!(state.apps.entries[0].icon_tex_id, Some(tex_id));

        let mut gpu_rt = SelkiesUi::new(state.clone(), ViewportPreset::Desktop1080p.metrics());
        let frame = gpu_rt.draw_gpu();
        assert!(frame.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full {
                id,
                width: 2,
                height: 2,
                format: UiTextureFormat::Rgba8,
                ..
            } if *id == tex_id
        )));
        assert!(frame.commands.iter().any(|c| matches!(
            c,
            UiCmd::Image { tex_id: tid, mask: false, .. } if *tid == tex_id
        )));

        // Second draw without invalidation emits no duplicate icon upload; invalidation re-queues.
        let frame2 = gpu_rt.draw_gpu();
        assert!(!frame2.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full { id, .. } if *id == tex_id
        )));
        gpu_rt.state.invalidate_icon_uploads();
        let frame3 = gpu_rt.draw_gpu();
        assert!(frame3.uploads.iter().any(|u| matches!(
            u,
            UiTextureUpload::Full { id, .. } if *id == tex_id
        )));

        // Category formatting checks.
        assert_eq!(format_category_label("WebBrowser"), "Web Browser");
        assert_eq!(format_category_label("AudioVideo"), "Audio Video");
        assert_eq!(format_category_label("AI"), "AI");
        assert_eq!(format_category_label("__all"), "All");

        // Verify Grid View and Detail View + Job Console across all 4 shells and all 6 presets.
        for shell in UiShellId::ALL {
            for detail_target in [None, Some("blender".to_owned())] {
                let mut s = state.clone();
                s.active_shell = shell;
                s.apps.selected_app = detail_target.clone();
                for preset in ViewportPreset::ALL {
                    let metrics = preset.metrics();
                    let mut rt = SelkiesUi::new(s.clone(), metrics);
                    let tree = rt.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "Apps modal (shell={shell:?}, detail={detail_target:?}, preset={preset:?}) lints: {lints:?}"
                    );
                    let nav = rt.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "Apps modal unreachable (shell={shell:?}, detail={detail_target:?}, preset={preset:?}): {nav:?}"
                    );
                    assert!(nav.dead_ends.is_empty());
                    assert!(nav.mouse_only.is_empty());
                    assert_eq!(nav.direction_mismatches, 0);
                }
            }
        }

        // Verify interactive search typing, category filter, installed filter, detail view, and Escape back-out.
        let mut rt = SelkiesUi::new(state, ViewportPreset::Desktop1080p.metrics());
        let _ = rt.handle_input(&UiInput::TextInput("fire".to_owned()));
        assert_eq!(rt.state.apps.search_query, "fire");
        assert_eq!(filtered_apps(&rt.state).len(), 1);
        let _ = rt.handle_input(&UiInput::KeyPress {
            key: KeyCode::Backspace,
            mods: Modifiers::NONE,
        });
        assert_eq!(rt.state.apps.search_query, "fir");
        let _ = dispatch_action("apps:clear_search", &mut rt.state);
        assert!(rt.state.apps.search_query.is_empty());

        let _ = dispatch_action("apps:cat:WebBrowser", &mut rt.state);
        assert_eq!(filtered_apps(&rt.state).len(), 1);
        let _ = dispatch_action("apps:cat:__all", &mut rt.state);
        assert_eq!(filtered_apps(&rt.state).len(), 6);

        let _ = dispatch_action("apps:installed_only", &mut rt.state);
        assert_eq!(filtered_apps(&rt.state).len(), 2);
        let _ = dispatch_action("apps:installed_only", &mut rt.state);

        let _ = dispatch_action("apps:select:blender", &mut rt.state);
        assert_eq!(rt.state.apps.selected_app.as_deref(), Some("blender"));

        // First Escape returns from Detail View to Grid; second Escape closes modal.
        let _ = rt.handle_input(&UiInput::KeyPress {
            key: KeyCode::Escape,
            mods: Modifiers::NONE,
        });
        assert_eq!(rt.state.apps.selected_app, None);
        assert_eq!(rt.state.modal, ModalKind::Apps);

        let _ = rt.handle_input(&UiInput::KeyPress {
            key: KeyCode::Escape,
            mods: Modifiers::NONE,
        });
        assert_eq!(rt.state.modal, ModalKind::None);
    }

    #[test]
    fn files_modal_breadcrumbs_mkdir_list_grid_and_downloads_pass_all_shells_and_presets() {
        use crate::agent::AgentHost;
        use crate::input::{KeyCode, Modifiers, UiInput};
        use crate::runtime::SelkiesUi;

        let mut state = UiState::new();
        state.snapshot.capabilities = ClientCapabilities::web();
        state.modal = ModalKind::Files;
        state.files.cwd = "/home/user/Projects".to_owned();
        state.files.entries = vec![
            FileEntry {
                name: ".env".to_owned(),
                path: "/home/user/Projects/.env".to_owned(),
                is_dir: false,
                size: Some(256),
                mtime: "2026-04-01".to_owned(),
            },
            FileEntry {
                name: "zeta.txt".to_owned(),
                path: "/home/user/Projects/zeta.txt".to_owned(),
                is_dir: false,
                size: Some(1_536_000),
                mtime: "2026-04-02".to_owned(),
            },
            FileEntry {
                name: "assets".to_owned(),
                path: "/home/user/Projects/assets".to_owned(),
                is_dir: true,
                size: None,
                mtime: "2026-04-03".to_owned(),
            },
            FileEntry {
                name: "alpha.png".to_owned(),
                path: "/home/user/Projects/alpha.png".to_owned(),
                is_dir: false,
                size: Some(4096),
                mtime: "2026-04-04".to_owned(),
            },
            FileEntry {
                name: "docs".to_owned(),
                path: "/home/user/Projects/docs".to_owned(),
                is_dir: true,
                size: None,
                mtime: "2026-04-05".to_owned(),
            },
        ];

        // Hidden dotfiles filtered out by default; directories sorted before files alphabetically.
        let names: Vec<&str> = filtered_file_entries(&state)
            .into_iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["assets", "docs", "alpha.png", "zeta.txt"]);

        // Verify both Details List and Card Grid (with and without inline New Folder bar) across all 4 shells & 6 presets.
        for shell in UiShellId::ALL {
            for (grid_view, new_folder_open) in [(false, false), (true, false), (false, true)] {
                let mut s = state.clone();
                s.active_shell = shell;
                s.files.grid_view = grid_view;
                s.files.new_folder_open = new_folder_open;
                s.files.new_folder_name = if new_folder_open {
                    "Exports".to_owned()
                } else {
                    String::new()
                };
                for preset in ViewportPreset::ALL {
                    let metrics = preset.metrics();
                    let mut rt = SelkiesUi::new(s.clone(), metrics);
                    let tree = rt.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "Files modal (shell={shell:?}, grid={grid_view}, mkdir={new_folder_open}, preset={preset:?}) lints: {lints:?}"
                    );
                    let nav = rt.audit_nav();
                    assert_eq!(
                        nav.reachable, nav.total_interactive,
                        "Files modal unreachable (shell={shell:?}, grid={grid_view}, mkdir={new_folder_open}, preset={preset:?}): {nav:?}"
                    );
                    assert!(nav.dead_ends.is_empty());
                    assert!(nav.mouse_only.is_empty());
                    assert_eq!(nav.direction_mismatches, 0);
                }
            }
        }

        // Verify interactive typing, New Folder Enter submit, Download/Zip, UploadFileTo, and navigation.
        let mut rt = SelkiesUi::new(state, ViewportPreset::Desktop1080p.metrics());
        let _ = dispatch_action("files:toggle_hidden", &mut rt.state);
        assert_eq!(filtered_file_entries(&rt.state).len(), 5);

        let _ = dispatch_action("files:mkdir_open", &mut rt.state);
        assert!(rt.state.files.new_folder_open);
        let _ = rt.handle_input(&UiInput::TextInput("Reports".to_owned()));
        assert_eq!(rt.state.files.new_folder_name, "Reports");
        let mkdir_cmds = rt.handle_input(&UiInput::KeyPress {
            key: KeyCode::Enter,
            mods: Modifiers::NONE,
        });
        assert!(!rt.state.files.new_folder_open);
        assert_eq!(
            mkdir_cmds,
            vec![UiCommand::CreateFolder {
                path: "/home/user/Projects/Reports".to_owned()
            }]
        );

        assert_eq!(
            dispatch_action("files:download_zip:/home/user/Projects/docs", &mut rt.state),
            vec![UiCommand::DownloadFolder {
                path: "/home/user/Projects/docs".to_owned()
            }]
        );
        assert_eq!(
            dispatch_action(
                "files:download:/home/user/Projects/alpha.png",
                &mut rt.state
            ),
            vec![UiCommand::DownloadFile {
                path: "/home/user/Projects/alpha.png".to_owned()
            }]
        );
        assert_eq!(
            dispatch_action("files:upload", &mut rt.state),
            vec![UiCommand::UploadFileTo {
                directory: "/home/user/Projects".to_owned()
            }]
        );
        assert_eq!(
            dispatch_action("files:up", &mut rt.state),
            vec![UiCommand::BrowseFiles {
                path: "/home/user".to_owned()
            }]
        );

        // Escape cancels New Folder input before closing modal.
        let _ = dispatch_action("files:mkdir_open", &mut rt.state);
        assert!(rt.state.files.new_folder_open);
        let _ = rt.handle_input(&UiInput::KeyPress {
            key: KeyCode::Escape,
            mods: Modifiers::NONE,
        });
        assert!(!rt.state.files.new_folder_open);
        assert_eq!(rt.state.modal, ModalKind::Files);
    }

    #[test]
    fn apps_files_dropdown_and_stats_scroll_bounce_and_clamp_cleanly_on_mobile_viewports() {
        use crate::input::UiInput;
        use crate::runtime::SelkiesUi;

        // 1. Apps Catalog: 180 apps verify O(1) culling, pixel scroll, and rubber-band bounce.
        let mut apps_state = UiState::new();
        apps_state.snapshot.capabilities = ClientCapabilities::web();
        apps_state.modal = ModalKind::Apps;
        apps_state.apps.command_enabled = true;
        apps_state.apps.entries = (0..180_usize)
            .map(|idx| AppEntry {
                name: format!("app-{idx:03}"),
                full_name: format!("Sample App {idx:03}"),
                description: format!("Description for remote application {idx:03}."),
                category: match idx % 4 {
                    0 => "WebBrowser",
                    1 => "Development",
                    2 => "Creative",
                    _ => "Game",
                }
                .to_owned(),
                installed: idx % 5 == 0,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            })
            .collect();

        for preset in [
            ViewportPreset::MobilePortrait,
            ViewportPreset::MobileLandscape,
        ] {
            let metrics = preset.metrics();
            let mut rt = SelkiesUi::new(apps_state.clone(), metrics);
            let tree0 = rt.inspect();
            assert!(
                tree0.lints().is_empty(),
                "Apps 180 initial lints on {preset:?}: {:?}",
                tree0.lints()
            );
            let area = tree0
                .scroll_area("apps")
                .expect("apps scroll area registered");
            assert!(area.max_scroll() > 400.0);

            // O(1) viewport culling: only a small visible slice of the 180 cards is tagged.
            let visible_cards0: usize = tree0
                .elements
                .iter()
                .filter(|el| el.id.starts_with("apps:select:"))
                .count();
            assert!(
                visible_cards0 > 0 && visible_cards0 < 30,
                "expected O(1) culled apps cards on {preset:?}, got {visible_cards0}"
            );

            // Pull past top edge for top rubber-band bounce and verify zero lints.
            let _ = rt.handle_input(&UiInput::Scroll {
                x: area.viewport[0] + 20.0,
                y: area.viewport[1] + 20.0,
                dx: 0.0,
                dy: -90.0,
            });
            assert!(rt.state.apps_scroll.overscroll.offset < 0.0);
            let bounce_top = rt.inspect();
            assert!(
                bounce_top.lints().is_empty(),
                "Apps top bounce lints on {preset:?}: {:?}",
                bounce_top.lints()
            );
            let _ = rt.handle_input(&UiInput::ScrollEnd {
                x: area.viewport[0] + 20.0,
                y: area.viewport[1] + 20.0,
            });
            for _ in 0..40 {
                rt.tick(16, true);
            }
            assert_eq!(rt.state.apps_scroll.overscroll.offset, 0.0);

            // Scroll deep into catalog and pull past bottom edge for bottom rubber-band bounce.
            rt.state.apps_scroll.pos = area.max_scroll();
            let _ = rt.handle_input(&UiInput::Scroll {
                x: area.viewport[0] + 20.0,
                y: area.viewport[1] + 20.0,
                dx: 0.0,
                dy: 90.0,
            });
            assert!(rt.state.apps_scroll.overscroll.offset > 0.0);
            let bounce_bot = rt.inspect();
            assert!(
                bounce_bot.lints().is_empty(),
                "Apps bottom bounce lints on {preset:?}: {:?}",
                bounce_bot.lints()
            );
            assert!(
                bounce_bot
                    .elements
                    .iter()
                    .any(|el| el.id == "apps:select:app-179"),
                "expected last app visible at bottom on {preset:?}"
            );
        }

        // 2. File Manager: 80 files verify smooth scrolling, O(1) culling, bounce, and untruncated toolbar.
        let mut files_state = UiState::new();
        files_state.snapshot.capabilities = ClientCapabilities::web();
        files_state.modal = ModalKind::Files;
        files_state.files.cwd = "/home/user/Archive".to_owned();
        files_state.files.entries = (0..80_usize)
            .map(|idx| FileEntry {
                name: format!("document-{idx:03}.txt"),
                path: format!("/home/user/Archive/document-{idx:03}.txt"),
                is_dir: idx < 4,
                size: if idx < 4 {
                    None
                } else {
                    Some(1024 * ((idx as u64) + 1))
                },
                mtime: "2026-04-12".to_owned(),
            })
            .collect();

        for preset in [
            ViewportPreset::Desktop1080p,
            ViewportPreset::MobilePortrait,
            ViewportPreset::MobileLandscape,
        ] {
            let metrics = preset.metrics();
            let mut rt = SelkiesUi::new(files_state.clone(), metrics);
            let tree = rt.inspect();
            assert!(
                tree.lints().is_empty(),
                "Files 80 initial lints on {preset:?}: {:?}",
                tree.lints()
            );
            let area = tree
                .scroll_area("files")
                .expect("files scroll area registered");
            assert!(area.max_scroll() > 200.0);

            // Verify every toolbar button has enough width for its full label without ellipsis.
            let measure_canvas = Canvas::new_inspect(metrics);
            for (btn_id, expected_label) in [
                ("files:toggle_hidden", "Hidden"),
                ("files:mkdir_open", "New Folder"),
                ("files:upload", "Upload"),
                ("files:refresh", "Refresh"),
            ] {
                let el = tree
                    .find_id(btn_id)
                    .unwrap_or_else(|| panic!("missing {btn_id} on {preset:?}"));
                let min_w = button_min_width(&measure_canvas, expected_label, true, el.rect[3]);
                assert!(
                    el.rect[2] + 0.5 >= min_w,
                    "button {btn_id} ({expected_label}) too narrow on {preset:?}: {:.1} < {:.1}",
                    el.rect[2],
                    min_w
                );
            }

            let visible_rows: usize = tree
                .elements
                .iter()
                .filter(|el| el.id.starts_with("files:download:") || el.id.starts_with("files:cd:"))
                .count();
            assert!(
                visible_rows < 40,
                "expected O(1) culled file rows on {preset:?}, got {visible_rows}"
            );

            if metrics.touch {
                let _ = rt.handle_input(&UiInput::Scroll {
                    x: area.viewport[0] + 20.0,
                    y: area.viewport[1] + 20.0,
                    dx: 0.0,
                    dy: -80.0,
                });
                assert!(rt.state.files_scroll.overscroll.offset < 0.0);
                assert!(rt.inspect().lints().is_empty());

                rt.state.files_scroll.reset();
                rt.state.files_scroll.pos = area.max_scroll();
                let _ = rt.handle_input(&UiInput::Scroll {
                    x: area.viewport[0] + 20.0,
                    y: area.viewport[1] + 20.0,
                    dx: 0.0,
                    dy: 80.0,
                });
                assert!(rt.state.files_scroll.overscroll.offset > 0.0);
                assert!(rt.inspect().lints().is_empty());
            }
        }

        // 3. Dropdown Popover: 11 resolution options scroll smoothly inside safe_rect() on mobile.
        for preset in [
            ViewportPreset::MobilePortrait,
            ViewportPreset::MobileLandscape,
        ] {
            let metrics = preset.metrics();
            let safe = metrics.safe_rect();
            let mut dd_state = UiState::new();
            let _ = dispatch_action_with_rect(
                "dropdown:open:resolution",
                [safe[0] + 20.0, safe[1] + 40.0, 220.0, 44.0],
                &mut dd_state,
            );
            let mut rt = SelkiesUi::new(dd_state, metrics);
            let tree = rt.inspect();
            assert!(
                tree.lints().is_empty(),
                "Dropdown resolution lints on {preset:?}: {:?}",
                tree.lints()
            );
            let pop_region = tree
                .regions
                .iter()
                .find(|r| r.label == "dropdown")
                .expect("dropdown region");
            assert!(pop_region.rect[0] >= safe[0] - 0.5);
            assert!(pop_region.rect[1] >= safe[1] - 0.5);
            assert!(pop_region.rect[0] + pop_region.rect[2] <= safe[0] + safe[2] + 0.5);
            assert!(pop_region.rect[1] + pop_region.rect[3] <= safe[1] + safe[3] + 0.5);

            let area = tree
                .scroll_area("dropdown")
                .expect("dropdown scroll area registered");
            assert!(
                area.max_scroll() > 0.0,
                "expected scrollable dropdown on {preset:?}"
            );

            rt.state.dropdown_scroll.pos = area.max_scroll();
            let _ = rt.handle_input(&UiInput::Scroll {
                x: area.viewport[0] + 20.0,
                y: area.viewport[1] + 20.0,
                dx: 0.0,
                dy: 60.0,
            });
            assert!(rt.state.dropdown_scroll.overscroll.offset > 0.0);
            let scrolled = rt.inspect();
            assert!(
                scrolled.lints().is_empty(),
                "Dropdown scrolled bounce lints on {preset:?}: {:?}",
                scrolled.lints()
            );
            assert!(
                scrolled
                    .elements
                    .iter()
                    .any(|el| el.id == "dropdown:pick:resolution:320x240"),
                "expected last resolution reachable after scroll on {preset:?}"
            );
        }

        // 4. Floating Stats Overlay: strictly clamped inside safe_rect() at every corner on mobile.
        for preset in [
            ViewportPreset::MobilePortrait,
            ViewportPreset::MobileLandscape,
        ] {
            let metrics = preset.metrics();
            let safe = metrics.safe_rect();
            for mode in [StatsOverlayMode::CompactStrip, StatsOverlayMode::FullPanel] {
                for (xf, yf) in [(0.0_f32, 0.0_f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                    let mut st = UiState::new();
                    st.stats_overlay.mode = mode;
                    st.stats_overlay.x_frac = xf;
                    st.stats_overlay.y_frac = yf;
                    let mut canvas = Canvas::new_inspect(metrics);
                    draw_stats_overlay(&mut canvas, &st, &metrics, None);
                    let tree = canvas.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "stats overlay {mode:?} ({xf},{yf}) on {preset:?} lints: {:?}",
                        tree.lints()
                    );
                    let reg = tree
                        .regions
                        .iter()
                        .find(|r| r.label == "stats_overlay")
                        .expect("stats_overlay region");
                    assert!(reg.rect[0] >= safe[0] - 0.5);
                    assert!(reg.rect[1] >= safe[1] - 0.5);
                    assert!(reg.rect[0] + reg.rect[2] <= safe[0] + safe[2] + 0.5);
                    assert!(reg.rect[1] + reg.rect[3] <= safe[1] + safe[3] + 0.5);
                }
            }
        }
    }

    #[test]
    fn grab_shortcut_and_hub_actions_emit_typed_commands() {
        use crate::state::{
            GRAB_SHORTCUT_PRESETS, RunningSessionCard, SavedHost, SealSkinAppCard,
            SealSkinAuthKind, SealSkinWorkspace,
        };

        let mut state = UiState::new();
        state.snapshot.capabilities = ClientCapabilities::desktop_native();

        // Direct set actions for every built-in grab shortcut preset update state and emit SetSetting.
        for &preset in &GRAB_SHORTCUT_PRESETS {
            let action = format!("set:grab_shortcut:{preset}");
            let cmds = dispatch_action(&action, &mut state);
            assert_eq!(state.grab_shortcut, preset);
            assert_eq!(
                cmds,
                vec![UiCommand::SetSetting {
                    key: "grab_shortcut".to_owned(),
                    value: json!(preset),
                }]
            );
        }

        // Hub actions emit dedicated typed UiCommand variants.
        state.hub.saved_hosts.push(SavedHost {
            id: "desk".to_owned(),
            name: "Workstation".to_owned(),
            url: "https://desk.lan:8080".to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: None,
            last_connected_ms: None,
        });
        state.hub.sealskin = Some(SealSkinWorkspace {
            server_url: "https://sealskin.example.net".to_owned(),
            auth_kind: SealSkinAuthKind::ApplicationKey,
            connected: true,
            apps: vec![SealSkinAppCard {
                id: "firefox".to_owned(),
                name: "Firefox".to_owned(),
                category: "Browser".to_owned(),
                running_count: 0,
                logo_path: Some("/icons/firefox.png".to_owned()),
                nvidia_support: true,
                url_support: true,
                dri3_support: true,
            }],
            running: vec![RunningSessionCard {
                session_id: "sess-42".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            }],
            active_launch: None,
        });

        assert_eq!(
            dispatch_action("hub:connect:desk", &mut state),
            vec![UiCommand::HubConnectDirect {
                url: "https://desk.lan:8080".to_owned(),
                username: None,
            }]
        );
        assert_eq!(
            dispatch_action("hub:launch:firefox", &mut state),
            vec![UiCommand::HubLaunchApp {
                app_id: "firefox".to_owned(),
            }]
        );
        assert_eq!(
            dispatch_action("hub:reattach:sess-42", &mut state),
            vec![UiCommand::HubAttachSession {
                session_id: "sess-42".to_owned(),
            }]
        );
        assert_eq!(
            dispatch_action("hub:stop:sess-42", &mut state),
            vec![UiCommand::HubStopSession {
                session_id: "sess-42".to_owned(),
            }]
        );
        assert_eq!(
            dispatch_action("hub:pair", &mut state),
            vec![UiCommand::HubPairSealSkin {
                target: "https://sealskin.example.net".to_owned(),
            }]
        );
        assert_eq!(
            dispatch_action("modal:action:copy_pair", &mut state),
            vec![UiCommand::HubPairSealSkin {
                target: "https://sealskin.example.net".to_owned(),
            }]
        );
    }
}
