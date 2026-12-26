/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! TACTILE theme Session Hub renderer.
//!
//! Renders the native SealSkin Hub with TACTILE's machined hardware console aesthetic: crisp
//! tactile bevels, left hardware rail accent bars, recessed switch cards, bold industrial
//! headers, and illuminated emerald/amber LED indicators on active running sessions.

use crate::draw::Canvas;
use crate::input::DisplayMetrics;
use crate::state::UiState;
use crate::theme::ShellPalette;

use super::{HubThemeStyle, draw_hub_layout};

/// Returns TACTILE's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 10.0,
        btn_radius: 8.0,
        chamfer: 0.0,
        specular_alpha: if theme_dark { 52 } else { 112 },
        shadow_alpha: if theme_dark { 148 } else { 54 },
        recessed_bevel: true,
        index_callouts: false,
        neon_stage: false,
    }
}

/// Renders TACTILE's warm machined console edge sheen on GPU surfaces.
pub(super) fn draw_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    enter_t: f32,
) {
    if !canvas.is_gpu() {
        return;
    }
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    let max_dim = vw.max(vh);
    let scale_a = |base: u8| -> u8 { (f32::from(base) * enter_t).round().clamp(0.0, 255.0) as u8 };
    let a1 = scale_a(if state.theme_dark { 28 } else { 16 });
    let a2 = scale_a(if state.theme_dark { 22 } else { 12 });
    canvas.radial_glow(
        [vw * 0.22, vh * 0.06],
        max_dim * 0.44,
        palette.accent.with_alpha(a1),
    );
    canvas.radial_glow(
        [vw * 0.82, vh * 0.92],
        max_dim * 0.42,
        palette.warning.with_alpha(a2),
    );
}

/// Renders the TACTILE Session Hub into `canvas`.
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
