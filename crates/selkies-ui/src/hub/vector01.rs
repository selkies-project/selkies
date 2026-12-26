/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VECTOR-01 theme Session Hub renderer.
//!
//! Renders the native SealSkin Hub with VECTOR-01's precision technical telemetry HUD aesthetic:
//! 20px dot grid backdrop, 45-degree chamfered card corners, monospace capability tags (`NVENC`,
//! `DRI3`, `URL`, `E2EE V2`), numeric index callouts (`01`, `02`, ...), and crisp cyan/amber
//! telemetry hairlines.

use crate::draw::Canvas;
use crate::input::DisplayMetrics;
use crate::state::UiState;
use crate::theme::ShellPalette;

use super::{HubThemeStyle, draw_hub_layout};

/// Returns VECTOR-01's visual style profile for the Session Hub.
pub(super) const fn theme_style(theme_dark: bool) -> HubThemeStyle {
    HubThemeStyle {
        panel_radius: 6.0,
        btn_radius: 4.0,
        chamfer: 7.0,
        specular_alpha: if theme_dark { 34 } else { 64 },
        shadow_alpha: if theme_dark { 132 } else { 44 },
        recessed_bevel: false,
        index_callouts: true,
        neon_stage: false,
    }
}

/// Renders VECTOR-01's precision technical dot grid and corner cyan/amber telemetry glows.
pub(super) fn draw_backdrop(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    palette: &ShellPalette,
    enter_t: f32,
) {
    canvas.dot_grid(
        metrics.viewport_rect(),
        20.0,
        palette
            .accent
            .with_alpha(if state.theme_dark { 22 } else { 16 }),
    );
    if !canvas.is_gpu() {
        return;
    }
    let vw = metrics.width as f32;
    let vh = metrics.height as f32;
    let max_dim = vw.max(vh);
    let scale_a = |base: u8| -> u8 { (f32::from(base) * enter_t).round().clamp(0.0, 255.0) as u8 };
    let ac = scale_a(if state.theme_dark { 30 } else { 16 });
    let aw = scale_a(if state.theme_dark { 18 } else { 10 });
    canvas.radial_glow(
        [vw * 0.10, vh * 0.08],
        max_dim * 0.40,
        palette.accent.with_alpha(ac),
    );
    canvas.radial_glow(
        [vw * 0.92, vh * 0.92],
        max_dim * 0.36,
        palette.warning.with_alpha(aw),
    );
}

/// Renders the VECTOR-01 Session Hub into `canvas`.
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
