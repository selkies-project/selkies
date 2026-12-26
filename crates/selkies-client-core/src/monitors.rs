/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Dual-monitor (`primary` + `display2`) geometry, DPI, and coordinate mapping state.
//!
//! Mirrors Selkies' server-side extended-desktop layout (`primary` plus an optional secondary
//! display placed `Left`, `Right`, `Up`, or `Down`) so native clients can resize each window,
//! track per-display DPI (`scaling_dpi`), and map local window pointer coordinates (including
//! aspect-ratio letterbox offsets) accurately to remote stream and extended-desktop coordinates.

use serde::{Deserialize, Serialize};

use crate::types::DisplayPosition;

/// Logical identifier for the primary remote display.
pub const PRIMARY_DISPLAY_ID: &str = "primary";

/// Logical identifier for the secondary remote display.
pub const SECONDARY_DISPLAY_ID: &str = "display2";

/// Standard 1.0x desktop DPI baseline used by Selkies (`96` DPI).
pub const BASE_DPI: u32 = 96;

/// Minimum allowed display scale factor.
const MIN_SCALE_FACTOR: f32 = 0.25;

/// Maximum allowed display scale factor.
const MAX_SCALE_FACTOR: f32 = 8.0;

/// Minimum allowed remote scaling DPI.
const MIN_DPI: u32 = 48;

/// Maximum allowed remote scaling DPI.
const MAX_DPI: u32 = 480;

/// Sanitizes a display scale factor into a finite, positive range.
fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(MIN_SCALE_FACTOR, MAX_SCALE_FACTOR)
    } else {
        1.0
    }
}

/// Computes the canonical DPI corresponding to `scale_factor` from the 96 DPI baseline.
#[must_use]
pub fn dpi_for_scale(scale_factor: f32) -> u32 {
    let scale = sanitize_scale(scale_factor);
    let rounded = (f64::from(BASE_DPI) * f64::from(scale)).round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded DPI is finite and clamped into MIN_DPI..=MAX_DPI before conversion"
    )]
    let dpi = rounded.clamp(f64::from(MIN_DPI), f64::from(MAX_DPI)) as u32;
    dpi
}

/// Geometry, DPI, and extended-desktop placement for one remote display (`primary` or `display2`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    /// Logical display identifier (`"primary"` or `"display2"`).
    pub display_id: String,
    /// Client window logical width in density-independent points.
    pub logical_width: u32,
    /// Client window logical height in density-independent points.
    pub logical_height: u32,
    /// Remote stream physical width in pixels.
    pub physical_width: u32,
    /// Remote stream physical height in pixels.
    pub physical_height: u32,
    /// Display pixel density scale factor (`physical / logical`).
    pub scale_factor: f32,
    /// Effective remote desktop DPI (`scaling_dpi`, baseline 96 at 1.0x).
    pub scaling_dpi: u32,
    /// X origin of this display within the combined extended desktop (in physical pixels).
    pub remote_offset_x: i32,
    /// Y origin of this display within the combined extended desktop (in physical pixels).
    pub remote_offset_y: i32,
}

impl DisplayGeometry {
    /// Builds display geometry from logical dimensions and a scale factor.
    #[must_use]
    pub fn from_logical(
        display_id: impl Into<String>,
        logical_width: u32,
        logical_height: u32,
        scale_factor: f32,
    ) -> Self {
        let scale = sanitize_scale(scale_factor);
        let logical_w = logical_width.max(1);
        let logical_h = logical_height.max(1);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scaled physical dimensions are positive and clamped to 1..=16384"
        )]
        let physical_w = (f64::from(logical_w) * f64::from(scale))
            .round()
            .clamp(1.0, 16_384.0) as u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scaled physical dimensions are positive and clamped to 1..=16384"
        )]
        let physical_h = (f64::from(logical_h) * f64::from(scale))
            .round()
            .clamp(1.0, 16_384.0) as u32;
        Self {
            display_id: display_id.into(),
            logical_width: logical_w,
            logical_height: logical_h,
            physical_width: physical_w,
            physical_height: physical_h,
            scale_factor: scale,
            scaling_dpi: dpi_for_scale(scale),
            remote_offset_x: 0,
            remote_offset_y: 0,
        }
    }

    /// Builds display geometry from physical stream pixel dimensions and a scale factor.
    #[must_use]
    pub fn from_physical(
        display_id: impl Into<String>,
        physical_width: u32,
        physical_height: u32,
        scale_factor: f32,
    ) -> Self {
        let scale = sanitize_scale(scale_factor);
        let physical_w = physical_width.max(1);
        let physical_h = physical_height.max(1);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "logical dimensions are positive and clamped to 1..=16384"
        )]
        let logical_w = (f64::from(physical_w) / f64::from(scale))
            .round()
            .clamp(1.0, 16_384.0) as u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "logical dimensions are positive and clamped to 1..=16384"
        )]
        let logical_h = (f64::from(physical_h) / f64::from(scale))
            .round()
            .clamp(1.0, 16_384.0) as u32;
        Self {
            display_id: display_id.into(),
            logical_width: logical_w,
            logical_height: logical_h,
            physical_width: physical_w,
            physical_height: physical_h,
            scale_factor: scale,
            scaling_dpi: dpi_for_scale(scale),
            remote_offset_x: 0,
            remote_offset_y: 0,
        }
    }

    /// Returns even-aligned `(width, height)` dimensions suitable for YUV 4:2:0 stream resize
    /// requests (`r,<w>x<h>`), floored at `2x2`.
    #[must_use]
    pub const fn aligned_stream_size(&self) -> (u32, u32) {
        let ew = self.physical_width & !1;
        let eh = self.physical_height & !1;
        let w = if ew < 2 { 2 } else { ew };
        let h = if eh < 2 { 2 } else { eh };
        (w, h)
    }
}

/// Rectangle occupied by the rendered remote video surface inside a local client window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportRect {
    /// Left edge of the rendered video surface in local window coordinates.
    pub origin_x: f32,
    /// Top edge of the rendered video surface in local window coordinates.
    pub origin_y: f32,
    /// Rendered surface width in local window coordinates.
    pub width: f32,
    /// Rendered surface height in local window coordinates.
    pub height: f32,
}

impl ViewportRect {
    /// Creates a full-window viewport starting at `(0.0, 0.0)`.
    #[must_use]
    pub const fn full(width: f32, height: f32) -> Self {
        Self {
            origin_x: 0.0,
            origin_y: 0.0,
            width,
            height,
        }
    }

    /// Computes an aspect-ratio-preserving letterboxed viewport for a stream of size
    /// `(stream_w, stream_h)` inside a local window of `(window_w, window_h)`.
    #[must_use]
    pub fn fit_aspect(window_w: f32, window_h: f32, stream_w: u32, stream_h: u32) -> Self {
        if window_w <= 0.0 || window_h <= 0.0 || stream_w == 0 || stream_h == 0 {
            return Self::full(window_w.max(0.0), window_h.max(0.0));
        }
        let stream_aspect = f64::from(stream_w) / f64::from(stream_h);
        let window_aspect = f64::from(window_w) / f64::from(window_h);
        if window_aspect > stream_aspect {
            let fitted_w = (f64::from(window_h) * stream_aspect) as f32;
            let offset_x = (window_w - fitted_w) * 0.5;
            Self {
                origin_x: offset_x,
                origin_y: 0.0,
                width: fitted_w,
                height: window_h,
            }
        } else {
            let fitted_h = (f64::from(window_w) / stream_aspect) as f32;
            let offset_y = (window_h - fitted_h) * 0.5;
            Self {
                origin_x: 0.0,
                origin_y: offset_y,
                width: window_w,
                height: fitted_h,
            }
        }
    }
}

/// Mapped remote pointer coordinates in both display-local stream space and combined desktop space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemotePoint {
    /// X coordinate relative to the target display's own stream (`0..physical_width`).
    pub stream_x: i32,
    /// Y coordinate relative to the target display's own stream (`0..physical_height`).
    pub stream_y: i32,
    /// X coordinate in the combined dual-monitor extended desktop.
    pub desktop_x: i32,
    /// Y coordinate in the combined dual-monitor extended desktop.
    pub desktop_y: i32,
}

/// Dual-monitor topology (`primary` plus optional `display2`) and coordinate mapper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DualMonitorTopology {
    primary: DisplayGeometry,
    secondary: Option<DisplayGeometry>,
    secondary_position: DisplayPosition,
}

impl DualMonitorTopology {
    /// Creates a single-monitor topology containing `primary`.
    #[must_use]
    pub fn new(mut primary: DisplayGeometry) -> Self {
        primary.remote_offset_x = 0;
        primary.remote_offset_y = 0;
        Self {
            primary,
            secondary: None,
            secondary_position: DisplayPosition::Right,
        }
    }

    /// Returns the primary display geometry.
    #[must_use]
    pub const fn primary(&self) -> &DisplayGeometry {
        &self.primary
    }

    /// Returns the secondary display geometry when attached.
    #[must_use]
    pub const fn secondary(&self) -> Option<&DisplayGeometry> {
        self.secondary.as_ref()
    }

    /// Returns the relative placement of `display2` against `primary`.
    #[must_use]
    pub const fn secondary_position(&self) -> DisplayPosition {
        self.secondary_position
    }

    /// Looks up a display by its logical identifier (`"primary"` or `"display2"`).
    #[must_use]
    pub fn display(&self, display_id: &str) -> Option<&DisplayGeometry> {
        if self.primary.display_id == display_id {
            Some(&self.primary)
        } else if let Some(sec) = &self.secondary
            && sec.display_id == display_id
        {
            Some(sec)
        } else {
            None
        }
    }

    /// Attaches or replaces the secondary display at `position` and recomputes desktop offsets.
    pub fn attach_secondary(&mut self, secondary: DisplayGeometry, position: DisplayPosition) {
        self.secondary = Some(secondary);
        self.secondary_position = position;
        self.recompute_offsets();
    }

    /// Detaches the secondary display and resets `primary` back to origin `(0, 0)`.
    pub fn detach_secondary(&mut self) {
        self.secondary = None;
        self.recompute_offsets();
    }

    /// Changes `display2`'s placement relative to `primary` and recomputes desktop offsets.
    pub fn set_secondary_position(&mut self, position: DisplayPosition) {
        self.secondary_position = position;
        self.recompute_offsets();
    }

    /// Updates logical size and scale factor for `display_id`, recomputing physical pixels, DPI,
    /// and extended-desktop offsets. Returns `false` if `display_id` is not present.
    pub fn update_display_size(
        &mut self,
        display_id: &str,
        logical_width: u32,
        logical_height: u32,
        scale_factor: f32,
    ) -> bool {
        let updated =
            DisplayGeometry::from_logical(display_id, logical_width, logical_height, scale_factor);
        if self.primary.display_id == display_id {
            self.primary = updated;
        } else if let Some(sec) = &mut self.secondary
            && sec.display_id == display_id
        {
            *sec = updated;
        } else {
            return false;
        }
        self.recompute_offsets();
        true
    }

    /// Overrides the remote DPI (`scaling_dpi`, clamped to `48..=480`) for `display_id`.
    /// Returns `false` if `display_id` is not present.
    pub fn set_display_dpi(&mut self, display_id: &str, dpi: u32) -> bool {
        let clamped = dpi.clamp(MIN_DPI, MAX_DPI);
        if self.primary.display_id == display_id {
            self.primary.scaling_dpi = clamped;
            true
        } else if let Some(sec) = &mut self.secondary
            && sec.display_id == display_id
        {
            sec.scaling_dpi = clamped;
            true
        } else {
            false
        }
    }

    /// Computes the combined bounding box `(width, height)` covering all attached displays.
    #[must_use]
    pub fn combined_desktop_size(&self) -> (u32, u32) {
        let p_right = u32::try_from(self.primary.remote_offset_x)
            .unwrap_or(0)
            .saturating_add(self.primary.physical_width);
        let p_bottom = u32::try_from(self.primary.remote_offset_y)
            .unwrap_or(0)
            .saturating_add(self.primary.physical_height);
        if let Some(sec) = &self.secondary {
            let s_right = u32::try_from(sec.remote_offset_x)
                .unwrap_or(0)
                .saturating_add(sec.physical_width);
            let s_bottom = u32::try_from(sec.remote_offset_y)
                .unwrap_or(0)
                .saturating_add(sec.physical_height);
            (p_right.max(s_right), p_bottom.max(s_bottom))
        } else {
            (p_right, p_bottom)
        }
    }

    /// Maps local window coordinates `(local_x, local_y)` inside `viewport` onto remote stream
    /// coordinates for `display_id`.
    #[must_use]
    pub fn map_window_to_stream(
        &self,
        display_id: &str,
        local_x: f32,
        local_y: f32,
        viewport: ViewportRect,
    ) -> Option<RemotePoint> {
        let display = self.display(display_id)?;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || !viewport.width.is_finite()
            || !viewport.height.is_finite()
            || viewport.width <= 0.0
            || viewport.height <= 0.0
        {
            return None;
        }
        let norm_x = ((f64::from(local_x) - f64::from(viewport.origin_x))
            / f64::from(viewport.width))
        .clamp(0.0, 1.0);
        let norm_y = ((f64::from(local_y) - f64::from(viewport.origin_y))
            / f64::from(viewport.height))
        .clamp(0.0, 1.0);

        let max_x = f64::from(display.physical_width.saturating_sub(1));
        let max_y = f64::from(display.physical_height.saturating_sub(1));
        #[expect(
            clippy::cast_possible_truncation,
            reason = "stream coordinates are clamped to 0..=max_x where physical_width <= 16384"
        )]
        let stream_x = (norm_x * max_x).round() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "stream coordinates are clamped to 0..=max_y where physical_height <= 16384"
        )]
        let stream_y = (norm_y * max_y).round() as i32;

        Some(RemotePoint {
            stream_x,
            stream_y,
            desktop_x: display.remote_offset_x.saturating_add(stream_x),
            desktop_y: display.remote_offset_y.saturating_add(stream_y),
        })
    }

    /// Convenience wrapper computing an aspect-ratio-preserving letterbox inside
    /// `(window_width, window_height)` before mapping `(local_x, local_y)` to remote coordinates.
    #[must_use]
    pub fn map_letterboxed_window_to_stream(
        &self,
        display_id: &str,
        local_x: f32,
        local_y: f32,
        window_width: f32,
        window_height: f32,
    ) -> Option<RemotePoint> {
        let display = self.display(display_id)?;
        let viewport = ViewportRect::fit_aspect(
            window_width,
            window_height,
            display.physical_width,
            display.physical_height,
        );
        self.map_window_to_stream(display_id, local_x, local_y, viewport)
    }

    /// Resolves a combined extended-desktop coordinate `(desktop_x, desktop_y)` back to the
    /// owning display identifier and its display-local `(x, y)` coordinates.
    #[must_use]
    pub fn display_at_desktop_point(&self, desktop_x: i32, desktop_y: i32) -> (&str, i32, i32) {
        if let Some(sec) = &self.secondary {
            let sx = sec.remote_offset_x;
            let sy = sec.remote_offset_y;
            let sw = i32::try_from(sec.physical_width).unwrap_or(i32::MAX);
            let sh = i32::try_from(sec.physical_height).unwrap_or(i32::MAX);
            if desktop_x >= sx
                && desktop_x < sx.saturating_add(sw)
                && desktop_y >= sy
                && desktop_y < sy.saturating_add(sh)
            {
                return (&sec.display_id, desktop_x - sx, desktop_y - sy);
            }
        }
        let px = self.primary.remote_offset_x;
        let py = self.primary.remote_offset_y;
        let pw = i32::try_from(self.primary.physical_width.saturating_sub(1)).unwrap_or(0);
        let ph = i32::try_from(self.primary.physical_height.saturating_sub(1)).unwrap_or(0);
        (
            &self.primary.display_id,
            (desktop_x - px).clamp(0, pw),
            (desktop_y - py).clamp(0, ph),
        )
    }

    /// Recomputes extended-desktop origins matching Selkies' `compute_dual_layout`.
    fn recompute_offsets(&mut self) {
        let Some(sec) = &mut self.secondary else {
            self.primary.remote_offset_x = 0;
            self.primary.remote_offset_y = 0;
            return;
        };
        let pw = i32::try_from(self.primary.physical_width).unwrap_or(i32::MAX);
        let ph = i32::try_from(self.primary.physical_height).unwrap_or(i32::MAX);
        let sw = i32::try_from(sec.physical_width).unwrap_or(i32::MAX);
        let sh = i32::try_from(sec.physical_height).unwrap_or(i32::MAX);
        match self.secondary_position {
            DisplayPosition::Right => {
                self.primary.remote_offset_x = 0;
                self.primary.remote_offset_y = 0;
                sec.remote_offset_x = pw;
                sec.remote_offset_y = 0;
            }
            DisplayPosition::Left => {
                sec.remote_offset_x = 0;
                sec.remote_offset_y = 0;
                self.primary.remote_offset_x = sw;
                self.primary.remote_offset_y = 0;
            }
            DisplayPosition::Down => {
                self.primary.remote_offset_x = 0;
                self.primary.remote_offset_y = 0;
                sec.remote_offset_x = 0;
                sec.remote_offset_y = ph;
            }
            DisplayPosition::Up => {
                sec.remote_offset_x = 0;
                sec.remote_offset_y = 0;
                self.primary.remote_offset_x = 0;
                self.primary.remote_offset_y = sh;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_monitor_offsets_match_all_four_positions() {
        let primary = DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, 1920, 1080, 1.0);
        let secondary = DisplayGeometry::from_physical(SECONDARY_DISPLAY_ID, 1280, 720, 1.5);
        assert_eq!(secondary.scaling_dpi, 144);

        let mut topo = DualMonitorTopology::new(primary);
        topo.attach_secondary(secondary, DisplayPosition::Right);
        assert_eq!(topo.primary().remote_offset_x, 0);
        assert_eq!(topo.secondary().unwrap().remote_offset_x, 1920);
        assert_eq!(topo.combined_desktop_size(), (3200, 1080));

        topo.set_secondary_position(DisplayPosition::Left);
        assert_eq!(topo.secondary().unwrap().remote_offset_x, 0);
        assert_eq!(topo.primary().remote_offset_x, 1280);
        assert_eq!(topo.combined_desktop_size(), (3200, 1080));

        topo.set_secondary_position(DisplayPosition::Down);
        assert_eq!(topo.primary().remote_offset_y, 0);
        assert_eq!(topo.secondary().unwrap().remote_offset_y, 1080);
        assert_eq!(topo.combined_desktop_size(), (1920, 1800));

        topo.set_secondary_position(DisplayPosition::Up);
        assert_eq!(topo.secondary().unwrap().remote_offset_y, 0);
        assert_eq!(topo.primary().remote_offset_y, 720);
        assert_eq!(topo.combined_desktop_size(), (1920, 1800));
    }

    #[test]
    fn letterboxed_window_coordinates_map_to_stream_and_desktop() {
        let primary = DisplayGeometry::from_logical(PRIMARY_DISPLAY_ID, 1280, 720, 1.5);
        assert_eq!(primary.physical_width, 1920);
        assert_eq!(primary.physical_height, 1080);
        assert_eq!(primary.scaling_dpi, 144);

        let secondary = DisplayGeometry::from_physical(SECONDARY_DISPLAY_ID, 1600, 900, 1.0);
        let mut topo = DualMonitorTopology::new(primary);
        topo.attach_secondary(secondary, DisplayPosition::Right);

        // 16:9 stream (1600x900) inside a 1000x1000 square window -> letterboxed vertically:
        // fitted height = 562.5, origin_y = 218.75. Center (500, 500) maps to stream center.
        let center = topo
            .map_letterboxed_window_to_stream(SECONDARY_DISPLAY_ID, 500.0, 500.0, 1000.0, 1000.0)
            .expect("map center");
        assert!((center.stream_x - 800).abs() <= 1);
        assert!((center.stream_y - 450).abs() <= 1);
        assert_eq!(center.desktop_x, 1920 + center.stream_x);
        assert_eq!(center.desktop_y, center.stream_y);

        // Inverse lookup resolves desktop coordinate back to display2.
        let (owner, lx, ly) = topo.display_at_desktop_point(center.desktop_x, center.desktop_y);
        assert_eq!(owner, SECONDARY_DISPLAY_ID);
        assert_eq!((lx, ly), (center.stream_x, center.stream_y));
    }

    #[test]
    fn dpi_override_and_detach_update_topology() {
        let primary = DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, 1921, 1081, 1.0);
        assert_eq!(primary.aligned_stream_size(), (1920, 1080));

        let mut topo = DualMonitorTopology::new(primary);
        assert!(topo.set_display_dpi(PRIMARY_DISPLAY_ID, 192));
        assert_eq!(topo.primary().scaling_dpi, 192);
        assert!(!topo.set_display_dpi("unknown", 120));

        topo.attach_secondary(
            DisplayGeometry::from_physical(SECONDARY_DISPLAY_ID, 800, 600, 1.0),
            DisplayPosition::Left,
        );
        assert_eq!(topo.primary().remote_offset_x, 800);
        topo.detach_secondary();
        assert!(topo.secondary().is_none());
        assert_eq!(topo.primary().remote_offset_x, 0);
    }
}
