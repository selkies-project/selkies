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

use crate::draw::Canvas;
use crate::icons;
use crate::state::GamepadSnapshot;
use crate::theme::{Color, ShellPalette};

/// Linearly interpolates between straight-alpha sRGB colors `a` and `b` by `t` in `[0.0, 1.0]`.
pub fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    a.lerp(b, t)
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

/// Draws a GPU-animated pill toggle switch whose track tint, glow intensity, and circular thumb
/// interpolate smoothly across `slide_t` in `[0.0, 1.0]`.
#[expect(
    clippy::too_many_arguments,
    reason = "a switch's place, its slide, its colors, and its states"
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
