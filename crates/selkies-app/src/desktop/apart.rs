/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the window's thread hands to the one that draws the primary window.

use super::*;
use crate::canvas::Scene;

impl DesktopApp {
    /// Has the primary window drawn by a thread of its own, where the graphics card draws it.
    pub(super) fn draw_apart(&self, renderer: WindowRenderer) -> Option<WindowRenderer> {
        let WindowRenderer::Card(card) = renderer else {
            return Some(renderer);
        };
        match Canvas::begin(*card) {
            Ok(canvas) => {
                let shower = Box::new(canvas.shower());
                self.front.painter.drawn_by(Some(shower));
                Some(WindowRenderer::Canvas(canvas))
            }
            Err(error) => {
                log::error!(target: "desktop", "there is no thread to draw with: {error}");
                None
            }
        }
    }

    /// Turns the camera off where the window cannot show that it is on.
    pub(super) fn guard_camera(&mut self, now: Instant) {
        let Some(WindowRenderer::Canvas(canvas)) = self.primary.as_ref().map(|p| &p.renderer)
        else {
            return;
        };
        if self.front.has_camera() && canvas.stands(now) {
            log::warn!(target: "desktop", "the camera goes off, as the window cannot show it");
            self.front.turn_camera(false);
        }
    }
}

/// Hands `canvas` what the window of `size` shows, with its `bar` and as far as it has `zoom`ed.
pub(super) fn hand(
    canvas: &mut Canvas<Presenter>,
    front: &mut FrontController,
    size: PhysicalSize<u32>,
    zoom: Option<VideoZoomState>,
    bar: Option<Small>,
) {
    let interface = (front.ui.changed() || !canvas.has_interface()).then(|| front.ui.draw_gpu());
    let streaming = front.mode == FrontMode::Streaming;
    let pictures = front.pictures().filter(|_| streaming || zoom.is_some());
    let live = pictures.as_ref().is_some_and(|slot| slot.lock().is_some());
    let shows_still = front.still_overlay.has_active_overlay() && (streaming || live);
    let hub = &front.ui.state;
    let preview = (zoom.is_some() && !live)
        .then(|| hub.hub_session_preview(&hub.hub.transition.session_id_or_app_id))
        .flatten()
        .map(|(_, preview)| Small {
            pixels: preview.rgba.clone(),
            width: preview.width,
            height: preview.height,
        });
    let scene = Scene {
        size: size.into(),
        logical: (front.ui.metrics.width, front.ui.metrics.height),
        pictures,
        preview,
        still: shows_still.then(|| Arc::clone(&front.still_overlay)),
        bar,
        pointer: front.pointer_drawn(),
        zoom,
    };
    canvas.hand(scene, interface);
}
