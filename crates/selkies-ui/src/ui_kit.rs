/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared PS5-grade widget primitives built on [`Canvas`] for all four Selkies shells and the
//! Session Hub.
//!
//! Every helper composes cleanly across GPU, CPU, and headless Inspect targets: GPU mode emits
//! analytic shadows, radial glows, vertical/horizontal gradients, and top specular hairlines; CPU
//! mode renders crisp antialiased geometry without blur passes; Inspect mode preserves accurate
//! interior fill sampling with zero outline or shadow pollution.

use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::state::GamepadSnapshot;
use crate::theme::{Color, ShellPalette};

/// Linearly interpolates between straight-alpha sRGB colors `a` and `b` by `t` in `[0.0, 1.0]`.
pub fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    a.lerp(b, t)
}

/// Linearly interpolates rectangle `[x, y, w, h]` from `a` toward `b` by `t`, clamping width and
/// height to non-negative values so spring overshoot stays geometrically valid.
pub fn lerp_rect(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        (a[2] + (b[2] - a[2]) * t).max(0.0),
        (a[3] + (b[3] - a[3]) * t).max(0.0),
    ]
}

/// Draws the Selkies brand medallion mark (gradient squircle badge with specular rim and crisp
/// Phosphor emblem) so every shell identifies itself as Selkies.
pub fn draw_selkies_mark(
    canvas: &mut Canvas,
    rect: [f32; 4],
    accent_l: Color,
    accent_r: Color,
    fg: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let radius = (rect[2].min(rect[3]) * 0.28).clamp(4.0, 12.0);
    if canvas.is_gpu() {
        canvas.focus_glow(rect, radius, 6.0, accent_l.with_alpha(92));
    }
    canvas.grad_h(rect, radius, accent_l, accent_r);
    let inset = radius.clamp(2.0, rect[2] * 0.25);
    let spec_w = (rect[2] - inset * 2.0).max(0.0);
    if spec_w > 1.0 {
        canvas.hairline_h(
            rect[0] + inset,
            rect[1] + 1.0,
            spec_w,
            Color::rgba(255, 255, 255, 84),
        );
    }
    canvas.outline(rect, radius, 1.0, Color::rgba(255, 255, 255, 58));
    let icon_sz = (rect[2].min(rect[3]) * 0.62).clamp(10.0, 28.0);
    canvas.icon(rect, icon_sz, icons::ui::MONITOR, fg);
}

/// Draws an elevated frosted glass panel with GPU drop shadow, vertical gradient body, 1px top
/// specular highlight hairline, and crisp 1px outer border.
#[expect(
    clippy::too_many_arguments,
    reason = "public PS5 glass_panel primitive exposes explicit fill, border, specular, and shadow controls"
)]
pub fn glass_panel(
    canvas: &mut Canvas,
    rect: [f32; 4],
    radius: f32,
    fill_top: Color,
    fill_bot: Color,
    border: Color,
    specular_alpha: u8,
    shadow_color: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    if shadow_color.a > 0 {
        canvas.shadow(rect, radius, 14.0, 5.0, shadow_color);
    }
    canvas.grad_v(rect, radius, fill_top, fill_bot);
    if specular_alpha > 0 {
        let inset = radius.clamp(2.0, rect[2] * 0.25);
        let line_w = (rect[2] - inset * 2.0).max(0.0);
        if line_w > 1.0 {
            canvas.hairline_h(
                rect[0] + inset,
                rect[1] + 1.0,
                line_w,
                Color::rgba(255, 255, 255, specular_alpha),
            );
        }
    }
    if border.a > 0 {
        canvas.outline(rect, radius, 1.0, border);
    }
}

/// Draws a 45-degree chamfered technical panel (Vector-01 aesthetic) with an optional left
/// vertical status accent bar and crisp 1px chamfered border.
pub fn chamfer_panel(
    canvas: &mut Canvas,
    rect: [f32; 4],
    cut: f32,
    fill: Color,
    border: Color,
    accent_bar: Option<Color>,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    canvas.chamfer_rect(rect, cut, fill);
    if let Some(bar_col) = accent_bar
        && bar_col.a > 0
    {
        let pad_y = (cut * 0.65).clamp(2.0, rect[3] * 0.3);
        let bar_h = (rect[3] - pad_y * 2.0).max(2.0);
        canvas.fill_rect([rect[0] + 1.0, rect[1] + pad_y, 3.0, bar_h], bar_col);
    }
    if border.a > 0 {
        canvas.chamfer_outline(rect, cut, 1.0, border);
    }
}

/// Draws a pill toggle switch with glowing gradient active track, optional focus halo, and smooth
/// white circular thumb knob.
pub fn toggle_switch(
    canvas: &mut Canvas,
    rect: [f32; 4],
    on: bool,
    accent_l: Color,
    accent_r: Color,
    track_off: Color,
    focused: bool,
) {
    toggle_switch_animated(
        canvas,
        rect,
        if on { 1.0 } else { 0.0 },
        accent_l,
        accent_r,
        track_off,
        focused,
        false,
    );
}

/// Draws a GPU-animated pill toggle switch whose track tint, glow intensity, and circular thumb
/// interpolate smoothly across `slide_t` in `[0.0, 1.0]`.
#[expect(
    clippy::too_many_arguments,
    reason = "public animated toggle primitive exposes slide progress, dual accent gradient, track, focus, and hover states"
)]
pub fn toggle_switch_animated(
    canvas: &mut Canvas,
    rect: [f32; 4],
    slide_t: f32,
    accent_l: Color,
    accent_r: Color,
    track_off: Color,
    focused: bool,
    hovered: bool,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let t = slide_t.clamp(0.0, 1.0);
    let radius = rect[3] * 0.5;
    if focused {
        canvas.focus_glow(rect, radius, 8.0, accent_r.with_alpha(128));
    } else if hovered {
        canvas.focus_glow(rect, radius, 5.0, accent_r.with_alpha(68));
    }

    let base_off = if hovered {
        lerp_color(track_off, Color::WHITE, 0.08)
    } else {
        track_off
    };
    let track_l = lerp_color(base_off, accent_l, t);
    let track_r = lerp_color(base_off, accent_r, t);
    if t > 0.02 {
        let glow_alpha = (76.0 * t).round().clamp(0.0, 255.0) as u8;
        canvas.focus_glow(rect, radius, 5.0, accent_l.with_alpha(glow_alpha));
        canvas.grad_h(rect, radius, track_l, track_r);
    } else {
        canvas.rounded_rect(rect, radius, base_off);
    }
    let border_alpha = if hovered { 72 } else { 42 };
    let border_col = lerp_color(
        Color::rgba(255, 255, 255, border_alpha),
        accent_r.with_alpha(120),
        t,
    );
    canvas.outline(rect, radius, 1.0, border_col);

    let pad = (rect[3] * 0.14).clamp(2.0, 4.0);
    let knob_r = (radius - pad).max(3.0);
    let ky = rect[1] + radius;
    let left_x = rect[0] + radius;
    let right_x = (rect[0] + rect[2] - radius).max(left_x);
    let kx = left_x + (right_x - left_x) * t;
    let knob_rect = [kx - knob_r, ky - knob_r, knob_r * 2.0, knob_r * 2.0];
    canvas.shadow(knob_rect, knob_r, 4.0, 1.5, Color::rgba(0, 0, 0, 96));
    canvas.circle([kx, ky], knob_r, Color::WHITE);
}

/// Draws a continuous range slider with rounded trough, horizontal gradient fill, and glowing
/// circular thumb.
#[expect(
    clippy::too_many_arguments,
    reason = "public PS5 slider_bar primitive exposes track, gradient fill, thumb, and focus styling"
)]
pub fn slider_bar(
    canvas: &mut Canvas,
    rect: [f32; 4],
    frac: f32,
    fill_l: Color,
    fill_r: Color,
    track_bg: Color,
    thumb_col: Color,
    focused: bool,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let f = frac.clamp(0.0, 1.0);
    let track_h = (rect[3] * 0.34).clamp(4.0, 8.0);
    let track_r = track_h * 0.5;
    let cy = rect[1] + rect[3] * 0.5;
    let track_y = cy - track_r;
    let thumb_r = (rect[3] * 0.42).clamp(5.0, 10.0);

    canvas.rounded_rect([rect[0], track_y, rect[2], track_h], track_r, track_bg);

    let usable_w = (rect[2] - thumb_r * 2.0).max(0.0);
    let tx = rect[0] + thumb_r + usable_w * f;
    let fill_w = (tx - rect[0]).clamp(0.0, rect[2]);
    if fill_w > 1.0 {
        canvas.grad_h([rect[0], track_y, fill_w, track_h], track_r, fill_l, fill_r);
    }

    if focused {
        canvas.radial_glow([tx, cy], thumb_r * 2.2, fill_r.with_alpha(120));
    }
    let thumb_box = [tx - thumb_r, cy - thumb_r, thumb_r * 2.0, thumb_r * 2.0];
    canvas.shadow(thumb_box, thumb_r, 5.0, 2.0, Color::rgba(0, 0, 0, 120));
    canvas.circle([tx, cy], thumb_r, thumb_col);
    canvas.outline(thumb_box, thumb_r, 1.5, fill_r);
}

/// Draws a TACTILE horizontal gesture scrubber with stepped stop labels and a vertical pill
/// position indicator.
#[expect(
    clippy::too_many_arguments,
    reason = "public PS5 scrubber_bar primitive accepts gradient colors, stops, and label ink"
)]
pub fn scrubber_bar(
    canvas: &mut Canvas,
    rect: [f32; 4],
    frac: f32,
    fill_l: Color,
    fill_r: Color,
    track_bg: Color,
    stops: &[&str],
    fg: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let f = frac.clamp(0.0, 1.0);
    let has_stops = !stops.is_empty();
    let track_h = if has_stops {
        (rect[3] * 0.36).clamp(6.0, 12.0)
    } else {
        (rect[3] * 0.55).clamp(8.0, 16.0)
    };
    let track_r = track_h * 0.5;
    let track_y = rect[1] + 3.0;

    canvas.rounded_rect([rect[0], track_y, rect[2], track_h], track_r, track_bg);
    let fill_w = (rect[2] * f).clamp(0.0, rect[2]);
    if fill_w > 1.0 {
        canvas.grad_h([rect[0], track_y, fill_w, track_h], track_r, fill_l, fill_r);
    }

    // Draw subtle vertical stop ticks along the trough.
    if stops.len() > 1 {
        let denom = (stops.len() - 1) as f32;
        for idx in 0..stops.len() {
            let sx = rect[0] + rect[2] * ((idx as f32) / denom);
            canvas.hairline_v(
                sx,
                track_y + 2.0,
                (track_h - 4.0).max(2.0),
                fg.with_alpha(96),
            );
        }
    }

    // Crisp glowing vertical indicator bar at the active value.
    let bar_w = 4.0_f32;
    let bar_h = track_h + 6.0;
    let bx = (rect[0] + rect[2] * f - bar_w * 0.5).clamp(rect[0], rect[0] + rect[2] - bar_w);
    let by = track_y - 3.0;
    canvas.focus_glow([bx, by, bar_w, bar_h], 2.0, 6.0, fill_r.with_alpha(120));
    canvas.rounded_rect([bx, by, bar_w, bar_h], 2.0, Color::WHITE);

    // Render stop labels cleanly underneath the scrubber trough.
    if has_stops {
        let label_y = track_y + track_h + 6.0;
        let label_h = (rect[1] + rect[3] - label_y).max(10.0);
        let label_sz = (label_h * 0.72).clamp(9.0, 11.0);
        let count = stops.len();
        let seg_w = rect[2] / (count as f32);
        for (idx, &stop) in stops.iter().enumerate() {
            let align = if count == 1 {
                TextAlign::Center
            } else if idx == 0 {
                TextAlign::Left
            } else if idx + 1 == count {
                TextAlign::Right
            } else {
                TextAlign::Center
            };
            let cell = [rect[0] + (idx as f32) * seg_w, label_y, seg_w, label_h];
            let fitted = canvas.fit_text_face(Face::MonoBold, label_sz, stop, seg_w);
            let _ = canvas.text_clipped_face(cell, label_sz, Face::MonoBold, fg, align, &fitted);
        }
    }
}

/// Draws a crisp monospaced uppercase status badge pill.
pub fn badge_pill(
    canvas: &mut Canvas,
    rect: [f32; 4],
    label: &str,
    fg: Color,
    bg: Color,
    border: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let radius = rect[3] * 0.5;
    canvas.rounded_rect(rect, radius, bg);
    if border.a > 0 {
        canvas.outline(rect, radius, 1.0, border);
    }
    let pad_x = (rect[3] * 0.28).clamp(4.0, 10.0);
    let inner = [
        rect[0] + pad_x,
        rect[1],
        (rect[2] - pad_x * 2.0).max(0.0),
        rect[3],
    ];
    let sz = (rect[3] * 0.54).clamp(9.0, 12.0).min(inner[3]);
    let fitted = canvas.fit_text_face(Face::MonoBold, sz, label, inner[2]);
    let _ = canvas.text_clipped_face(inner, sz, Face::MonoBold, fg, TextAlign::Center, &fitted);
}

/// Draws an uppercase monospaced section kicker header with an optional right-aligned status tag.
pub fn section_kicker(
    canvas: &mut Canvas,
    rect: [f32; 4],
    title: &str,
    right_tag: Option<(&str, Color)>,
    color: Color,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let sz = (rect[3] * 0.62).clamp(9.0, 12.0).min(rect[3]);
    let right_w = if let Some((tag, tag_col)) = right_tag {
        let measured = canvas.measure_text_face(Face::Mono, sz, tag).0;
        let alloc_w = measured.min(rect[2] * 0.45);
        let tag_rect = [rect[0] + rect[2] - alloc_w, rect[1], alloc_w, rect[3]];
        let fitted = canvas.fit_text_face(Face::Mono, sz, tag, alloc_w);
        let _ =
            canvas.text_clipped_face(tag_rect, sz, Face::Mono, tag_col, TextAlign::Right, &fitted);
        alloc_w + 8.0
    } else {
        0.0
    };

    let title_w = (rect[2] - right_w).max(0.0);
    let title_rect = [rect[0], rect[1], title_w, rect[3]];
    let fitted = canvas.fit_text_face(Face::MonoBold, sz, title, title_w);
    let _ = canvas.text_clipped_face(
        title_rect,
        sz,
        Face::MonoBold,
        color,
        TextAlign::Left,
        &fitted,
    );
}

/// Draws a multi-colored horizontal stacked waterfall bar representing pipeline latency stages
/// (for example capture, encode, wire, decode, and present milliseconds).
pub fn stacked_waterfall_bar(
    canvas: &mut Canvas,
    rect: [f32; 4],
    segments: &[(f32, Color)],
    radius: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let total: f32 = segments
        .iter()
        .map(|&(v, _)| if v.is_finite() && v > 0.0 { v } else { 0.0 })
        .sum();
    if total <= f32::EPSILON {
        canvas.rounded_rect(rect, radius, Color::rgba(255, 255, 255, 22));
        return;
    }

    canvas.push_clip(rect);
    let mut cursor_x = rect[0];
    let end_x = rect[0] + rect[2];
    let active_count = segments
        .iter()
        .filter(|&&(v, c)| v.is_finite() && v > 0.0 && c.a > 0)
        .count();
    let mut drawn = 0_usize;

    for &(val, col) in segments {
        if !val.is_finite() || val <= 0.0 || col.a == 0 {
            continue;
        }
        drawn += 1;
        let seg_w = if drawn == active_count {
            (end_x - cursor_x).max(0.0)
        } else {
            ((val / total) * rect[2]).max(1.0)
        };
        let draw_w = if drawn < active_count && seg_w > 3.0 {
            seg_w - 1.0
        } else {
            seg_w
        };
        let seg_r = if active_count == 1 {
            radius
        } else {
            radius.min(draw_w * 0.35).min(rect[3] * 0.5)
        };
        canvas.rounded_rect([cursor_x, rect[1], draw_w, rect[3]], seg_r, col);
        cursor_x += seg_w;
    }
    canvas.pop_clip();
}

/// Draws a stylized interactive gamepad diagnostic silhouette inside `rect`, highlighting pressed
/// buttons from `pressed_mask`:
///
/// - Bits `0..=3`: D-pad Up, Down, Left, Right
/// - Bits `4..=7`: L1, R1, L2, R2
/// - Bits `8..=11`: South (A), East (B), West (X), North (Y)
/// - Bits `12..=14`: Select, Start, Guide
pub fn gamepad_visualizer(
    canvas: &mut Canvas,
    rect: [f32; 4],
    palette: &ShellPalette,
    pressed_mask: u16,
) {
    if rect[2] < 40.0 || rect[3] < 24.0 {
        return;
    }
    let pressed = |bit: u16| -> bool { (pressed_mask & (1_u16 << bit)) != 0 };
    let pad_w = rect[2].min(rect[3] * 1.85);
    let pad_h = pad_w / 1.85;
    let ox = rect[0] + (rect[2] - pad_w) * 0.5;
    let oy = rect[1] + (rect[3] - pad_h) * 0.5;

    // Shoulder triggers and bumpers.
    let bump_w = pad_w * 0.22;
    let bump_h = (pad_h * 0.11).max(4.0);
    let lb_rect = [ox + pad_w * 0.12, oy + pad_h * 0.04, bump_w, bump_h];
    let rb_rect = [
        ox + pad_w * 0.88 - bump_w,
        oy + pad_h * 0.04,
        bump_w,
        bump_h,
    ];
    for (r, is_on) in [
        (lb_rect, pressed(4) || pressed(6)),
        (rb_rect, pressed(5) || pressed(7)),
    ] {
        let col = if is_on {
            palette.accent
        } else {
            palette.surface_3
        };
        if is_on {
            canvas.focus_glow(r, bump_h * 0.5, 5.0, palette.accent.with_alpha(120));
        }
        canvas.rounded_rect(r, bump_h * 0.5, col);
        canvas.outline(r, bump_h * 0.5, 1.0, palette.border_subtle);
    }

    // Main controller body silhouette.
    let body = [
        ox + pad_w * 0.06,
        oy + pad_h * 0.16,
        pad_w * 0.88,
        pad_h * 0.72,
    ];
    let body_r = body[3] * 0.36;
    canvas.shadow(body, body_r, 10.0, 4.0, Color::rgba(0, 0, 0, 110));
    canvas.grad_v(body, body_r, palette.surface_2, palette.surface_1);
    canvas.outline(body, body_r, 1.0, palette.border_strong);

    // Left D-pad cross.
    let dpad_cx = ox + pad_w * 0.24;
    let dpad_cy = oy + pad_h * 0.44;
    let arm = (pad_h * 0.11).max(4.0);
    let dpad_parts = [
        (
            [dpad_cx - arm * 0.5, dpad_cy - arm * 1.5, arm, arm],
            pressed(0),
        ),
        (
            [dpad_cx - arm * 0.5, dpad_cy + arm * 0.5, arm, arm],
            pressed(1),
        ),
        (
            [dpad_cx - arm * 1.5, dpad_cy - arm * 0.5, arm, arm],
            pressed(2),
        ),
        (
            [dpad_cx + arm * 0.5, dpad_cy - arm * 0.5, arm, arm],
            pressed(3),
        ),
    ];
    canvas.rounded_rect(
        [dpad_cx - arm * 0.5, dpad_cy - arm * 0.5, arm, arm],
        2.0,
        palette.surface_3,
    );
    for (r, is_on) in dpad_parts {
        let col = if is_on {
            palette.accent
        } else {
            palette.surface_3
        };
        if is_on {
            canvas.focus_glow(r, 2.0, 4.0, palette.accent.with_alpha(128));
        }
        canvas.rounded_rect(r, 2.0, col);
    }

    // Right ABXY diamond cluster.
    let face_cx = ox + pad_w * 0.76;
    let face_cy = oy + pad_h * 0.44;
    let btn_r = (pad_h * 0.068).max(3.5);
    let btn_off = btn_r * 2.1;
    let face_buttons = [
        ([face_cx, face_cy + btn_off], pressed(8), palette.success),
        ([face_cx + btn_off, face_cy], pressed(9), palette.danger),
        (
            [face_cx - btn_off, face_cy],
            pressed(10),
            palette.focus_halo,
        ),
        ([face_cx, face_cy - btn_off], pressed(11), palette.warning),
    ];
    for (pos, is_on, active_col) in face_buttons {
        let col = if is_on { active_col } else { palette.surface_3 };
        if is_on {
            canvas.radial_glow(pos, btn_r * 2.2, active_col.with_alpha(130));
        }
        canvas.circle(pos, btn_r, col);
        canvas.outline(
            [pos[0] - btn_r, pos[1] - btn_r, btn_r * 2.0, btn_r * 2.0],
            btn_r,
            1.0,
            if is_on {
                active_col
            } else {
                palette.border_subtle
            },
        );
    }

    // Dual analog thumbsticks.
    let stick_r = (pad_h * 0.11).max(5.0);
    for cx_frac in [0.38_f32, 0.62_f32] {
        let sc = [ox + pad_w * cx_frac, oy + pad_h * 0.68];
        canvas.circle(sc, stick_r, palette.surface_1);
        canvas.circle(sc, stick_r * 0.68, palette.surface_3);
        canvas.outline(
            [
                sc[0] - stick_r,
                sc[1] - stick_r,
                stick_r * 2.0,
                stick_r * 2.0,
            ],
            stick_r,
            1.0,
            palette.border_subtle,
        );
    }

    // Center Select, Guide, and Start buttons.
    let mid_y = oy + pad_h * 0.36;
    let center_dots = [
        (ox + pad_w * 0.44, 3.0_f32, pressed(12)),
        (ox + pad_w * 0.50, 4.5_f32, pressed(14)),
        (ox + pad_w * 0.56, 3.0_f32, pressed(13)),
    ];
    for (cx, r, is_on) in center_dots {
        let col = if is_on {
            palette.accent
        } else {
            palette.text_muted.with_alpha(120)
        };
        if is_on {
            canvas.radial_glow([cx, mid_y], r * 2.5, palette.accent.with_alpha(130));
        }
        canvas.circle([cx, mid_y], r, col);
    }
}

/// Draws a live analog-and-digital gamepad visualizer directly from a real [`GamepadSnapshot`].
///
/// Renders proportional analog trigger bars (`buttons[6..8]`), bumpers (`buttons[4..6]`), D-pad
/// (`buttons[12..16]`), Back/Start (`buttons[8..10]`), ABXY face buttons (`buttons[0..4]`), and
/// physically displaced left/right analog thumbsticks (`axes[0..4]`).
pub fn live_gamepad_visualizer(
    canvas: &mut Canvas,
    rect: [f32; 4],
    pad: &GamepadSnapshot,
    palette: &ShellPalette,
) {
    if rect[2] < 48.0 || rect[3] < 28.0 {
        return;
    }
    let btn = |idx: usize| -> f32 { pad.buttons[idx].clamp(0.0, 1.0) };
    let pressed = |idx: usize| -> bool { btn(idx) > 0.5 };

    let pad_w = rect[2].min(rect[3] * 1.85);
    let pad_h = pad_w / 1.85;
    let ox = rect[0] + (rect[2] - pad_w) * 0.5;
    let oy = rect[1] + (rect[3] - pad_h) * 0.5;

    // Analog trigger bars (LT = buttons[6], RT = buttons[7]).
    let trig_w = pad_w * 0.22;
    let trig_h = (pad_h * 0.08).max(4.0);
    let lt_rect = [ox + pad_w * 0.12, oy + pad_h * 0.02, trig_w, trig_h];
    let rt_rect = [
        ox + pad_w * 0.88 - trig_w,
        oy + pad_h * 0.02,
        trig_w,
        trig_h,
    ];
    for (tr, val) in [(lt_rect, btn(6)), (rt_rect, btn(7))] {
        let r = trig_h * 0.5;
        canvas.rounded_rect(tr, r, palette.surface_3);
        let fill_w = (tr[2] * val).clamp(0.0, tr[2]);
        if fill_w > 1.0 {
            if val > 0.25 {
                canvas.focus_glow(
                    [tr[0], tr[1], fill_w, tr[3]],
                    r,
                    4.0,
                    palette.accent.with_alpha(110),
                );
            }
            canvas.grad_h(
                [tr[0], tr[1], fill_w, tr[3]],
                r,
                palette.focus_halo,
                palette.accent,
            );
        }
        canvas.outline(tr, r, 1.0, palette.border_subtle);
    }

    // Shoulder bumpers (LB = buttons[4], RB = buttons[5]).
    let bump_w = pad_w * 0.22;
    let bump_h = (pad_h * 0.09).max(4.0);
    let lb_rect = [ox + pad_w * 0.12, oy + pad_h * 0.12, bump_w, bump_h];
    let rb_rect = [
        ox + pad_w * 0.88 - bump_w,
        oy + pad_h * 0.12,
        bump_w,
        bump_h,
    ];
    for (r, is_on) in [(lb_rect, pressed(4)), (rb_rect, pressed(5))] {
        let col = if is_on {
            palette.accent
        } else {
            palette.surface_3
        };
        if is_on {
            canvas.focus_glow(r, bump_h * 0.5, 5.0, palette.accent.with_alpha(132));
        }
        canvas.rounded_rect(r, bump_h * 0.5, col);
        canvas.outline(r, bump_h * 0.5, 1.0, palette.border_subtle);
    }

    // Main controller body silhouette.
    let body = [
        ox + pad_w * 0.06,
        oy + pad_h * 0.22,
        pad_w * 0.88,
        pad_h * 0.70,
    ];
    let body_r = body[3] * 0.36;
    canvas.shadow(body, body_r, 10.0, 4.0, Color::rgba(0, 0, 0, 110));
    canvas.grad_v(body, body_r, palette.surface_2, palette.surface_1);
    canvas.outline(body, body_r, 1.0, palette.border_strong);

    // D-pad cross (Up=12, Down=13, Left=14, Right=15).
    let dpad_cx = ox + pad_w * 0.24;
    let dpad_cy = oy + pad_h * 0.49;
    let arm = (pad_h * 0.105).max(4.0);
    canvas.rounded_rect(
        [dpad_cx - arm * 0.5, dpad_cy - arm * 0.5, arm, arm],
        2.0,
        palette.surface_3,
    );
    let dpad_parts = [
        (
            [dpad_cx - arm * 0.5, dpad_cy - arm * 1.5, arm, arm],
            pressed(12),
        ),
        (
            [dpad_cx - arm * 0.5, dpad_cy + arm * 0.5, arm, arm],
            pressed(13),
        ),
        (
            [dpad_cx - arm * 1.5, dpad_cy - arm * 0.5, arm, arm],
            pressed(14),
        ),
        (
            [dpad_cx + arm * 0.5, dpad_cy - arm * 0.5, arm, arm],
            pressed(15),
        ),
    ];
    for (r, is_on) in dpad_parts {
        let col = if is_on {
            palette.accent
        } else {
            palette.surface_3
        };
        if is_on {
            canvas.focus_glow(r, 2.0, 4.0, palette.accent.with_alpha(132));
        }
        canvas.rounded_rect(r, 2.0, col);
    }

    // ABXY face cluster (A=0, B=1, X=2, Y=3).
    let face_cx = ox + pad_w * 0.76;
    let face_cy = oy + pad_h * 0.49;
    let btn_r = (pad_h * 0.065).max(3.5);
    let btn_off = btn_r * 2.1;
    let face_buttons = [
        ([face_cx, face_cy + btn_off], pressed(0), palette.success),
        ([face_cx + btn_off, face_cy], pressed(1), palette.danger),
        ([face_cx - btn_off, face_cy], pressed(2), palette.focus_halo),
        ([face_cx, face_cy - btn_off], pressed(3), palette.warning),
    ];
    for (pos, is_on, active_col) in face_buttons {
        let col = if is_on { active_col } else { palette.surface_3 };
        if is_on {
            canvas.radial_glow(pos, btn_r * 2.3, active_col.with_alpha(136));
        }
        canvas.circle(pos, btn_r, col);
        canvas.outline(
            [pos[0] - btn_r, pos[1] - btn_r, btn_r * 2.0, btn_r * 2.0],
            btn_r,
            1.0,
            if is_on {
                active_col
            } else {
                palette.border_subtle
            },
        );
    }

    // Live analog thumbsticks with physical deflection (L: axes[0..2], R: axes[2..4]).
    let socket_r = (pad_h * 0.115).max(5.5);
    let cap_r = socket_r * 0.62;
    let max_travel = (socket_r - cap_r * 0.45).max(1.5);
    let sticks = [
        (
            [ox + pad_w * 0.38, oy + pad_h * 0.72],
            pad.axes[0].clamp(-1.0, 1.0),
            pad.axes[1].clamp(-1.0, 1.0),
            pressed(10),
        ),
        (
            [ox + pad_w * 0.62, oy + pad_h * 0.72],
            pad.axes[2].clamp(-1.0, 1.0),
            pad.axes[3].clamp(-1.0, 1.0),
            pressed(11),
        ),
    ];
    for (center, ax, ay, clicked) in sticks {
        let mag = ax.hypot(ay).min(1.0);
        let active = clicked || mag > 0.12;
        canvas.circle(center, socket_r, palette.surface_1);
        canvas.outline(
            [
                center[0] - socket_r,
                center[1] - socket_r,
                socket_r * 2.0,
                socket_r * 2.0,
            ],
            socket_r,
            1.0,
            if active {
                palette.accent
            } else {
                palette.border_subtle
            },
        );
        let cap = [center[0] + ax * max_travel, center[1] + ay * max_travel];
        if active {
            canvas.radial_glow(cap, cap_r * 2.1, palette.accent.with_alpha(118));
        }
        canvas.circle(
            cap,
            cap_r,
            if clicked {
                palette.accent
            } else if active {
                lerp_color(palette.surface_3, palette.accent, 0.55)
            } else {
                palette.surface_3
            },
        );
    }

    // Center Back (buttons[8]) and Start (buttons[9]) pills.
    let mid_y = oy + pad_h * 0.40;
    for (cx, is_on) in [
        (ox + pad_w * 0.44, pressed(8)),
        (ox + pad_w * 0.56, pressed(9)),
    ] {
        let r = 3.2_f32;
        let col = if is_on {
            palette.accent
        } else {
            palette.text_muted.with_alpha(128)
        };
        if is_on {
            canvas.radial_glow([cx, mid_y], r * 2.4, palette.accent.with_alpha(132));
        }
        canvas.circle([cx, mid_y], r, col);
    }
}

/// Draws a sleek right-edge vertical scrollbar thumb inside `viewport` when `content_height`
/// exceeds `viewport[3]`, compressing cleanly during rubber-band overscroll.
pub fn draw_scrollbar(
    canvas: &mut Canvas,
    viewport: [f32; 4],
    scroll_pos: f32,
    overscroll_offset: f32,
    content_height: f32,
    thumb_color: Color,
    track_color: Color,
) {
    let vp_h = viewport[3];
    if vp_h <= 24.0 || content_height <= vp_h + 1.0 {
        return;
    }
    let bar_w = 5.0_f32;
    let margin = 2.5_f32;
    let track_x = viewport[0] + viewport[2] - bar_w - margin;
    let track_y = viewport[1] + 4.0;
    let track_h = (vp_h - 8.0).max(16.0);
    if track_color.a > 0 {
        canvas.rounded_rect([track_x, track_y, bar_w, track_h], bar_w * 0.5, track_color);
    }

    let max_scroll = (content_height - vp_h).max(1.0);
    let min_thumb = 28.0_f32.min(track_h);
    let base_thumb_h = ((vp_h / content_height) * track_h).clamp(min_thumb, track_h);
    let pull_compress = (overscroll_offset.abs() * 0.45).min(base_thumb_h * 0.45);
    let thumb_h = (base_thumb_h - pull_compress).max(18.0_f32.min(track_h));
    let travel = (track_h - thumb_h).max(0.0);
    let frac = ((scroll_pos + overscroll_offset) / max_scroll).clamp(0.0, 1.0);
    let thumb_y = track_y + travel * frac;
    canvas.rounded_rect([track_x, thumb_y, bar_w, thumb_h], bar_w * 0.5, thumb_color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::UiShellId;
    use crate::input::{DisplayMetrics, ViewportPreset};
    use crate::theme::{ThemeMode, Translucency};

    #[test]
    fn all_ui_kit_primitives_render_cleanly_across_gpu_cpu_and_inspect() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let palette =
            ShellPalette::for_shell(UiShellId::Pulse, ThemeMode::Dark, Translucency::Balanced);

        let draw_all = |canvas: &mut Canvas| {
            canvas.clear(palette.bg_canvas);
            glass_panel(
                canvas,
                [20.0, 20.0, 280.0, 160.0],
                14.0,
                palette.surface_2,
                palette.surface_1,
                palette.border_subtle,
                32,
                Color::rgba(0, 0, 0, 140),
            );
            chamfer_panel(
                canvas,
                [320.0, 20.0, 240.0, 120.0],
                10.0,
                palette.surface_1,
                palette.border_strong,
                Some(palette.accent),
            );
            toggle_switch(
                canvas,
                [40.0, 44.0, 48.0, 24.0],
                true,
                palette.focus_halo,
                palette.accent,
                palette.surface_3,
                true,
            );
            slider_bar(
                canvas,
                [40.0, 82.0, 220.0, 22.0],
                0.65,
                palette.focus_halo,
                palette.accent,
                palette.surface_3,
                Color::WHITE,
                true,
            );
            scrubber_bar(
                canvas,
                [40.0, 114.0, 220.0, 40.0],
                0.5,
                palette.focus_halo,
                palette.accent,
                palette.surface_3,
                &["Low", "Balanced", "Ultra"],
                palette.text_secondary,
            );
            badge_pill(
                canvas,
                [340.0, 40.0, 86.0, 22.0],
                "WEBRTC",
                palette.text_primary,
                palette.accent_soft,
                palette.border_strong,
            );
            section_kicker(
                canvas,
                [340.0, 72.0, 200.0, 18.0],
                "LATENCY PIPELINE",
                Some(("12.4 MS", palette.success)),
                palette.text_muted,
            );
            stacked_waterfall_bar(
                canvas,
                [340.0, 96.0, 200.0, 14.0],
                &[
                    (1.2, palette.focus_halo),
                    (3.4, palette.accent),
                    (5.6, palette.warning),
                    (2.2, palette.success),
                ],
                7.0,
            );
            gamepad_visualizer(
                canvas,
                [580.0, 20.0, 220.0, 140.0],
                &palette,
                0b0001_0001_0001,
            );
            draw_selkies_mark(
                canvas,
                [580.0, 176.0, 32.0, 32.0],
                palette.focus_halo,
                palette.accent,
                Color::WHITE,
            );
            toggle_switch_animated(
                canvas,
                [624.0, 180.0, 48.0, 24.0],
                0.55,
                palette.focus_halo,
                palette.accent,
                palette.surface_3,
                false,
                true,
            );
            let mut pad = GamepadSnapshot {
                index: 0,
                name: "Gamepad 1".to_owned(),
                buttons: [0.0; 16],
                axes: [0.6, -0.4, -0.3, 0.8],
            };
            pad.buttons[0] = 1.0;
            pad.buttons[6] = 0.75;
            pad.buttons[7] = 0.5;
            live_gamepad_visualizer(canvas, [820.0, 20.0, 220.0, 140.0], &pad, &palette);
        };

        let mut gpu = Canvas::new_gpu(metrics);
        draw_all(&mut gpu);
        let gpu_frame = gpu.into_gpu_frame().expect("gpu frame");
        assert!(!gpu_frame.is_empty());
        assert!(gpu_frame.commands.len() > 20);

        let mut cpu = Canvas::new_cpu(metrics);
        draw_all(&mut cpu);
        let surface = cpu.into_cpu_surface().expect("cpu surface");
        assert!(surface.pixels.iter().any(|&b| b != 0));

        let mut inspect = Canvas::new_inspect(metrics);
        draw_all(&mut inspect);
        let tree = inspect.into_inspect_tree();
        assert!(tree.lints().is_empty(), "lints: {:?}", tree.lints());
    }
}
