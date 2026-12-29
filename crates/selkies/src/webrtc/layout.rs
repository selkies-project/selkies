/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Resizing and the extended desktop: a lone primary resizes the real display, and a secondary's
//! arrival turns every resolution into a layout pass.
//!
//! X11 captures of a pinned region move to their new rectangle before the root shrinks under them
//! and after it grows (`retarget_ahead_of_root`): a grab past the root's edge fails, and NvFBC cannot
//! rebuild a session whose box the root no longer holds. On Wayland the layout is compositor outputs
//! instead, whose start sizes the screen, so the screen is grown ahead of the capture restart and
//! fitted to what the compositor realized after it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use log::{debug, error, info, warn};
use selkies_rtc::signaling::ClientType;

use crate::display::geometry::{
    align_dims_16, clamp_primary_feedback, extended_layout, parse_resize_dims,
};
use crate::display::{Layout, Layouts, wayland_output_id};
use crate::settings::settings;
use crate::webrtc::pipeline::{MediaPipeline, PipelineHost};
use crate::webrtc::service::WebRtcService;
use crate::ws::host::DroppedDisplay;

/// A display's pinned capture and the rectangle it moves to.
type CaptureMove = (String, Arc<dyn MediaPipeline>, (i32, i32, i32, i32));

impl WebRtcService {
    /// Route a client resolution to its display: the primary resizes the real display directly
    /// while it is alone; once a secondary is connected, or for any secondary, the resolution feeds
    /// the extended-desktop layout instead. The layout path honors an admin's manual-resolution
    /// lock the way the single-display path does: a second screen cannot be the way a client
    /// escapes it.
    pub async fn on_resize_handler(&self, res: &str, display: &str) {
        debug!(target: "webrtc", "Resize message for display '{display}': {res}");
        if display == "primary" && !self.policy.lock().enable_resize {
            warn!(target: "webrtc", "remote resizing disabled, skipping resize to {res}");
            return;
        }
        let has_secondaries = self.st.lock().displays.keys().any(|d| d != "primary");
        if display != "primary" || has_secondaries {
            let (w, h) = match self.server_locked_dims() {
                Some(dims) => {
                    warn!(target: "webrtc", "Client attempted to resize to {res} but server is in manual resolution mode. Using the configured {}x{} instead.", dims.0, dims.1);
                    dims
                }
                None => {
                    let Some((mut w, mut h)) = parse_resize_dims(res) else {
                        error!(target: "webrtc", "Invalid resize request: {res}");
                        return;
                    };
                    let aligned = self
                        .st
                        .lock()
                        .displays
                        .get(display)
                        .is_some_and(|d| d.force_aligned_resolution);
                    if aligned {
                        (w, h) = align_dims_16(w, h);
                    }
                    (w, h)
                }
            };
            {
                let mut st = self.st.lock();
                if display == "primary" {
                    st.primary_dims = Some((w, h));
                } else {
                    let Some(entry) = st.displays.get_mut(display) else {
                        warn!(target: "webrtc", "Resize for unknown display '{display}' ignored.");
                        return;
                    };
                    entry.width = w;
                    entry.height = h;
                }
            }
            self.reconfigure_displays().await;
            if display == "primary" {
                self.primary_sized.send_replace(true);
            }
            return;
        }
        {
            // In the layout's turn: the pass a leaving secondary runs sizes the display to what
            // it read when it began.
            let _guard = self.display_lock.lock().await;
            self.arrange_host().await;
            {
                let mut st = self.st.lock();
                // A page that was still signing in: the host was put back and stays so.
                if st.shutdown {
                    return;
                }
                st.primary_dims = None;
            }
            self.resize_primary_display(res).await;
        }
        self.primary_sized.send_replace(true);
    }

    /// The geometry an admin's manual-resolution lock pins the desktop to, derived on every read
    /// from the server settings, so the lock cannot drift with client state.
    pub(crate) fn server_locked_dims(&self) -> Option<(i32, i32)> {
        if !self.policy.lock().manual_resolution {
            return None;
        }
        let (width, height) = {
            let s = settings();
            (s.manual_width(), s.manual_height())
        };
        if let Some(dims) = self.st.lock().manual_dims {
            return Some(dims);
        }
        let width = if width <= 0 { 1024 } else { width } as i32;
        let height = if height <= 0 { 768 } else { height } as i32;
        Some((width & !1, height & !1))
    }

    /// Resize the primary-only display to a client's request, keep the capture in sync with what
    /// was realized, and tell the client the realized size when it differs. Only an admin's lock
    /// blocks it. Idempotent: clients re-assert their resolution on reconnects, and re-applying the
    /// current size would churn RandR or restart the capture for nothing; the last request counts
    /// as applied too, or a request the realized size differs from would read as pending forever.
    pub(crate) async fn resize_primary_display(&self, res: &str) {
        if self.server_locked_dims().is_some() {
            warn!(target: "webrtc", "Client attempted to resize to {res} but server is in manual resolution mode. Request ignored.");
            return;
        }
        let Some(pipeline) = self.pipeline("primary") else {
            return;
        };
        let Some((mut target_w, mut target_h)) = parse_resize_dims(res) else {
            error!(target: "webrtc", "Invalid resize request: {res}. Ignoring");
            self.st.lock().last_resize_success = false;
            return;
        };
        if self
            .st
            .lock()
            .displays
            .get("primary")
            .is_some_and(|d| d.force_aligned_resolution)
        {
            (target_w, target_h) = align_dims_16(target_w, target_h);
        }
        let (width, height, region) = pipeline.geometry();
        {
            let st = self.st.lock();
            if st.last_resize_success
                && ((width, height) == (target_w, target_h)
                    || st.last_resize_request == Some((target_w, target_h)))
            {
                debug!(target: "webrtc", "Redundant resize request for primary to {target_w}x{target_h}. No action.");
                return;
            }
        }
        info!(target: "webrtc", "Resize requested for display 'primary' with resolution: {target_w}x{target_h}");
        if self.wayland() {
            pipeline.set_geometry(target_w, target_h, region);
            if pipeline.is_screen_capturing() {
                self.size_wayland_screen(target_w, target_h, true).await;
                pipeline.restart_screen().await;
                self.settle_wayland_primary().await;
            }
            let mut st = self.st.lock();
            st.last_resize_success = true;
            st.last_resize_request = Some((target_w, target_h));
            drop(st);
            let (w, h, _) = pipeline.geometry();
            info!(target: "webrtc", "Wayland capture resized to {w}x{h} (requested {target_w}x{target_h})");
            return;
        }
        let mut rects = HashMap::new();
        rects.insert("primary".to_string(), (0, 0, target_w, target_h));
        self.retarget_ahead_of_root(&rects, target_w, target_h)
            .await;
        let realized = self
            .deps
            .display
            .resize_display(&format!("{target_w}x{target_h}"), pipeline.framerate())
            .await;
        match realized {
            Some((realized_w, realized_h)) => {
                let (stream_w, stream_h) = self
                    .apply_realized_primary(&pipeline, target_w, target_h, realized_w, realized_h)
                    .await;
                self.engine
                    .send_remote_resolution(&format!("{stream_w}x{stream_h}"), "primary");
            }
            None => {
                error!(target: "webrtc", "resize_display('{target_w}x{target_h}') reported failure");
                self.st.lock().last_resize_success = false;
            }
        }
        pipeline.revive_screen().await;
    }

    /// Point the primary's X11 capture at what `resize_display` realized for `(target_w, target_h)`:
    /// a mode rounded past the request (RandR's 8-pixel cells) streams the requested size from its
    /// origin so the page draws it 1:1, while an exact or clamped mode follows the root.
    async fn apply_realized_primary(
        &self,
        pipeline: &Arc<dyn MediaPipeline>,
        target_w: i32,
        target_h: i32,
        realized_w: i32,
        realized_h: i32,
    ) -> (i32, i32) {
        if (realized_w, realized_h) != (target_w, target_h) {
            info!(target: "webrtc", "resize_display realized {realized_w}x{realized_h} for request {target_w}x{target_h}");
        }
        // A monitor is captured whole, whatever size it took, and so is another machine's screen,
        // whose capture follows it.
        let agent_screen_on = self.agent_screen_rect().is_some();
        let (stream_w, stream_h) = if self.deps.display.host_monitors() {
            let (width, height, _) = pipeline.geometry();
            pipeline.set_geometry(realized_w, realized_h, None);
            // One that keeps its size keeps its capture.
            if (width, height) != (realized_w, realized_h) {
                pipeline.restart_screen().await;
            }
            (realized_w, realized_h)
        } else if agent_screen_on {
            // Never follow the full X11 root when `--agent-screen` is active, or primary would
            // stream `screen_2` and the diagonal dead zone as well.
            let (crop_w, crop_h) = if realized_w >= target_w && realized_h >= target_h {
                (target_w, target_h)
            } else {
                (realized_w.min(target_w), realized_h.min(target_h))
            };
            pipeline.update_capture_region(0, 0, crop_w, crop_h).await;
            (crop_w, crop_h)
        } else if !self.deps.display.remote()
            && (realized_w, realized_h) != (target_w, target_h)
            && realized_w >= target_w
            && realized_h >= target_h
        {
            pipeline
                .update_capture_region(0, 0, target_w, target_h)
                .await;
            (target_w, target_h)
        } else {
            pipeline.follow_root().await;
            (realized_w, realized_h)
        };
        let (_, _, region) = pipeline.geometry();
        pipeline.set_geometry(stream_w, stream_h, region);
        let mut st = self.st.lock();
        st.last_resize_success = true;
        st.last_resize_request = Some((target_w, target_h));
        if let Some(d) = st.displays.get_mut("primary") {
            d.width = stream_w;
            d.height = stream_h;
        }
        (stream_w, stream_h)
    }

    /// Grow first, shrink after: before the X11 root changes to `root_w`x`root_h`, move each live
    /// capture of a pinned region the new root would not hold to its new rectangle in `rects`,
    /// growing the root first where that rectangle lies past the current one. A capture that follows
    /// the root is left to follow it.
    pub(crate) async fn retarget_ahead_of_root(
        &self,
        rects: &HashMap<String, (i32, i32, i32, i32)>,
        root_w: i32,
        root_h: i32,
    ) {
        let mut moves: Vec<CaptureMove> = Vec::new();
        let mut order: Vec<&String> = rects.keys().collect();
        order.sort_by_key(|d| (*d != "primary", (*d).clone()));
        for did in order {
            let Some(pipeline) = self.pipeline(did) else {
                continue;
            };
            let (w, h, region) = pipeline.geometry();
            let Some((x, y)) = region.filter(|_| pipeline.is_screen_capturing()) else {
                continue;
            };
            if x + w > root_w || y + h > root_h {
                moves.push((did.clone(), pipeline, rects[did]));
            }
        }
        if moves.is_empty() {
            return;
        }
        let Some((cur_w, cur_h)) = self.deps.display.root_size().await else {
            return;
        };
        let need_w = moves
            .iter()
            .map(|(_, _, r)| r.0 + r.2)
            .fold(cur_w, i32::max);
        let need_h = moves
            .iter()
            .map(|(_, _, r)| r.1 + r.3)
            .fold(cur_h, i32::max);
        let (need_w, need_h) = if (need_w, need_h) != (cur_w, cur_h)
            && !self.deps.display.grow_framebuffer(need_w, need_h).await
        {
            (cur_w, cur_h)
        } else {
            (need_w, need_h)
        };
        for (did, pipeline, (x, y, w, h)) in moves {
            let (w, h) = (w.min(need_w - x), h.min(need_h - y));
            if w > 0 && h > 0 {
                debug!(target: "webrtc", "Capture '{did}' moves to {w}x{h}+{x}+{y} ahead of the root's change");
                pipeline.update_capture_region(x, y, w, h).await;
            }
        }
    }

    /// Refuse a secondary display the display server cannot realize: unregister it, stop its
    /// pipeline, and close its controllers with a fatal verdict (4000), so the client does not
    /// re-register in a loop; its viewers go on to the primary. Caller holds `display_lock`.
    pub(crate) async fn drop_secondary(&self, display: &str, reason: &str) {
        let pipeline = self.unregister_secondary(display);
        if let Some(primary) = self.st.lock().layouts.get_mut("primary") {
            primary.x = 0;
            primary.y = 0;
        }
        if let Some(pipeline) = pipeline {
            pipeline.stop().await;
        }
        if self.wayland() {
            self.deps.display.wayland_destroy_output(display).await;
            let attached: Vec<String> = self
                .st
                .lock()
                .displays
                .keys()
                .filter(|d| *d != "primary")
                .cloned()
                .collect();
            self.deps.display.retire_session_screens(&attached).await;
        }
        let doomed: Vec<String> = self
            .engine
            .peers
            .lock()
            .iter()
            .filter(|(_, p)| p.display_id == display && p.client_type == ClientType::Controller)
            .map(|(id, _)| id.clone())
            .collect();
        for peer in &doomed {
            self.close_peer_signaling(peer, 4000, reason);
        }
        self.engine.close_display_peers(display);
        error!(target: "webrtc", "Secondary display '{display}' dropped: {reason}");
    }

    /// Lay the extended desktop out for the connected displays and point each display's capture at
    /// its region.
    ///
    /// With no laid-out secondary the plain full-screen capture is restored. Otherwise the primary
    /// size comes from its last layout-path request, else its pipeline dimensions or the live
    /// root, passes the auto-resize feedback clamp, and the whole layout is realized. A display the
    /// server cannot realize is dropped, since an input channel left connected would keep feeding a
    /// display with no laid-out region, and those left are laid out again without it. A new
    /// secondary's pipeline is built from its own settings, and a bring-up failure drops it so the
    /// next pass retries.
    pub fn reconfigure_displays(&self) -> futures::future::BoxFuture<'_, ()> {
        Box::pin(async move {
            {
                let _guard = self.display_lock.lock().await;
                self.reconfigure_locked().await;
            }
            self.broadcast_display_config();
        })
    }

    async fn reconfigure_locked(&self) {
        if self.deps.display.host_monitors() {
            // The pass the last page leaves behind arranges and sizes nothing for nobody.
            if !self.engine.has_peers() {
                return;
            }
            self.arrange_host().await;
        }
        let wayland = self.wayland();
        let Some(primary_pipeline) = self.pipeline("primary") else {
            return;
        };
        let mut secondaries = self.sized_secondaries();
        if secondaries.is_empty() {
            self.reconfigure_alone(&primary_pipeline, wayland).await;
            return;
        }
        // Each round but the last drops a display, so the rounds end.
        while !secondaries.is_empty()
            && !self
                .extend_desktop(&secondaries, &primary_pipeline, wayland)
                .await
        {
            secondaries = self.sized_secondaries();
        }
    }

    /// The secondaries whose page has said its size, with that size and their side of the
    /// primary, by number: the order they are placed in.
    fn sized_secondaries(&self) -> Vec<(String, (i32, i32), String)> {
        let mirrors = self.deps.display.host_monitors();
        let st = self.st.lock();
        let mut sized: Vec<_> = st
            .displays
            .iter()
            .filter(|(d, e)| *d != "primary" && e.width > 0 && e.height > 0)
            .map(|(d, e)| {
                let side = match e.position.as_str() {
                    "duplicate" if !mirrors => "right",
                    side => side,
                };
                (d.clone(), (e.width, e.height), side.to_string())
            })
            .collect();
        sized.sort_by_key(|(d, _, _)| (wayland_output_id(Some(d)), d.clone()));
        sized
    }

    /// Realize the layout of the primary and `secondaries`, and bring each one's capture to its
    /// region. False where a display was dropped, which leaves the others to be laid out anew.
    async fn extend_desktop(
        &self,
        secondaries: &[(String, (i32, i32), String)],
        primary_pipeline: &Arc<dyn MediaPipeline>,
        wayland: bool,
    ) -> bool {
        let count = self.st.lock().displays.len();
        self.deps.display.ensure_window_manager(count).await;
        let realized = if wayland {
            primary_pipeline
                .realized_geometry(wayland_output_id(Some("primary")))
                .await
                .map(|(w, h, _)| (w, h))
        } else {
            None
        };
        let dims = self.st.lock().primary_dims;
        let dims = match dims {
            Some(dims) => dims,
            None => {
                let (mut w, mut h, _) = primary_pipeline.geometry();
                // Past the size asked for, what stands is the screen its capture has yet to take.
                if let Some(realized) = realized.filter(|r| r.0 <= w && r.1 <= h || w <= 0) {
                    (w, h) = realized;
                }
                if w <= 0 || h <= 0 {
                    if wayland {
                        error!(target: "webrtc", "Cannot determine primary display size; aborting layout.");
                        return true;
                    }
                    match self.deps.display.root_size().await {
                        Some(root) => {
                            let agent = self.agent_screen_rect();
                            (w, h) = if agent.is_some() {
                                crate::display::primary_crtc_size()
                                    .await
                                    .unwrap_or_else(|| {
                                        crate::display::crop_root_for_agent_screen(root, agent)
                                    })
                            } else {
                                root
                            };
                        }
                        None => {
                            error!(target: "webrtc", "Cannot determine primary display size; aborting layout.");
                            return true;
                        }
                    }
                }
                (w, h)
            }
        };
        let dims = {
            let st = self.st.lock();
            let previous = Some(&st.layouts).filter(|l| !l.is_empty());
            let sides = secondaries.iter().map(|(_, _, side)| side.as_str());
            clamp_primary_feedback(dims, previous, sides)
        };
        self.st.lock().primary_dims = Some(dims);
        // A Wayland primary takes its size, and its screen gives up the room past it, only once its
        // capture runs. Until then the secondary is laid out beside the screen as it stands, not
        // refused for overlapping it; `start_primary_media` lays it out again.
        let (geom_w, geom_h, region) = primary_pipeline.geometry();
        let capturing = primary_pipeline.is_screen_capturing();
        let narrows = capturing && (geom_w > dims.0 || geom_h > dims.1);
        let standing = realized.filter(|r| !narrows && (r.0 > dims.0 || r.1 > dims.1));
        if standing.is_some() && !capturing {
            primary_pipeline.set_geometry(dims.0, dims.1, region);
        }
        let (mut layouts, total_w, total_h) =
            extended_layout(standing.unwrap_or(dims), secondaries);
        if wayland {
            // The compositor refuses an output that overlaps the primary's screen, and the screen
            // gives room up only once the primary's capture carries the smaller rectangle: a
            // primary that narrows or shortens where it stands takes its rectangle, and has its
            // screen fitted, before the secondary is placed in the room it frees. A screen the
            // rectangle outgrows in the other dimension is grown ahead of the capture, which it
            // must hold. A primary that starts fits its screen once its sound runs too, seconds
            // later where the sound server is slow: its screen is fitted here where its capture
            // carries the rectangle already.
            let previous = self.st.lock().layouts.get("primary").copied();
            if let Some(p) = layouts.get("primary").copied() {
                let (w, h, _) = primary_pipeline.geometry();
                let origin = previous.map_or((0, 0), |l| (l.x, l.y));
                if origin == (p.x, p.y) && (p.w < w || p.h < h) {
                    if p.w > w || p.h > h {
                        self.size_wayland_screen(p.w, p.h, true).await;
                    }
                    primary_pipeline
                        .update_capture_region(p.x, p.y, p.w, p.h)
                        .await;
                    self.settle_wayland_primary().await;
                } else if standing.is_none() && realized == Some((p.w, p.h)) {
                    self.size_wayland_screen(p.w, p.h, false).await;
                }
            }
            let refused = self.apply_wayland_extension(&mut layouts).await;
            if !refused.is_empty() {
                for display in refused {
                    self.drop_secondary(&display.display_id, &display.reason)
                        .await;
                }
                return false;
            }
        } else {
            let requested: HashMap<String, (i32, i32)> = layouts
                .iter()
                .map(|(d, l)| (d.clone(), (l.w, l.h)))
                .collect();
            let rects: HashMap<String, (i32, i32, i32, i32)> = layouts
                .iter()
                .map(|(d, l)| (d.clone(), (l.x, l.y, l.w, l.h)))
                .collect();
            self.retarget_ahead_of_root(&rects, total_w, total_h).await;
            let fps = WebRtcService::fastest_framerate(&self.st.lock(), layouts.keys())
                .max(primary_pipeline.framerate());
            let realized = self
                .deps
                .display
                .apply_extended_layout(&mut layouts, total_w, total_h, fps)
                .await;
            let mut ids = secondaries.iter().map(|(did, _, _)| did);
            let mut refused: Vec<&String> = ids
                .clone()
                .filter(|did| !layouts.contains_key(*did))
                .collect();
            if !realized && refused.is_empty() {
                // Nothing says which one is too many: the last placed.
                refused.extend(ids.next_back());
            }
            if !refused.is_empty() {
                let reason = if self.deps.display.host_monitors() {
                    crate::display::NO_MONITOR
                } else {
                    "The X server cannot extend the desktop to fit this display."
                };
                for did in refused {
                    self.drop_secondary(did, reason).await;
                }
                return false;
            }
            // Only what the root cut down: a rectangle the layout itself derived must not feed the
            // next pass as its own input.
            let mut st = self.st.lock();
            for (fitted_id, fitted) in &layouts {
                if requested.get(fitted_id) == Some(&(fitted.w, fitted.h)) {
                    continue;
                }
                if fitted_id == "primary" {
                    st.primary_dims = Some((fitted.w, fitted.h));
                } else if let Some(client) = st.displays.get_mut(fitted_id) {
                    client.width = fitted.w;
                    client.height = fitted.h;
                }
            }
        }
        self.st.lock().layouts = layouts.clone();
        let Some(p) = layouts.get("primary").copied() else {
            return true;
        };
        if wayland {
            let (w, h, _) = primary_pipeline.geometry();
            if (w, h) != (p.w, p.h) && standing.is_none() {
                primary_pipeline
                    .update_capture_region(p.x, p.y, p.w, p.h)
                    .await;
                self.push_wayland_realized_geometry("primary", primary_pipeline)
                    .await;
            }
        } else {
            primary_pipeline
                .update_capture_region(p.x, p.y, p.w, p.h)
                .await;
            primary_pipeline.revive_screen().await;
        }
        let mut all_up = true;
        for (did, _, _) in secondaries {
            if let Some(s) = layouts.get(did).copied() {
                all_up &= self.bring_up_secondary(did, s, wayland).await;
            }
        }
        if !wayland {
            self.push_layout_geometry(&layouts);
        } else {
            self.deps.display.schedule_session_screen_layout(&layouts);
        }
        all_up
    }

    /// No secondary is laid out: restore the plain full-screen capture.
    async fn reconfigure_alone(&self, pipeline: &Arc<dyn MediaPipeline>, wayland: bool) {
        let had_layout = !self.st.lock().layouts.is_empty();
        if !had_layout {
            let dims = self.st.lock().primary_dims;
            if let Some((w, h)) = dims {
                self.resize_primary_display(&format!("{w}x{h}")).await;
            }
            return;
        }
        let (p_w, p_h) = {
            let mut st = self.st.lock();
            st.layouts.clear();
            let dims = st.primary_dims.take();
            let (w, h, _) = pipeline.geometry();
            dims.unwrap_or((w, h))
        };
        if wayland {
            let mut empty = Layouts::new();
            let scale = pipeline.scale();
            self.deps
                .display
                .wayland_layout_before_start(&mut empty, &HashSet::new(), scale)
                .await;
            let (w, h, _) = pipeline.geometry();
            pipeline.set_geometry(p_w, p_h, None);
            if (w, h) != (p_w, p_h) && pipeline.is_running() {
                pipeline.restart_screen().await;
            }
            self.size_wayland_screen(p_w, p_h, false).await;
            return;
        }
        let mut rects = HashMap::new();
        rects.insert("primary".to_string(), (0, 0, p_w, p_h));
        self.retarget_ahead_of_root(&rects, p_w, p_h).await;
        // Before the shrink, so no monitor lingers outside the framebuffer.
        self.deps.display.retire_displays().await;
        let realized = self
            .deps
            .display
            .resize_display(&format!("{p_w}x{p_h}"), pipeline.framerate())
            .await;
        let (stream_w, stream_h) = match realized {
            Some((realized_w, realized_h)) => {
                self.apply_realized_primary(pipeline, p_w, p_h, realized_w, realized_h)
                    .await
            }
            None => {
                error!(target: "webrtc", "resize_display('{p_w}x{p_h}') reported failure");
                self.st.lock().last_resize_success = false;
                if let Some(agent) = self.agent_screen_rect() {
                    let gap = crate::display::AGENT_SCREEN_DEAD_ZONE;
                    let (safe_w, safe_h) = if let Some((cw, ch)) =
                        crate::display::primary_crtc_size()
                            .await
                            .filter(|&(w, h)| w > 0 && h > 0)
                    {
                        (cw, ch)
                    } else if agent.0 > gap || agent.1 > gap {
                        let safe_w = if agent.0 > gap {
                            p_w.min(agent.0 - gap)
                        } else {
                            p_w
                        };
                        let safe_h = if agent.1 > gap {
                            p_h.min(agent.1 - gap)
                        } else {
                            p_h
                        };
                        (safe_w, safe_h)
                    } else {
                        let (prev_w, prev_h, _) = pipeline.geometry();
                        (prev_w.max(1), prev_h.max(1))
                    };
                    pipeline.update_capture_region(0, 0, safe_w, safe_h).await;
                    pipeline.set_geometry(safe_w, safe_h, Some((0, 0)));
                    (safe_w, safe_h)
                } else {
                    pipeline.follow_root().await;
                    pipeline.set_geometry(p_w, p_h, None);
                    if pipeline.is_running() {
                        pipeline.restart_screen().await;
                    }
                    (p_w, p_h)
                }
            }
        };
        pipeline.revive_screen().await;
        let mut layouts = Layouts::new();
        layouts.insert("primary".to_string(), Layout::new(0, 0, stream_w, stream_h));
        self.push_layout_geometry(&layouts);
    }

    /// Wayland: realize the extension as compositor outputs; the displays refused one, and why.
    async fn apply_wayland_extension(&self, layouts: &mut Layouts) -> Vec<DroppedDisplay> {
        let keep: HashSet<String> = {
            let st = self.st.lock();
            st.pipelines
                .iter()
                .filter(|(_, p)| p.is_screen_capturing())
                .map(|(d, _)| d.clone())
                .collect()
        };
        let scale = self.pipeline("primary").map_or(1.0, |p| p.scale());
        let before = self
            .deps
            .display
            .wayland_layout_before_start(layouts, &keep, scale)
            .await;
        if !before.dropped.is_empty() {
            return before.dropped;
        }
        let dpis: HashMap<String, String> = {
            let st = self.st.lock();
            st.display_dpis
                .iter()
                .map(|(d, dpi)| (d.clone(), dpi.to_string()))
                .collect()
        };
        let after = self
            .deps
            .display
            .wayland_layout_after_primary(layouts, &dpis)
            .await;
        after.dropped
    }

    /// Start a secondary's pipeline, or point its running one at its rectangle. False where the
    /// display was dropped, since its capture did not start.
    async fn bring_up_secondary(&self, did: &str, s: Layout, wayland: bool) -> bool {
        let existing = self.pipeline(did);
        let Some(pipeline) = existing else {
            let (config, dpi) = {
                let st = self.st.lock();
                (
                    Self::pipeline_config(&st, did, s.w, s.h, Some((s.x, s.y))),
                    st.display_dpis.get(did).copied(),
                )
            };
            let host: Weak<dyn PipelineHost> = self.me.clone();
            let pipeline = self.deps.pipelines.pipeline(config, None, host);
            // The scale ladder runs for this display's own screen rather than copying whatever the
            // primary was left with.
            let scale = if wayland {
                let dpi = dpi.map_or_else(|| "96".to_string(), |d| d.to_string());
                self.deps
                    .display
                    .realize_wayland_dpi(&dpi, did, Some((s.w, s.h)))
                    .await
            } else {
                self.pipeline("primary").map_or(1.0, |p| p.scale())
            };
            pipeline.set_scale(scale);
            self.st
                .lock()
                .pipelines
                .insert(did.to_string(), pipeline.clone());
            if let Err(e) = pipeline.start(true, false).await {
                error!(target: "webrtc", "Secondary display '{did}' pipeline failed to start ({e}); will retry on next reconfigure.");
                self.st.lock().pipelines.remove(did);
                if wayland {
                    self.drop_secondary(
                        did,
                        "The compositor could not start a capture for this display.",
                    )
                    .await;
                }
                return !wayland;
            }
            if wayland {
                if !self.wayland_capture_live(did, &pipeline).await {
                    let last = self.wayland_capture_last_error(did, &pipeline).await;
                    self.drop_secondary(
                        did,
                        &last.unwrap_or_else(|| {
                            "The compositor could not start a capture for this display (encoder session or GPU resources exhausted).".to_string()
                        }),
                    )
                    .await;
                    return false;
                }
                self.push_wayland_realized_geometry(did, &pipeline).await;
            }
            info!(target: "webrtc", "Secondary display '{did}' pipeline started at {{'x': {}, 'y': {}, 'w': {}, 'h': {}}}", s.x, s.y, s.w, s.h);
            return true;
        };
        let (w, h, region) = pipeline.geometry();
        // A Wayland restart is a full capture reconfigure: skip it when the size is unchanged and
        // the capture is verifiably live, since a live one went along where its output moved.
        let unchanged =
            wayland && (w, h) == (s.w, s.h) && self.wayland_capture_live(did, &pipeline).await;
        if unchanged && region != Some((s.x, s.y)) {
            pipeline.set_geometry(s.w, s.h, Some((s.x, s.y)));
        }
        if !unchanged {
            pipeline.update_capture_region(s.x, s.y, s.w, s.h).await;
            if wayland {
                self.push_wayland_realized_geometry(did, &pipeline).await;
            }
        }
        pipeline.revive_screen().await;
        true
    }

    /// Tell each laid-out display's pages the size the X11 layout pass gave it: the root may not fit
    /// the request, and a page whose display the server cut down would otherwise re-assert its
    /// requested size forever.
    fn push_layout_geometry(&self, layouts: &Layouts) {
        for (did, rect) in layouts {
            if rect.w > 0 && rect.h > 0 {
                self.engine
                    .send_remote_resolution(&format!("{}x{}", rect.w, rect.h), did);
            }
        }
    }

    /// Record where a display's page draws its stream on the user's desktop, rebroadcast with the
    /// layout, since a page maps a drag that crossed onto a neighbor through the neighbor's box.
    /// Ignored for an unknown display or an impossible box; one box a page publishes is one broadcast
    /// to every client, so a page alternating two is held to one every 0.2 s.
    pub fn set_client_stream_box(
        &self,
        display: &str,
        origin_x: f64,
        origin_y: f64,
        scale_x: f64,
        scale_y: f64,
    ) {
        if !(0.05..=100.0).contains(&scale_x)
            || !(0.05..=100.0).contains(&scale_y)
            || !(-100_000.0..=100_000.0).contains(&origin_x)
            || !(-100_000.0..=100_000.0).contains(&origin_y)
        {
            return;
        }
        let now = selkies_rtc::rtp::clock::monotonic();
        {
            let mut st = self.st.lock();
            if !st.layouts.contains_key(display) {
                return;
            }
            let Some(entry) = st.displays.get_mut(display) else {
                return;
            };
            let stream_box = (origin_x, origin_y, scale_x, scale_y);
            if entry.client_stream_box == Some(stream_box)
                || (entry.client_stream_box.is_some() && now - entry.client_stream_box_at < 0.2)
            {
                return;
            }
            entry.client_stream_box = Some(stream_box);
            entry.client_stream_box_at = now;
        }
        self.broadcast_display_config();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::settings_mut;
    use crate::stats::StreamWatch;
    use crate::webrtc::host::{DisplayPlane, PipelineFactory, WebRtcDeps};
    use crate::webrtc::pipeline::{PipelineAudio, PipelineConfig};
    use crate::ws::host::LayoutOutcome;
    use crate::ws::testkit::{
        FakeClipboard, FakeStats, FakeSupervisor, FakeTokens, FakeWebcam, settings_installed,
    };
    use parking_lot::Mutex;
    use selkies_rtc::ice::IceTopology;
    use std::sync::atomic::{AtomicBool, Ordering};

    type PipelineGeom = (i32, i32, Option<(i32, i32)>);

    struct CroppingPipeline {
        calls: Arc<Mutex<Vec<String>>>,
        geom: Mutex<PipelineGeom>,
        running: AtomicBool,
    }

    #[async_trait::async_trait]
    impl MediaPipeline for CroppingPipeline {
        async fn start(&self, _video: bool, _audio: bool) -> Result<(), String> {
            self.running.store(true, Ordering::Relaxed);
            Ok(())
        }
        async fn stop(&self) {
            self.running.store(false, Ordering::Relaxed);
        }
        fn is_running(&self) -> bool {
            self.running.load(Ordering::Relaxed)
        }
        fn is_screen_capturing(&self) -> bool {
            self.running.load(Ordering::Relaxed)
        }
        async fn pause_screen(&self) -> bool {
            false
        }
        async fn resume_screen(&self) -> bool {
            false
        }
        async fn pause_audio(&self) -> bool {
            false
        }
        async fn resume_audio(&self) -> bool {
            false
        }
        async fn revive_screen(&self) -> bool {
            false
        }
        async fn restart_screen(&self) {}
        async fn update_capture_region(&self, x: i32, y: i32, w: i32, h: i32) {
            self.calls.lock().push(format!("region {x} {y} {w} {h}"));
            *self.geom.lock() = (w, h, Some((x, y)));
        }
        async fn follow_root(&self) {
            self.calls.lock().push("follow_root".into());
            let mut g = self.geom.lock();
            g.2 = None;
        }
        fn geometry(&self) -> (i32, i32, Option<(i32, i32)>) {
            *self.geom.lock()
        }
        fn set_geometry(&self, w: i32, h: i32, region: Option<(i32, i32)>) {
            *self.geom.lock() = (w, h, region);
        }
        fn framerate(&self) -> f64 {
            60.0
        }
        fn shed_framerate(&self, _fps: Option<f64>) {}
        fn video_bitrate(&self) -> f64 {
            8000.0
        }
        fn rc_mode(&self) -> String {
            "cbr".into()
        }
        async fn apply_setting(&self, _key: &str, _value: &serde_json::Value) {}
        async fn set_video_bitrate(&self, _kbps: f64) {}
        fn set_audio_bitrate(&self, _bps: i32) {}
        async fn set_pointer_visible(&self, _visible: bool) {}
        async fn set_stereo_companion(&self, _wanted: bool) {}
        fn request_idr(&self) {}
        fn request_still(&self) {}
        fn idr_pending(&self) -> bool {
            false
        }
        fn invalidate_reference(&self, _frame_id: u16, _withheld: bool) {}
        fn acknowledge_reference(&self, _frame_id: u16, _held: bool) {}
        fn set_link_rate(&self, _kbps: i64) {}
        fn set_scale(&self, _scale: f64) {}
        fn scale(&self) -> f64 {
            1.0
        }
        fn refresh_tunables(&self) {}
        fn stream_watch(&self) -> Option<Arc<StreamWatch>> {
            None
        }
        async fn realized_geometry(&self, _output: u32) -> Option<(i32, i32, f64)> {
            let (w, h, _) = *self.geom.lock();
            Some((w, h, 1.0))
        }
        async fn capture_state(&self, _output: u32) -> (String, Option<String>) {
            ("capturing".into(), None)
        }
    }

    struct CroppingFactory {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl PipelineFactory for CroppingFactory {
        fn pipeline(
            &self,
            config: PipelineConfig,
            _audio: Option<Arc<dyn PipelineAudio>>,
            _host: Weak<dyn PipelineHost>,
        ) -> Arc<dyn MediaPipeline> {
            Arc::new(CroppingPipeline {
                calls: self.calls.clone(),
                geom: Mutex::new((config.width, config.height, config.capture_region)),
                running: AtomicBool::new(true),
            })
        }
    }

    struct AgentRootPlane {
        fail_resize: AtomicBool,
    }

    #[async_trait::async_trait]
    impl DisplayPlane for AgentRootPlane {
        async fn ensure_window_manager(&self, _display_count: usize) {}
        async fn retire_displays(&self) {}
        async fn root_size(&self) -> Option<(i32, i32)> {
            Some((6928, 2492))
        }
        async fn grow_framebuffer(&self, _w: i32, _h: i32) -> bool {
            true
        }
        async fn resize_display(&self, res: &str, _fps: f64) -> Option<(i32, i32)> {
            if self.fail_resize.load(Ordering::Relaxed) {
                return None;
            }
            parse_resize_dims(res)
        }
        async fn apply_extended_layout(
            &self,
            _layouts: &mut Layouts,
            _w: i32,
            _h: i32,
            _fps: f64,
        ) -> bool {
            true
        }
        async fn refresh_output_mode(&self, _fps: f64) {}
        async fn set_dpi(&self, _dpi: i32) -> bool {
            true
        }
        async fn set_cursor_size(&self, _size: i32) -> bool {
            true
        }
        fn applied_dpi(&self) -> Option<i32> {
            Some(96)
        }
        async fn wayland_layout_before_start(
            &self,
            _l: &mut Layouts,
            _k: &HashSet<String>,
            _s: f64,
        ) -> LayoutOutcome {
            LayoutOutcome::default()
        }
        async fn wayland_layout_after_primary(
            &self,
            _l: &mut Layouts,
            _d: &HashMap<String, String>,
        ) -> LayoutOutcome {
            LayoutOutcome::default()
        }
        async fn wayland_size_screen(&self, _w: i32, _h: i32, _s: f64, _grow_only: bool) {}
        async fn wayland_destroy_output(&self, _d: &str) {}
        async fn retire_session_screens(&self, _s: &[String]) {}
        async fn wayland_set_cursor_size(&self, _size: i32) -> bool {
            true
        }
        async fn realize_wayland_dpi(
            &self,
            _dpi: &str,
            _d: &str,
            _size: Option<(i32, i32)>,
        ) -> f64 {
            1.0
        }
        async fn host_output_capacity(&self) -> Option<i64> {
            None
        }
        fn session_screen_capability(&self) -> (bool, String) {
            (true, String::new())
        }
        async fn probe_session_screen_capability(&self) -> (bool, String) {
            (true, String::new())
        }
        fn schedule_session_screen_layout(&self, _layouts: &Layouts) {}
    }

    #[tokio::test]
    async fn agent_screen_crops_primary_capture_instead_of_following_root() {
        if crate::http::testing::rerun_alone(
            "webrtc::layout::tests::agent_screen_crops_primary_capture_instead_of_following_root",
        ) {
            return;
        }
        settings_installed();
        settings_mut().set_str("agent_screen", "1920x1080".into());
        crate::display::set_agent_screen_rect(Some((7688, 0, 1920, 1080)));

        let calls = Arc::new(Mutex::new(Vec::new()));
        let plane = Arc::new(AgentRootPlane {
            fail_resize: AtomicBool::new(false),
        });
        let service = WebRtcService::new(
            WebRtcDeps {
                tokens: Arc::new(FakeTokens::default()),
                clipboard: Arc::new(FakeClipboard),
                display: plane.clone(),
                pipelines: Arc::new(CroppingFactory {
                    calls: calls.clone(),
                }),
                audio: None,
                webcam: Arc::new(FakeWebcam),
                stats: Arc::new(FakeStats),
                supervisor: Arc::new(FakeSupervisor::default()),
                metrics: None,
                rtc_metrics: None,
            },
            IceTopology::default(),
        )
        .expect("webrtc service");

        // Exact primary resize with `--agent-screen` active crops to (0, 0, 1600, 900) and never
        // calls `follow_root`.
        service.on_resize_handler("1600x900", "primary").await;
        let p = service.pipeline("primary").expect("primary pipeline");
        assert_eq!(p.geometry(), (1600, 900, Some((0, 0))));
        assert!(
            calls.lock().contains(&"region 0 0 1600 900".to_string())
                && !calls.lock().iter().any(|c| c == "follow_root"),
            "calls: {:?}",
            *calls.lock()
        );

        // `reconfigure_alone` after tearing down an extended layout (both success and failure
        // branches) also crops to primary's rectangle and never calls `follow_root`.
        calls.lock().clear();
        service
            .st
            .lock()
            .layouts
            .insert("primary".into(), Layout::new(0, 0, 1600, 900));
        service.st.lock().primary_dims = Some((1280, 720));
        service.reconfigure_displays().await;
        assert_eq!(p.geometry(), (1280, 720, Some((0, 0))));
        assert!(
            calls.lock().contains(&"region 0 0 1280 720".to_string())
                && !calls.lock().iter().any(|c| c == "follow_root"),
            "calls: {:?}",
            *calls.lock()
        );

        calls.lock().clear();
        plane.fail_resize.store(true, Ordering::Relaxed);
        service
            .st
            .lock()
            .layouts
            .insert("primary".into(), Layout::new(0, 0, 1280, 720));
        service.st.lock().primary_dims = Some((1440, 900));
        service.reconfigure_displays().await;
        assert_eq!(p.geometry(), (1440, 900, Some((0, 0))));
        assert!(
            !calls.lock().iter().any(|c| c == "follow_root"),
            "failure fallback must not follow_root either: {:?}",
            *calls.lock()
        );

        // A failed resize past the user boundary must stay cropped away from the agent rectangle.
        calls.lock().clear();
        service
            .st
            .lock()
            .layouts
            .insert("primary".into(), Layout::new(0, 0, 1280, 720));
        service.st.lock().primary_dims = Some((8000, 900));
        service.reconfigure_displays().await;
        assert_eq!(p.geometry(), (7680, 900, Some((0, 0))));
        assert!(
            !calls.lock().iter().any(|c| c == "follow_root"),
            "oversized failure fallback must stay cropped: {:?}",
            *calls.lock()
        );

        // `take_manual_size` also pins capture_region to `Some((0, 0))` when `--agent-screen`
        // is active so auto-adjust never expands to the union root.
        plane.fail_resize.store(false, Ordering::Relaxed);
        service.st.lock().manual_dims = Some((1600, 900));
        service.take_manual_size(&p).await;
        crate::display::set_agent_screen_rect(None);
        assert_eq!(p.geometry(), (1600, 900, Some((0, 0))));
    }
}
