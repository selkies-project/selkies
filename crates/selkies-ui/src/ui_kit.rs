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
use crate::theme::{Color, ShellPalette};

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
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let radius = rect[3] * 0.5;
    if focused {
        canvas.focus_glow(rect, radius, 8.0, accent_r.with_alpha(128));
    }
    if on {
        canvas.focus_glow(rect, radius, 5.0, accent_l.with_alpha(76));
        canvas.grad_h(rect, radius, accent_l, accent_r);
    } else {
        canvas.rounded_rect(rect, radius, track_off);
        canvas.outline(rect, radius, 1.0, Color::rgba(255, 255, 255, 42));
    }

    let pad = (rect[3] * 0.14).clamp(2.0, 4.0);
    let knob_r = (radius - pad).max(3.0);
    let ky = rect[1] + radius;
    let kx = if on {
        rect[0] + rect[2] - radius
    } else {
        rect[0] + radius
    };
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
