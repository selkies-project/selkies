/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the window's thread hands to those that draw the windows.

use super::*;
use selkies_ui::batch::UiFrame;

use crate::canvas::{BarStripTarget, Scene};

impl DesktopApp {
    /// Has nothing drawn while the program is put away. Returns once that is so.
    pub(super) fn rest(&self, rests: bool) {
        let primary = self.primary.as_ref().map(|p| &p.renderer);
        let others = self.secondaries.values().map(|sec| &sec.renderer);
        for renderer in primary.into_iter().chain(others) {
            renderer.canvas.rest(rests);
        }
    }

    /// Turns the camera off where the window cannot show that it is on.
    pub(super) fn guard_camera(&mut self, now: Instant) {
        let Some(renderer) = self.primary.as_ref().map(|p| &p.renderer) else {
            return;
        };
        if self.front.has_camera() && renderer.canvas.stands(now) {
            log::warn!(target: "desktop", "the camera goes off, as the window cannot show it");
            self.front.turn_camera(false);
        }
    }
}

impl PrimaryWindow {
    /// Hands what the window of `size` shows to the thread that draws it, with its `bar` and as far as
    /// it has `zoom`ed, which the graphics card alone does. `at_once` is whether a game is played.
    #[expect(
        clippy::too_many_arguments,
        reason = "packs window scene state for the dedicated draw thread"
    )]
    pub(super) fn hand(
        &mut self,
        front: &mut FrontController,
        size: PhysicalSize<u32>,
        zoom: Option<VideoZoomState>,
        bar: Option<Small>,
        chop: bool,
        bar_crop: Option<(BarEdge, u32)>,
        bar_strip: Option<BarStripTarget>,
        at_once: bool,
    ) {
        let Renderer { canvas, is_gpu, .. } = &mut self.renderer;
        let zoom = zoom.filter(|_| *is_gpu);
        let changed = front.ui.changed();
        let interface =
            (*is_gpu && (changed || !canvas.has_interface())).then(|| front.ui.draw_gpu());
        if !*is_gpu && (changed || self.ui_surface.is_none()) {
            self.ui_surface = Some(Arc::new(front.ui.draw_cpu_sized(size.into())));
        }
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
            sheet: self.ui_surface.clone(),
            bar,
            pointer: front.pointer_drawn(),
            zoom,
            chop: chop && streaming,
            bar_crop: if chop && streaming { bar_crop } else { None },
            bar_strip: if chop && streaming { bar_strip } else { None },
            at_once,
        };
        canvas.hand(scene, interface);
    }
}

impl SecondaryWindow {
    /// Hands what the window of `size` shows to the thread that draws it, with its `bar`.
    pub(super) fn hand(
        &mut self,
        size: PhysicalSize<u32>,
        bar: Option<Small>,
        chop: bool,
        bar_crop: Option<(BarEdge, u32)>,
        bar_strip: Option<BarStripTarget>,
        at_once: bool,
    ) {
        let still = &self.still_overlay;
        let scene = Scene {
            size: size.into(),
            logical: size.into(),
            pictures: Some(Arc::clone(&self.newest)),
            still: still.has_active_overlay().then(|| Arc::clone(still)),
            bar,
            chop,
            bar_crop: if chop { bar_crop } else { None },
            bar_strip: if chop { bar_strip } else { None },
            at_once,
            // The processor draws a picture over the stream with an interface alone, if an empty one.
            sheet: (self.unfinished.is_some() && !self.renderer.is_gpu)
                .then(|| Arc::new(CpuSurface::new(0, 0))),
            pointer: self.unfinished.clone(),
            ..Scene::default()
        };
        let Renderer { canvas, is_gpu, .. } = &mut self.renderer;
        // As does the graphics card.
        let lacks = *is_gpu && self.unfinished.is_some() && !canvas.has_interface();
        canvas.hand(scene, lacks.then(UiFrame::new));
    }
}
