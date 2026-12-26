/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Built-in pure-Rust UI shell router across TACTILE, AURA, VECTOR-01, and PULSE.
//!
//! Each submodule implements one complete aesthetic shell over the shared [`Canvas`],
//! [`UiState`], and [`DisplayMetrics`] contract. [`draw_active_shell`] dispatches to the shell
//! named by [`UiState::active_shell`].

pub mod aura;
pub mod pulse;
pub mod tactile;
pub mod vector01;

use crate::contract::UiShellId;
use crate::draw::Canvas;
use crate::input::DisplayMetrics;
use crate::state::UiState;

/// Draws the active pure-Rust UI shell selected by [`UiState::active_shell`] into `canvas`.
pub fn draw_active_shell(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    match state.active_shell {
        UiShellId::Tactile => tactile::draw(canvas, state, metrics, focused_id),
        UiShellId::Aura => aura::draw(canvas, state, metrics, focused_id),
        UiShellId::Vector01 => vector01::draw(canvas, state, metrics, focused_id),
        UiShellId::Pulse => pulse::draw(canvas, state, metrics, focused_id),
    }
}
