/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The displays of a session as the client shows them, each in a window of its own: their sizes, their
//! DPI, and where a point of a window is on its display.
//!
//! A session has a `primary` and beside it `display2`, `display3` and so on, as many as the server
//! allows. The number is a name and not a place: which side of the primary a display is on goes with
//! its connection, and the server alone lays them out.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Logical identifier for the primary remote display.
pub const PRIMARY_DISPLAY_ID: &str = "primary";

/// The displays a server that names no `max_displays` has room for, the primary counted.
pub const DISPLAYS: usize = 2;

/// The most displays taken from a server's word.
pub const DISPLAYS_MAX: usize = 16;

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

/// Geometry and DPI of one remote display.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    /// Logical display identifier (`"primary"`, `"display2"`, ...).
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
    ///
    /// A window less than two pixels larger than the stream shows it pixel for pixel: a stream has
    /// even sides ([`DisplayGeometry::aligned_stream_size`]) where a window may have odd ones, and
    /// one pixel spread over the whole of it would blur all its text.
    #[must_use]
    pub fn fit_aspect(window_w: f32, window_h: f32, stream_w: u32, stream_h: u32) -> Self {
        if window_w <= 0.0 || window_h <= 0.0 || stream_w == 0 || stream_h == 0 {
            return Self::full(window_w.max(0.0), window_h.max(0.0));
        }
        let spare = (window_w - stream_w as f32, window_h - stream_h as f32);
        if [spare.0, spare.1].iter().all(|px| (0.0..2.0).contains(px)) {
            return Self::full(stream_w as f32, stream_h as f32);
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

/// A point of a window on its display, in the pixels of that display's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemotePoint {
    pub stream_x: i32,
    pub stream_y: i32,
}

/// The displays this client shows, the primary first.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorTopology {
    displays: Vec<DisplayGeometry>,
}

impl MonitorTopology {
    #[must_use]
    pub fn new(primary: DisplayGeometry) -> Self {
        Self {
            displays: vec![primary],
        }
    }

    #[must_use]
    pub fn primary(&self) -> &DisplayGeometry {
        &self.displays[0]
    }

    /// The displays beside the primary.
    #[must_use]
    pub fn beside(&self) -> &[DisplayGeometry] {
        &self.displays[1..]
    }

    #[must_use]
    pub fn display(&self, display_id: &str) -> Option<&DisplayGeometry> {
        self.displays.iter().find(|d| d.display_id == display_id)
    }

    fn display_mut(&mut self, display_id: &str) -> Option<&mut DisplayGeometry> {
        let mut displays = self.displays.iter_mut();
        displays.find(|d| d.display_id == display_id)
    }

    /// Adds a display, or gives the one of its name a new size.
    pub fn attach(&mut self, display: DisplayGeometry) {
        match self.display_mut(&display.display_id) {
            Some(known) => *known = display,
            None => self.displays.push(display),
        }
    }

    /// Takes a display away; the primary stays.
    pub fn detach(&mut self, display_id: &str) {
        let mut at = 0;
        self.displays.retain(|d| {
            at += 1;
            at == 1 || d.display_id != display_id
        });
    }

    /// The name the next display opens under: the first number from 2 that neither the server's list
    /// of its `displays` nor this client has, with room for `limit` displays. A server with room for
    /// one beside the primary hands that over to who asks for it, so there it is only this client's
    /// own that is in the way. `None` where there is no room.
    #[must_use]
    pub fn next_display(&self, displays: &[String], limit: usize) -> Option<String> {
        let mut names = (2..=limit.min(DISPLAYS_MAX)).map(|number| format!("display{number}"));
        names.find(|name| {
            self.display(name).is_none() && (limit <= DISPLAYS || !displays.contains(name))
        })
    }

    /// Takes the size a display's stream has, which the server may have made another than asked for;
    /// its DPI stays.
    pub fn update_stream_size(&mut self, display_id: &str, width: u32, height: u32) {
        let display = self.display_mut(display_id).filter(|d| {
            width > 0 && height > 0 && (d.physical_width, d.physical_height) != (width, height)
        });
        if let Some(display) = display {
            let dpi = display.scaling_dpi;
            let scale = display.scale_factor;
            *display = DisplayGeometry::from_physical(display_id, width, height, scale);
            display.scaling_dpi = dpi;
        }
    }

    /// Overrides the remote DPI (`scaling_dpi`, clamped to `48..=480`) for `display_id`.
    /// Returns `false` if `display_id` is not present.
    pub fn set_display_dpi(&mut self, display_id: &str, dpi: u32) -> bool {
        let Some(display) = self.display_mut(display_id) else {
            return false;
        };
        display.scaling_dpi = dpi.clamp(MIN_DPI, MAX_DPI);
        true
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
        let along =
            |at: f32, origin: f32, side: f32| (f64::from(at) - f64::from(origin)) / f64::from(side);
        Some(RemotePoint {
            stream_x: pixel_at(
                along(local_x, viewport.origin_x, viewport.width),
                display.physical_width,
            ),
            stream_y: pixel_at(
                along(local_y, viewport.origin_y, viewport.height),
                display.physical_height,
            ),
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
}

/// The pixel of a side of `pixels` that lies `along` it, from 0 at its start to 1 at its end.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to a side, which is 16384 at most"
)]
pub fn pixel_at(along: f64, pixels: u32) -> i32 {
    // A window's points are kept in single precision, which may miss a pixel's edge by a little.
    const SLACK: f64 = 0.01;
    let last = f64::from(pixels.saturating_sub(1));
    (along * f64::from(pixels) + SLACK).floor().clamp(0.0, last) as i32
}

/// A display's place on the session's desktop, in the desktop's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// What a server says of its displays (`DISPLAY_CONFIG_UPDATE`) beside their names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostDisplays {
    /// Where each is, by its name.
    pub places: BTreeMap<String, Place>,
    /// Whether the session has a touchscreen, which takes each finger as a contact of its own.
    pub touch: bool,
    /// Whether it takes a touchpad's travel rather than notches of a wheel alone.
    pub finger_scroll: bool,
    /// Whether it has a tablet, which takes a pen's pressure, tilt, and eraser.
    pub pen: bool,
}

/// Reads [`HostDisplays`], without the places no desktop has.
#[must_use]
pub fn host_displays(config: &str) -> Option<HostDisplays> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        layouts: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        touch: bool,
        #[serde(default)]
        finger_scroll: bool,
        #[serde(default)]
        pen: bool,
    }
    let config: Config = serde_json::from_str(config).ok()?;
    let far = 1 << 20;
    let places = config.layouts.into_iter().filter_map(|(id, place)| {
        let place = Place::deserialize(place).ok()?;
        let sized = |size| (1..=1 << 16).contains(&size);
        let near = |at| (-far..=far).contains(&at);
        let real = sized(place.w) && sized(place.h) && near(place.x) && near(place.y);
        (real && crate::valid_display_id(&id)).then_some((id, place))
    });
    Some(HostDisplays {
        places: places.take(DISPLAYS_MAX).collect(),
        touch: config.touch,
        finger_scroll: config.finger_scroll,
        pen: config.pen,
    })
}

/// What a server says of its displays (`DISPLAY_CONFIG_UPDATE`): their names.
#[must_use]
pub fn displays_of(config: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Config {
        displays: Vec<String>,
    }
    let Config { mut displays } = serde_json::from_str(config).ok()?;
    displays.truncate(DISPLAYS_MAX);
    displays.retain(|id| crate::valid_display_id(id));
    Some(displays)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(display_id: &str, width: u32, height: u32) -> DisplayGeometry {
        DisplayGeometry::from_physical(display_id, width, height, 1.0)
    }

    #[test]
    fn a_new_display_takes_the_first_free_number_there_is_room_for() {
        let mut topology = MonitorTopology::new(at(PRIMARY_DISPLAY_ID, 1920, 1080));
        let named = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let next = |topology: &MonitorTopology, ids: &[&str], limit| {
            topology.next_display(&named(ids), limit)
        };
        assert_eq!(
            next(&topology, &["primary"], 2).as_deref(),
            Some("display2")
        );
        assert_eq!(
            next(&topology, &["primary"], 1),
            None,
            "no room for a second"
        );
        // A server with room for one hands it over, one with more has another free.
        let taken = ["primary", "display2"];
        assert_eq!(next(&topology, &taken, 2).as_deref(), Some("display2"));
        assert_eq!(next(&topology, &taken, 4).as_deref(), Some("display3"));

        topology.attach(at("display2", 800, 600));
        assert_eq!(
            next(&topology, &taken, 2),
            None,
            "this client's own is not taken over"
        );
        topology.attach(at("display3", 800, 600));
        assert_eq!(
            next(&topology, &["primary"], 4).as_deref(),
            Some("display4")
        );
        assert_eq!(next(&topology, &["primary"], 3), None);

        // The one that left is not the number of the one that stays.
        topology.detach("display2");
        assert_eq!(topology.beside().len(), 1);
        assert_eq!(
            next(&topology, &["primary", "display3"], 4).as_deref(),
            Some("display2")
        );
        topology.detach(PRIMARY_DISPLAY_ID);
        assert_eq!(topology.primary().display_id, PRIMARY_DISPLAY_ID);
        assert_eq!(
            next(&topology, &[], usize::MAX).as_deref(),
            Some("display2")
        );
    }

    #[test]
    fn a_point_of_a_window_is_one_of_its_own_display() {
        let mut topology = MonitorTopology::new(at(PRIMARY_DISPLAY_ID, 1920, 1080));
        topology.attach(at("display2", 1280, 720));
        let map = |topology: &MonitorTopology, id: &str, x, y| {
            let point = topology.map_letterboxed_window_to_stream(id, x, y, 1000.0, 1000.0);
            point.map(|p| (p.stream_x, p.stream_y))
        };
        assert_eq!(
            map(&topology, PRIMARY_DISPLAY_ID, 500.0, 500.0),
            Some((960, 540))
        );
        assert_eq!(map(&topology, "display2", 500.0, 500.0), Some((640, 360)));
        // Past the picture's edges is its edge.
        assert_eq!(map(&topology, "display2", 0.0, 0.0), Some((0, 0)));
        assert_eq!(
            map(&topology, "display2", 1000.0, 1000.0),
            Some((1279, 719))
        );
        assert_eq!(map(&topology, "display2", f32::NAN, 0.0), None);
        assert_eq!(map(&topology, "display3", 0.0, 0.0), None);

        // The server made the stream smaller than the window asked for.
        assert!(topology.set_display_dpi("display2", 144));
        topology.update_stream_size("display2", 640, 360);
        assert_eq!(map(&topology, "display2", 1000.0, 1000.0), Some((639, 359)));
        let display = topology.display("display2").expect("a display");
        assert_eq!(display.scaling_dpi, 144);
        topology.update_stream_size("display2", 0, 5);
        assert_eq!(topology.beside()[0].physical_width, 640);
    }

    #[test]
    fn a_size_in_points_is_one_in_pixels() {
        let mut topology = MonitorTopology::new(at(PRIMARY_DISPLAY_ID, 1920, 1080));
        topology.attach(DisplayGeometry::from_logical(
            PRIMARY_DISPLAY_ID,
            1001,
            701,
            1.5,
        ));
        assert_eq!(topology.primary().aligned_stream_size(), (1502, 1052));
        assert_eq!(topology.primary().scaling_dpi, 144);
        assert!(!topology.set_display_dpi("display2", 96));
        assert!(topology.set_display_dpi(PRIMARY_DISPLAY_ID, 5000));
        assert_eq!(topology.primary().scaling_dpi, MAX_DPI);
    }

    #[test]
    fn a_window_with_an_odd_side_shows_its_stream_pixel_for_pixel() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for side in 1000..1010 {
                let window = DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, side, side, scale);
                let (w, h) = window.aligned_stream_size();
                let shown = ViewportRect::fit_aspect(side as f32, side as f32, w, h);
                assert_eq!(
                    shown,
                    ViewportRect::full(w as f32, h as f32),
                    "{side} at {scale}"
                );
            }
        }
        // One that is smaller than the stream, or larger by more, scales it still.
        let shown = ViewportRect::fit_aspect(1279.0, 800.0, 1280, 800);
        assert!((shown.width - 1279.0).abs() < 0.01 && shown.height < 800.0);
        let shown = ViewportRect::fit_aspect(1602.0, 1002.0, 1600, 1000);
        assert!(shown.width > 1601.0);
    }

    #[test]
    fn the_servers_list_of_displays_is_read_within_bounds() {
        let listed =
            displays_of(r#"{"displays":["primary","display2","no such/name"],"layouts":{}}"#);
        assert_eq!(listed.expect("a list"), ["primary", "display2"]);
        let many: Vec<_> = (0..500).map(|n| format!("display{n}")).collect();
        let many = serde_json::json!({ "displays": many }).to_string();
        assert_eq!(displays_of(&many).expect("a list").len(), DISPLAYS_MAX);
        for nonsense in ["", "{}", "[]", r#"{"displays":7}"#, r#"{"displays":[1]}"#] {
            assert_eq!(displays_of(nonsense), None, "{nonsense}");
        }
    }

    #[test]
    fn the_places_of_the_displays_and_what_input_they_take_are_read_within_bounds() {
        let said = r#"{"displays":["primary","display2"],"wayland":false,"touch":true,"pen":true,"layouts":{
            "primary":{"x":0,"y":0,"w":800,"h":600,"scale":1.5},"display2":{"x":800,"y":-4,"w":640,"h":480},
            "display3":{"x":800,"y":0,"w":0,"h":480},"display4":{"x":2000000000,"y":0,"w":9,"h":9},
            "display5":{"x":"left"},"no such/name":{"x":0,"y":0,"w":9,"h":9}}}"#;
        let host = host_displays(said).expect("read");
        assert!(host.touch && host.pen && !host.finger_scroll);
        let (x, y, w, h) = (800, -4, 640, 480);
        assert_eq!(host.places.len(), 2, "{host:?}");
        assert_eq!(host.places["display2"], Place { x, y, w, h });
        assert_eq!(host_displays("{}"), Some(HostDisplays::default()));
        assert_eq!(host_displays("no"), None);
    }
}
