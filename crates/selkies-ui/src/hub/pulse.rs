/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PULSE theme Session Hub renderer.
//!
//! Renders the native SealSkin Hub as a console-grade dark spotlight stage with vibrant neon
//! magenta, violet, and cyan blooms, energetic gradient primary CTAs, glowing focus halos,
//! hero-style active session banner, and instant-play app spotlight tiles.

use crate::draw::Canvas;
use crate::input::DisplayMetrics;
use crate::state::UiState;
use crate::theme::{Color, ShellPalette};

use super::{HubThemeStyle, draw_hub_layout};

/// Returns PULSE's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 14.0,
        btn_radius: 10.0,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 46 } else { 96 },
        shadow_alpha: if theme_dark { 164 } else { 58 },
        recessed_bevel: false,
        index_callouts: false,
        neon_stage: true,
    }
}

/// Renders PULSE's dark console spotlight stage with neon magenta, violet, and cyan blooms.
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
    let scale_a = |base: u8| -> u8 { (f32::from(base) * enter_t).round().clamp(0.0, 255.0) as u8 };
    let (am, av, ac) = if state.theme_dark {
        (scale_a(54), scale_a(44), scale_a(38))
    } else {
        (scale_a(28), scale_a(22), scale_a(20))
    };
    canvas.radial_glow(
        [vw * 0.50, vh * 0.08],
        max_dim * 0.52,
        Color::rgba(236, 72, 153, am),
    );
    canvas.radial_glow(
        [vw * 0.14, vh * 0.64],
        max_dim * 0.46,
        Color::rgba(139, 92, 246, av),
    );
    canvas.radial_glow(
        [vw * 0.88, vh * 0.78],
        max_dim * 0.46,
        Color::rgba(34, 211, 238, ac),
    );
}

/// Renders the PULSE Session Hub into `canvas`.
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
