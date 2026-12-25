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
use crate::draw::{Canvas, TextAlign, measure_text_metrics};
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{
    HubTab, LaunchProgress, ModalKind, PerfOsdLevel, ToastLevel, TouchGamepadProfile, UiState,
};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};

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

/// Truncates `text` with `".."` when its measured width at `font_size` exceeds `max_width`.
pub fn fit_text(text: &str, max_width: f32, font_size: f32) -> String {
    if max_width <= 0.0 || font_size <= 0.0 || text.is_empty() {
        return String::new();
    }
    let single_line = text.split('\n').next().unwrap_or("");
    let limit = (max_width - 1.0).max(0.0);
    let (w, _) = measure_text_metrics(font_size, single_line);
    if w <= limit {
        return single_line.to_owned();
    }
    let advance = (font_size * 0.6).max(1.0);
    let max_chars = (limit / advance).floor() as usize;
    if max_chars == 0 {
        return String::new();
    }
    if max_chars <= 2 {
        return single_line.chars().take(max_chars).collect();
    }
    let mut out: String = single_line.chars().take(max_chars - 2).collect();
    out.push_str("..");
    out
}

/// Draws a surface panel using the active shell's corner style (chamfered on Vector-01, rounded
/// elsewhere).
fn draw_shell_panel(
    canvas: &mut Canvas,
    shell: UiShellId,
    rect: [f32; 4],
    radius: f32,
    fill: Color,
) {
    if shell == UiShellId::Vector01 {
        canvas.chamfer_rect(rect, radius.min(10.0), fill);
    } else {
        canvas.rounded_rect(rect, radius, fill);
    }
}

/// Draws a labeled interactive button with WCAG-safe ink, focus outline, and zero text clipping.
#[expect(
    clippy::too_many_arguments,
    reason = "internal button helper binds semantic tag, styling, and focus state in one place"
)]
fn draw_button(
    canvas: &mut Canvas,
    palette: &ShellPalette,
    shell: UiShellId,
    id: &str,
    role: ElementRole,
    label: &str,
    rect: [f32; 4],
    focused: bool,
    active: bool,
    primary: bool,
) {
    let base_surface = palette.surface_2.blend_over(palette.bg_canvas);
    let fill = if primary {
        palette.accent
    } else if active {
        palette.accent_soft.blend_over(base_surface)
    } else {
        base_surface
    };
    let ink = contrast_ink(fill, palette);
    let radius = if shell == UiShellId::Vector01 {
        4.0
    } else {
        8.0
    };

    if focused {
        canvas.glow_rect(rect, radius, palette.focus_halo);
    }
    draw_shell_panel(canvas, shell, rect, radius, fill);
    let border = if focused {
        palette.focus_halo
    } else if active || primary {
        palette.accent
    } else {
        palette.border_subtle
    };
    let border_w = if focused { 2.0 } else { 1.0 };
    canvas.outline(rect, radius, border_w, border);

    let font_size = if rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let text_rect = [
        rect[0] + 8.0,
        rect[1] + 4.0,
        (rect[2] - 16.0).max(0.0),
        (rect[3] - 8.0).max(0.0),
    ];
    let fitted = fit_text(label, text_rect[2], font_size);
    canvas.tag_element(id, role, label, rect, focused, true, Some(ink), Some(fill));
    let _ = canvas.text_clipped(text_rect, font_size, ink, TextAlign::Center, &fitted);
}

/// Renders the currently open [`ModalKind`] inside safe-area insets with high contrast, touch-safe
/// hit targets (`>= 48px` on touch surfaces), and zero text clipping.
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
    let card_w = avail_w.min(620.0);
    let card_h = avail_h.min(460.0);
    let card_x = safe[0] + (safe[2] - card_w) * 0.5;
    let card_y = safe[1] + (safe[3] - card_h) * 0.5;
    let card = [card_x, card_y, card_w, card_h];

    // Dimmed modal backdrop over the underlying shell or hub.
    canvas.fill_rect(metrics.viewport_rect(), Color::rgba(0, 0, 0, 148));

    let title = modal_title(state.modal);
    canvas.begin_region(RegionKind::Modal, title, card);

    let panel_bg = palette.surface_1.blend_over(palette.bg_canvas);
    let radius = if shell == UiShellId::Vector01 {
        6.0
    } else {
        14.0
    };
    draw_shell_panel(canvas, shell, card, radius, panel_bg);
    canvas.outline(card, radius, 1.5, palette.border_strong);

    let inner = 12.0_f32;
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let close_w = if metrics.touch { 88.0 } else { 76.0 };
    let header_y = card_y + inner;

    let title_rect = [
        card_x + inner,
        header_y,
        (card_w - inner * 3.0 - close_w).max(40.0),
        btn_h,
    ];
    let fitted_title = fit_text(title, title_rect[2], 16.0);
    let _ = canvas.text_clipped(
        title_rect,
        16.0,
        palette.text_primary,
        TextAlign::Left,
        &fitted_title,
    );

    let close_rect = [card_x + card_w - inner - close_w, header_y, close_w, btn_h];
    draw_button(
        canvas,
        &palette,
        shell,
        "modal:close",
        ElementRole::Button,
        "Close",
        close_rect,
        focused_id == Some("modal:close"),
        false,
        false,
    );

    let body_x = card_x + inner;
    let body_y = header_y + btn_h + 10.0;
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
                metrics,
                &palette,
                shell,
                body,
                focused_id,
                "Transfer files between this client and the remote desktop.",
                "Upload and download queues run over the active session channel.",
                "modal:action:files_upload",
                "Upload File",
            );
        }
        ModalKind::FileDialog => {
            draw_action_card_body(
                canvas,
                metrics,
                &palette,
                shell,
                body,
                focused_id,
                "Remote application requested a local file portal selection.",
                "Choose a local file to stream into the remote portal session.",
                "modal:action:file_pick",
                "Select File",
            );
        }
        ModalKind::Print => {
            draw_action_card_body(
                canvas,
                metrics,
                &palette,
                shell,
                body,
                focused_id,
                "Remote print jobs arrive here as ready-to-print PDF documents.",
                "Queue status: idle, ready for incoming print streams.",
                "modal:action:print_now",
                "Print Latest",
            );
        }
        ModalKind::Apps => {
            draw_action_card_body(
                canvas,
                metrics,
                &palette,
                shell,
                body,
                focused_id,
                "Launch desktop applications configured on this Selkies server.",
                "Applications open inside the active remote desktop workspace.",
                "modal:action:launch_app",
                "Launch Terminal",
            );
        }
        ModalKind::Pelorus => {
            draw_action_card_body(
                canvas,
                metrics,
                &palette,
                shell,
                body,
                focused_id,
                "Pelorus desktop assistant channel for this remote session.",
                "Status: connected to local session control plane.",
                "modal:action:pelorus_ping",
                "Run Check",
            );
        }
    }

    canvas.end_region();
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
    let row_h = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 8.0_f32;
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);

    // Search query readout box.
    let query_rect = [body[0], body[1], body[2], row_h];
    let query_focused = focused_id == Some("modal:palette_query");
    draw_shell_panel(canvas, shell, query_rect, 8.0, surface_3);
    canvas.outline(
        query_rect,
        8.0,
        if query_focused { 2.0 } else { 1.0 },
        if query_focused {
            palette.focus_halo
        } else {
            palette.border_strong
        },
    );
    let query_text = if state.palette_query.is_empty() {
        "Search controls (type to filter)...".to_owned()
    } else {
        format!("> {}", state.palette_query)
    };
    let query_color = if state.palette_query.is_empty() {
        palette.text_muted
    } else {
        palette.text_primary
    };
    let text_box = [
        query_rect[0] + 10.0,
        query_rect[1] + 4.0,
        (query_rect[2] - 20.0).max(0.0),
        (query_rect[3] - 8.0).max(0.0),
    ];
    let fitted_query = fit_text(&query_text, text_box[2], 13.0);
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
    let _ = canvas.text_clipped(text_box, 13.0, query_color, TextAlign::Left, &fitted_query);

    let list_y = body[1] + row_h + gap;
    let list_h = (body[1] + body[3] - list_y).max(0.0);
    let max_rows = ((list_h + gap) / (row_h + gap)).floor().max(0.0) as usize;
    if max_rows == 0 {
        return;
    }

    let matches = filter_controls(
        None,
        &state.palette_query,
        state.snapshot.transport,
        state.snapshot.capabilities,
        false,
    );
    let translator = state.translator();

    if matches.is_empty() {
        let empty_rect = [body[0], list_y, body[2], 24.0_f32.min(list_h)];
        let fitted = fit_text("No matching controls.", empty_rect[2], 13.0);
        let _ = canvas.text_clipped(
            empty_rect,
            13.0,
            palette.text_muted,
            TextAlign::Left,
            &fitted,
        );
        return;
    }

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
        let ink = contrast_ink(bg, palette);

        if is_focused {
            canvas.glow_rect(row_rect, 8.0, palette.focus_halo);
        }
        draw_shell_panel(canvas, shell, row_rect, 8.0, bg);
        canvas.outline(
            row_rect,
            8.0,
            if is_focused { 2.0 } else { 1.0 },
            if is_focused {
                palette.focus_halo
            } else {
                palette.border_subtle
            },
        );

        let label = translator.tl(spec.label_key);
        let display = format!("{label} [{}]", spec.id);
        let inner_rect = [
            row_rect[0] + 10.0,
            row_rect[1] + 4.0,
            (row_rect[2] - 20.0).max(0.0),
            (row_rect[3] - 8.0).max(0.0),
        ];
        let fitted = fit_text(&display, inner_rect[2], 13.0);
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
        let _ = canvas.text_clipped(inner_rect, 13.0, ink, TextAlign::Left, &fitted);
    }
}

/// Renders the file-driven quality presets modal with override notice and preset buttons.
fn draw_presets_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let note_h = 22.0_f32;
    let note_rect = [body[0], body[1], body[2], note_h];
    let note = fit_text(
        "File-driven catalog (placeholder defaults active; override via config file).",
        note_rect[2],
        12.0,
    );
    let _ = canvas.text_clipped(note_rect, 12.0, palette.text_muted, TextAlign::Left, &note);

    let grid_y = body[1] + note_h + 8.0;
    let grid_h = (body[1] + body[3] - grid_y).max(0.0);
    let gap = 8.0_f32;
    let cols: usize = if body[2] >= 440.0 { 2 } else { 1 };
    let col_w = (body[2] - gap * ((cols - 1) as f32)) / (cols as f32);
    let card_h = if metrics.touch { 56.0 } else { 52.0 };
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

        let bg = if is_active {
            palette.accent_soft.blend_over(surface_2)
        } else {
            surface_2
        };
        let ink = contrast_ink(bg, palette);
        let radius = if shell == UiShellId::Vector01 {
            4.0
        } else {
            10.0
        };

        if is_focused {
            canvas.glow_rect(rect, radius, palette.focus_halo);
        }
        draw_shell_panel(canvas, shell, rect, radius, bg);
        canvas.outline(
            rect,
            radius,
            if is_focused { 2.0 } else { 1.0 },
            if is_focused {
                palette.focus_halo
            } else if is_active {
                palette.accent
            } else {
                palette.border_subtle
            },
        );

        let title_rect = [x + 10.0, y + 6.0, (col_w - 20.0).max(0.0), 18.0];
        let title_str = if is_active {
            format!("* {}", preset.label)
        } else {
            preset.label.clone()
        };
        let fitted_title = fit_text(&title_str, title_rect[2], 13.0);

        let meta = format!(
            "{} kbps | {} fps | CRF {}",
            preset.video_bitrate_kbps.unwrap_or(0),
            preset.framerate.unwrap_or(0),
            preset.crf.unwrap_or(0)
        );
        let meta_rect = [x + 10.0, y + 28.0, (col_w - 20.0).max(0.0), 16.0];
        let fitted_meta = fit_text(&meta, meta_rect[2], 11.0);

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
        let _ = canvas.text_clipped(title_rect, 13.0, ink, TextAlign::Left, &fitted_title);
        let _ = canvas.text_clipped(
            meta_rect,
            11.0,
            palette.text_secondary,
            TextAlign::Left,
            &fitted_meta,
        );
    }
}

/// Renders the QR pairing placeholder matrix, server URL, and TOFU TLS fingerprint readout.
fn draw_pair_qr_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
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

    let compact = body[2] < 420.0;
    let qr_size = if compact {
        body[3].sub_sat_min(btn_h + 96.0).clamp(84.0, 124.0)
    } else {
        body[3].clamp(96.0, 156.0)
    };
    let qr_x = if compact {
        body[0] + (body[2] - qr_size) * 0.5
    } else {
        body[0]
    };
    let qr_y = body[1];
    draw_qr_placeholder(canvas, [qr_x, qr_y, qr_size, qr_size]);

    let (info_x, info_y, info_w) = if compact {
        (body[0], qr_y + qr_size + 10.0, body[2])
    } else {
        (
            body[0] + qr_size + 16.0,
            body[1],
            (body[2] - qr_size - 16.0).max(120.0),
        )
    };

    let url_line = fit_text(&format!("Server: {url}"), info_w, 13.0);
    let _ = canvas.text_clipped(
        [info_x, info_y, info_w, 20.0],
        13.0,
        palette.text_primary,
        TextAlign::Left,
        &url_line,
    );

    let fp_line = fit_text(&format!("TOFU TLS: {fingerprint}"), info_w, 12.0);
    let _ = canvas.text_clipped(
        [info_x, info_y + 24.0, info_w, 18.0],
        12.0,
        palette.text_secondary,
        TextAlign::Left,
        &fp_line,
    );

    let hint_line = fit_text(
        "Scan QR or verify TLS fingerprint before trusting.",
        info_w,
        11.0,
    );
    let _ = canvas.text_clipped(
        [info_x, info_y + 46.0, info_w, 18.0],
        11.0,
        palette.text_muted,
        TextAlign::Left,
        &hint_line,
    );

    let action_y = (body[1] + body[3] - btn_h).max(info_y + 68.0);
    if action_y + btn_h <= body[1] + body[3] + 0.5 {
        let btn_w = info_w.clamp(120.0, 180.0);
        draw_button(
            canvas,
            palette,
            shell,
            "modal:action:copy_pair",
            ElementRole::Button,
            "Copy Pair URI",
            [info_x, action_y, btn_w, btn_h],
            focused_id == Some("modal:action:copy_pair"),
            false,
            true,
        );
    }
}

/// Draws a deterministic monochrome QR placeholder matrix inside `rect`.
fn draw_qr_placeholder(canvas: &mut Canvas, rect: [f32; 4]) {
    canvas.rounded_rect(rect, 6.0, Color::WHITE);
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

/// Renders the redacted JSON telemetry diagnostics summary and export button.
fn draw_diagnostics_body(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    body: [f32; 4],
    focused_id: Option<&str>,
) {
    let shell = state.active_shell;
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let gap = 10.0_f32;
    let box_h = (body[3] - btn_h - gap).max(60.0);
    let code_rect = [body[0], body[1], body[2], box_h];
    let surface_3 = palette.surface_3.blend_over(palette.bg_canvas);

    draw_shell_panel(canvas, shell, code_rect, 8.0, surface_3);
    canvas.outline(code_rect, 8.0, 1.0, palette.border_subtle);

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
            code_rect[0] + 10.0,
            code_rect[1] + 8.0 + (idx as f32) * line_h,
            (code_rect[2] - 20.0).max(0.0),
            line_h,
        ];
        let fitted = fit_text(line, lr[2], 12.0);
        let _ = canvas.text_clipped(lr, 12.0, palette.text_primary, TextAlign::Left, &fitted);
    }

    let btn_y = body[1] + box_h + gap;
    let btn_w = body[2].clamp(120.0, 200.0);
    draw_button(
        canvas,
        palette,
        shell,
        "modal:action:export_diag",
        ElementRole::Button,
        "Export JSON",
        [body[0], btn_y, btn_w, btn_h],
        focused_id == Some("modal:action:export_diag"),
        false,
        true,
    );
}

/// Renders a clean terse modal card with two summary lines and one primary action button.
#[expect(
    clippy::too_many_arguments,
    reason = "shared modal card layout helper renders summary lines and primary action"
)]
fn draw_action_card_body(
    canvas: &mut Canvas,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    shell: UiShellId,
    body: [f32; 4],
    focused_id: Option<&str>,
    line_one: &str,
    line_two: &str,
    action_id: &str,
    action_label: &str,
) {
    let btn_h = if metrics.touch { 48.0 } else { 36.0 };
    let surface_2 = palette.surface_2.blend_over(palette.bg_canvas);
    let info_h = (body[3] - btn_h - 12.0).max(52.0);
    let info_rect = [body[0], body[1], body[2], info_h];
    draw_shell_panel(canvas, shell, info_rect, 8.0, surface_2);
    canvas.outline(info_rect, 8.0, 1.0, palette.border_subtle);

    let l1 = fit_text(line_one, (body[2] - 20.0).max(0.0), 13.0);
    let _ = canvas.text_clipped(
        [
            body[0] + 10.0,
            body[1] + 10.0,
            (body[2] - 20.0).max(0.0),
            20.0,
        ],
        13.0,
        palette.text_primary,
        TextAlign::Left,
        &l1,
    );

    if info_h >= 54.0 {
        let l2 = fit_text(line_two, (body[2] - 20.0).max(0.0), 12.0);
        let _ = canvas.text_clipped(
            [
                body[0] + 10.0,
                body[1] + 34.0,
                (body[2] - 20.0).max(0.0),
                18.0,
            ],
            12.0,
            palette.text_secondary,
            TextAlign::Left,
            &l2,
        );
    }

    let btn_y = body[1] + info_h + 12.0;
    let btn_w = body[2].clamp(128.0, 200.0);
    draw_button(
        canvas,
        palette,
        shell,
        action_id,
        ElementRole::Button,
        action_label,
        [body[0], btn_y, btn_w, btn_h],
        focused_id == Some(action_id),
        false,
        true,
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

/// Draws the transient toast stack inside safe-area insets without overlapping interactive UI.
pub fn draw_toasts(canvas: &mut Canvas, state: &UiState, metrics: &DisplayMetrics) {
    if state.toasts.is_empty() {
        return;
    }

    let palette = palette_for_state(state);
    let shell = state.active_shell;
    let safe = metrics.safe_rect();
    let margin = 12.0_f32;
    let toast_w = (safe[2] - margin * 2.0).clamp(160.0, 320.0);
    let toast_h = 34.0_f32;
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

    canvas.begin_region(RegionKind::Osd, "toasts", [x, y_start, toast_w, stack_h]);

    let start_idx = state.toasts.len().saturating_sub(count);
    for (slot, toast) in state.toasts[start_idx..].iter().enumerate() {
        let ty = y_start + (slot as f32) * (toast_h + gap);
        let rect = [x, ty, toast_w, toast_h];
        let accent = match toast.level {
            ToastLevel::Info => palette.accent,
            ToastLevel::Success => palette.success,
            ToastLevel::Warn => palette.warning,
            ToastLevel::Error => palette.danger,
        };
        let radius = if shell == UiShellId::Vector01 {
            3.0
        } else {
            8.0
        };
        draw_shell_panel(canvas, shell, rect, radius, bg);
        canvas.fill_rect([x, ty + 4.0, 4.0, toast_h - 8.0], accent);
        canvas.outline(rect, radius, 1.0, palette.border_subtle);

        let text_rect = [x + 12.0, ty + 4.0, (toast_w - 20.0).max(0.0), toast_h - 8.0];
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
        let _ = canvas.text_clipped(
            text_rect,
            12.0,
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
    fn all_modals_render_with_zero_lints_across_all_six_viewports() {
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
