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
use crate::settings::ConditionalContext;
use crate::state::{
    HubTab, LaunchProgress, ModalKind, PerfOsdLevel, ToastLevel, TouchGamepadProfile, UiState,
};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;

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
    let pad_x = (height * 0.28).clamp(4.0, 10.0);
    let sz = (height * 0.54).clamp(9.0, 12.0).min(height);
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
    let pad = if metrics.is_compact() { 8.0 } else { 16.0 };
    let avail_w = (safe[2] - pad * 2.0).max(180.0);
    let avail_h = (safe[3] - pad * 2.0).max(160.0);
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
            draw_action_card_body(
                canvas,
                state,
                metrics,
                &palette,
                body,
                focused_id,
                ActionCardContent {
                    kicker: "FILE TRANSFER",
                    status_badge: "CHANNEL READY",
                    status_tint: palette.success,
                    icon: icons::ui::FOLDER,
                    line_one: "Transfer files between this client and the remote desktop.",
                    line_two: "Upload and download queues run over the active session channel.",
                    action_id: "modal:action:files_upload",
                    action_label: "Upload File",
                },
            );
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
            draw_action_card_body(
                canvas,
                state,
                metrics,
                &palette,
                body,
                focused_id,
                ActionCardContent {
                    kicker: "REMOTE LAUNCHER",
                    status_badge: "SERVER APPS",
                    status_tint: palette.accent,
                    icon: icons::ui::GRID,
                    line_one: "Launch desktop applications configured on this Selkies server.",
                    line_two: "Applications open inside the active remote desktop workspace.",
                    action_id: "modal:action:launch_app",
                    action_label: "Launch Terminal",
                },
            );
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
        ModalKind::Diagnostics => 328.0 + extra,
        ModalKind::PairQr => 272.0 + extra,
        ModalKind::Files
        | ModalKind::FileDialog
        | ModalKind::Print
        | ModalKind::Apps
        | ModalKind::Pelorus => 246.0 + extra,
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
            let id_w = (row_rect[2] * 0.36).clamp(96.0, 180.0);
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
        body[3].sub_sat_min(btn_h + 114.0).clamp(76.0, 124.0)
    } else {
        body[3].clamp(96.0, 164.0)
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
        let btn_w = info_w.clamp(132.0, 192.0);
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

    let lines = [
        "{".to_owned(),
        format!("  \"transport\": \"{transport_str}\", \"role\": \"{role_str}\","),
        format!(
            "  \"status\": \"{status_str}\", \"shell\": \"{}\",",
            state.active_shell.as_str()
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
        "  \"tokens\": \"[redacted]\"".to_owned(),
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
    let btn_w = body[2].clamp(132.0, 204.0);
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
    let btn_w = body[2].clamp(136.0, 210.0);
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
    let margin = 12.0_f32;
    let toast_w = (safe[2] - margin * 2.0).clamp(160.0, 340.0);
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

/// Dispatches a shared semantic UI action identifier against `state` and returns outbound host
/// [`UiCommand`] intents.
pub fn dispatch_action(id: &str, state: &mut UiState) -> Vec<UiCommand> {
    let mut cmds = Vec::new();

    match id {
        "gesture_pill" | "idle_beacon" | "micro_ticker" | "corner_notch" => {
            state.dashboard_open = true;
            state.snapshot.input_ownership = InputOwnership::OsdCaptured;
            cmds.push(UiCommand::SetInputOwnership(InputOwnership::OsdCaptured));
            return cmds;
        }
        "close_dashboard" => {
            state.dashboard_open = false;
            state.drawer_open = false;
            state.modal = ModalKind::None;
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
                cmds.push(UiCommand::SetRecording(next));
            }
            return cmds;
        }
        "theme:toggle" => {
            state.theme_dark = !state.theme_dark;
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
        "pad_overlay:cycle" => {
            state.touch_gamepad = match state.touch_gamepad {
                TouchGamepadProfile::Off => TouchGamepadProfile::EightBit,
                TouchGamepadProfile::EightBit => TouchGamepadProfile::SixteenBit,
                TouchGamepadProfile::SixteenBit => TouchGamepadProfile::Modern,
                TouchGamepadProfile::Modern => TouchGamepadProfile::Off,
            };
            return cmds;
        }
        "modal:palette" => {
            state.modal = ModalKind::CommandPalette;
            state.palette_query.clear();
            return cmds;
        }
        "modal:diagnostics" => {
            state.modal = ModalKind::Diagnostics;
            return cmds;
        }
        "modal:pair" => {
            state.modal = ModalKind::PairQr;
            return cmds;
        }
        "modal:files" => {
            state.modal = ModalKind::Files;
            return cmds;
        }
        "modal:file_dialog" => {
            state.modal = ModalKind::FileDialog;
            return cmds;
        }
        "modal:print" => {
            state.modal = ModalKind::Print;
            return cmds;
        }
        "modal:apps" => {
            state.modal = ModalKind::Apps;
            return cmds;
        }
        "modal:pelorus" => {
            state.modal = ModalKind::Pelorus;
            return cmds;
        }
        "modal:presets" => {
            state.modal = ModalKind::Presets;
            return cmds;
        }
        "modal:close" => {
            state.modal = ModalKind::None;
            return cmds;
        }
        "hub:open" => {
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.dashboard_open = false;
                state.drawer_open = false;
                state.modal = ModalKind::None;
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
                state.snapshot.input_ownership = InputOwnership::Streaming;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Streaming));
            }
            return cmds;
        }
        "disconnect" => {
            state.dashboard_open = false;
            state.drawer_open = false;
            state.modal = ModalKind::None;
            state.snapshot.status = ConnectionStatus::Disconnected;
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.snapshot.input_ownership = InputOwnership::Hub;
            }
            cmds.push(UiCommand::Disconnect);
            return cmds;
        }
        _ => {}
    }

    if let Some(rest) = id.strip_prefix("tab:") {
        if let Ok(tab_idx) = rest.parse::<usize>() {
            state.active_tab = tab_idx;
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
            Value::Bool(!cur)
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
}
