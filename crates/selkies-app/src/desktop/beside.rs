/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where the window of a display beside the primary opens.
//!
//! It goes to a monitor that has none of the client's windows, on the side of the primary's the
//! display was asked for if there is one there, and takes as much of it as the primary's window takes
//! of its own: full screen, maximized, or a window in its middle. With no monitor free it opens on the
//! primary's, moved off the windows there. A Wayland desktop places windows itself, all but those that
//! fill the screen. In seamless mode each display lies over a monitor of its own, so the window goes
//! there as one of these, and is maximized once it has arrived ([`SecondaryWindow::arrive`]).

use selkies_client_core::DisplayPosition;
use winit::monitor::MonitorHandle;
use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

use super::*;

/// A monitor's place among the monitors: its corner and its size.
type Monitor = ((i32, i32), (u32, u32));

/// The monitor of `free` a display's window opens on, the primary's being on `own`: the nearest on
/// the side asked for, else the nearest there is.
fn monitor_beside(own: Monitor, free: &[Monitor], side: DisplayPosition) -> Option<usize> {
    let (own_x, own_y) = ends(own);
    let gap = |a: (i64, i64), b: (i64, i64)| (a.0 - b.1).max(b.0 - a.1).max(0);
    (0..free.len()).min_by_key(|&nth| {
        let (x, y) = ends(free[nth]);
        let is_there = is_on(side, own, free[nth]);
        (!is_there, gap(x, own_x) + gap(y, own_y))
    })
}

/// Where a monitor begins and ends, across and down.
fn ends(((x, y), (w, h)): Monitor) -> ((i64, i64), (i64, i64)) {
    let [x, y, w, h] = [i64::from(x), i64::from(y), i64::from(w), i64::from(h)];
    ((x, x + w), (y, y + h))
}

/// Whether `other` lies wholly on `side` of `own`.
fn is_on(side: DisplayPosition, own: Monitor, other: Monitor) -> bool {
    let ((own_x, own_y), (x, y)) = (ends(own), ends(other));
    match side {
        DisplayPosition::Right => x.0 >= own_x.1,
        DisplayPosition::Left => x.1 <= own_x.0,
        DisplayPosition::Up => y.1 <= own_y.0,
        DisplayPosition::Down => y.0 >= own_y.1,
    }
}

/// The side of `own` that `other` is on: the one `asked` for where that holds, and also where none
/// does, as with a monitor that shows the same.
fn side_of(own: Monitor, other: Monitor, asked: DisplayPosition) -> DisplayPosition {
    use DisplayPosition::{Down, Left, Right, Up};
    let sides = [asked, Right, Left, Down, Up];
    let mut there = sides.into_iter().filter(|side| is_on(*side, own, other));
    there.next().unwrap_or(asked)
}

fn corner_and_size(monitor: &MonitorHandle) -> Monitor {
    (monitor.position().into(), monitor.size().into())
}

impl DesktopApp {
    /// `attrs` for the window of a display on `side` of the primary, and the side it comes to stand
    /// on. That is the one asked for where a Wayland desktop puts the window, as nobody is told where.
    pub(super) fn beside_the_primary(
        &self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
        side: DisplayPosition,
    ) -> (WindowAttributes, DisplayPosition) {
        let Some(primary) = self.primary.as_ref().map(|p| &p.window) else {
            return (opened_at(attrs, None), side);
        };
        let Some(own) = primary.current_monitor() else {
            return (opened_at(attrs, None), side);
        };
        let others = self.secondaries.values().map(|other| &other.window);
        let windows: Vec<_> = std::iter::once(primary).chain(others).collect();
        let taken: Vec<_> = windows.iter().filter_map(|w| w.current_monitor()).collect();
        let mut free: Vec<_> = event_loop.available_monitors().collect();
        free.retain(|monitor| !taken.contains(monitor));
        let places: Vec<_> = free.iter().map(corner_and_size).collect();
        let Some(nth) = monitor_beside(corner_and_size(&own), &places, side) else {
            let corners = windows.iter().filter_map(|w| w.outer_position().ok());
            let corners: Vec<_> = corners.map(|at| (at.x, at.y)).collect();
            let area = place::area_of(&own).beside(&corners);
            return (opened_at(attrs, Some(area)), side);
        };
        let monitor = free.swap_remove(nth);
        let there = side_of(corner_and_size(&own), places[nth], side);
        let attrs = opened_at(attrs, Some(place::area_of(&monitor).middle()));
        let handle = primary.window_handle().map(|handle| handle.as_raw());
        let is_wayland = matches!(handle, Ok(RawWindowHandle::Wayland(_)));
        if primary.fullscreen().is_some() || (self.seamless_overlay && is_wayland) {
            let whole = Fullscreen::Borderless(Some(monitor));
            return (attrs.with_fullscreen(Some(whole)), there);
        }
        let attrs = attrs.with_maximized(primary.is_maximized());
        (attrs, if is_wayland { side } else { there })
    }
}

impl SecondaryWindow {
    /// Maximizes a window in seamless mode that went to its monitor full screen, as it is there.
    pub(super) fn arrive(&mut self) {
        // It fills a screen before it is shown on one, and would then be put anywhere.
        let is_there = self.crosses.is_some() && self.window.current_monitor() == self.crosses;
        if is_there && self.window.fullscreen().is_some() {
            self.crosses = None;
            self.window.set_fullscreen(None);
            self.window.set_maximized(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_counts_as_on_the_side_its_monitor_is_on() {
        use DisplayPosition::{Down, Left, Right, Up};
        let size = (1920, 1080);
        let own = ((1920, 0), size);
        let on = |at, asked| side_of(own, (at, size), asked);
        assert_eq!(on((0, 0), Right), Left);
        assert_eq!(on((3840, 0), Left), Right);
        assert_eq!(on((1920, 1080), Right), Down);
        assert_eq!(on((3840, -1080), Up), Up, "above as well as beside");
        assert_eq!(on((1920, 0), Up), Up, "it shows the same");
    }

    #[test]
    fn a_window_opens_on_the_side_asked_for() {
        let size = (1920, 1080);
        let own = ((1920, 0), size);
        let free = [((0, 0), size), ((3840, 0), size), ((1920, -1080), size)];
        let on = |side| monitor_beside(own, &free, side);
        assert_eq!(on(DisplayPosition::Left), Some(0));
        assert_eq!(on(DisplayPosition::Right), Some(1));
        assert_eq!(on(DisplayPosition::Up), Some(2));
        assert_eq!(on(DisplayPosition::Down), Some(0), "none there");
        let far = [((9000, 0), size), ((3840, 0), size)];
        assert_eq!(monitor_beside(own, &far, DisplayPosition::Right), Some(1));
        assert_eq!(monitor_beside(own, &[], DisplayPosition::Right), None);
    }
}
