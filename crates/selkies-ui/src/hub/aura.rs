/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! AURA theme Session Hub renderer.
//!
//! Renders the native SealSkin Hub with AURA's ethereal frosted translucent glass cards, animated
//! multi-point GPU radial blooms (violet, magenta/rose, and cyan/aqua), 1px top specular
//! highlights, airy spacing, and gentle pearl hover glows.

use crate::draw::Canvas;
use crate::input::DisplayMetrics;
use crate::state::UiState;
use crate::theme::{Color, ShellPalette};

use super::{HubThemeStyle, draw_hub_layout};

/// Returns AURA's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 18.0,
        btn_radius: 12.0,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 62 } else { 128 },
        shadow_alpha: if theme_dark { 118 } else { 42 },
        recessed_bevel: false,
        index_callouts: false,
        neon_stage: false,
    }
}

/// Renders AURA's animated multi-point ambient GPU radial blooms.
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
    let phase = state.motion.pulse_secs * 0.45;
    let drift_x = phase.sin() * (vw * 0.025);
    let drift_y = phase.cos() * (vh * 0.02);
    let scale_a = |base: u8| -> u8 { (f32::from(base) * enter_t).round().clamp(0.0, 255.0) as u8 };

    let (av, am, ac) = if state.theme_dark {
        (scale_a(48), scale_a(40), scale_a(36))
    } else {
        (scale_a(28), scale_a(24), scale_a(22))
    };
    canvas.radial_glow(
        [vw * 0.16 + drift_x, vh * 0.14 + drift_y],
        max_dim * 0.52,
        Color::rgba(194, 176, 248, av),
    );
    canvas.radial_glow(
        [vw * 0.84 - drift_x, vh * 0.20 - drift_y],
        max_dim * 0.48,
        Color::rgba(243, 164, 207, am),
    );
    canvas.radial_glow(
        [vw * 0.54 + drift_y, vh * 0.88 - drift_x * 0.5],
        max_dim * 0.50,
        Color::rgba(137, 227, 232, ac),
    );
}

/// Renders the AURA Session Hub into `canvas`.
pub(super) fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    draw_hub_layout(
        canvas,
        state,
        metrics,
        focused_id,
        theme_style(state.theme_dark),
        draw_backdrop,
    );
}
