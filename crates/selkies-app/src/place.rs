/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Where the client's windows open: whole on a monitor that is there now, and the first one where
//! its user left it.
//!
//! Positions and sizes are those of the system, in physical pixels, except for the size that is
//! kept, which is as large on a monitor of another scale.

use serde::{Deserialize, Serialize};
use winit::event_loop::ActiveEventLoop;
use winit::monitor::MonitorHandle;
use winit::window::Window;

/// The size of a window nobody has sized yet, in logical pixels.
const FIRST: (f64, f64) = (1280.0, 800.0);

/// The size below which the interface has no room, in logical pixels.
pub const LEAST: (f64, f64) = (320.0, 240.0);

/// The room a screen has beside a window of the first size, or it is maximized.
const ROOM_BESIDE: f64 = 100.0;

/// How far a window opens from one it would cover, in logical pixels.
const BESIDE: f64 = 32.0;

/// Where a window was left.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlace {
    /// Its corner, which Wayland does not tell.
    #[serde(default)]
    pub at: Option<(i32, i32)>,
    /// Its size while it was not maximized, in logical pixels.
    pub size: (f64, f64),
    /// Whether it was maximized.
    #[serde(default)]
    pub maximized: bool,
}

/// The part of a monitor windows may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    /// Its corner.
    pub at: (i32, i32),
    /// Its size.
    pub size: (u32, u32),
    /// Physical pixels to a logical one.
    pub scale: f64,
    /// Whether the system's own panels are left out of it already.
    pub exact: bool,
}

/// Where a window is to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opening {
    /// Its corner.
    pub at: (i32, i32),
    /// Its size.
    pub size: (u32, u32),
}

impl Area {
    /// How much of a window that was left at `at` lies on it.
    fn holds(&self, at: (i32, i32), size: (f64, f64)) -> f64 {
        let along = |at: i32, size: f64, from: i32, room: u32| {
            let end = (f64::from(at) + size * self.scale).min(f64::from(from) + f64::from(room));
            (end - f64::from(at).max(f64::from(from))).max(0.0)
        };
        along(at.0, size.0, self.at.0, self.size.0) * along(at.1, size.1, self.at.1, self.size.1)
    }

    /// A size of logical pixels here, no larger than `share` of the area.
    fn sized(&self, size: (f64, f64), share: f64) -> (u32, u32) {
        let along = |size: f64, least: f64, room: u32| {
            let most = (f64::from(room) * share).max(1.0);
            (size.max(least) * self.scale).min(most).round() as u32
        };
        (
            along(size.0, LEAST.0, self.size.0),
            along(size.1, LEAST.1, self.size.1),
        )
    }

    /// The corner nearest to `at` from where a window of `size` is whole here.
    fn within(&self, at: (i32, i32), size: (u32, u32)) -> (i32, i32) {
        let along = |at: i32, size: u32, from: i32, room: u32| {
            let spare = i32::try_from(room.saturating_sub(size)).unwrap_or(0);
            at.clamp(from, from.saturating_add(spare))
        };
        (
            along(at.0, size.0, self.at.0, self.size.0),
            along(at.1, size.1, self.at.1, self.size.1),
        )
    }

    /// Whether a window of the first size has little or no room beside it, so that it is better
    /// maximized, which keeps to what the system's panels leave.
    pub fn is_small(&self) -> bool {
        let narrow = |size: f64, room: u32| f64::from(room) < (size + ROOM_BESIDE) * self.scale;
        narrow(FIRST.0, self.size.0) || narrow(FIRST.1, self.size.1)
    }

    /// A window in the middle, of the first size or what there is room for.
    pub fn middle(&self) -> Opening {
        // Where the system does not say what its panels take, a tenth is left at each edge.
        let size = self.sized(FIRST, if self.exact { 1.0 } else { 0.8 });
        let along = |from: i32, room: u32, size: u32| {
            from.saturating_add(i32::try_from(room.saturating_sub(size) / 2).unwrap_or(0))
        };
        Opening {
            at: (
                along(self.at.0, self.size.0, size.0),
                along(self.at.1, self.size.1, size.1),
            ),
            size,
        }
    }

    /// A window in the middle, moved off the corners of those that are there as far as there is
    /// room.
    pub fn beside(&self, taken: &[(i32, i32)]) -> Opening {
        let mut opening = self.middle();
        let step = (BESIDE * self.scale).round() as i32;
        let covers = |at: (i32, i32)| {
            let mut near = taken.iter();
            near.any(|&(x, y)| (x - at.0).abs() < step && (y - at.1).abs() < step)
        };
        for _ in taken {
            if !covers(opening.at) {
                break;
            }
            let at = (opening.at.0 + step, opening.at.1 + step);
            opening.at = self.within(at, opening.size);
        }
        opening
    }
}

/// Where the first window opens: as it was left, on the monitor that holds most of it, or in the
/// middle of the first of `areas`.
pub fn first(kept: Option<&WindowPlace>, areas: &[Area]) -> Option<Opening> {
    let main = areas.first()?;
    let Some(kept) = kept.filter(|kept| kept.size.0.is_finite() && kept.size.1.is_finite()) else {
        return Some(main.middle());
    };
    let held = kept.at.and_then(|at| {
        let by_share = areas.iter().map(|area| (area.holds(at, kept.size), area));
        let most = by_share.max_by(|a, b| a.0.total_cmp(&b.0));
        most.filter(|(share, _)| *share > 0.0)
            .map(|(_, area)| (at, area))
    });
    Some(match held {
        Some((at, area)) => {
            let size = area.sized(kept.size, 1.0);
            Opening {
                at: area.within(at, size),
                size,
            }
        }
        // Its monitor is gone, or nobody knows which one it was on.
        None => {
            let size = main.sized(kept.size, 1.0);
            let middle = main.middle();
            let corner = |at: i32, old: u32, new: u32| {
                at.saturating_add((i64::from(old) - i64::from(new)) as i32 / 2)
            };
            let at = (
                corner(middle.at.0, middle.size.0, size.0),
                corner(middle.at.1, middle.size.1, size.1),
            );
            Opening {
                at: main.within(at, size),
                size,
            }
        }
    })
}

/// The monitors there are now, the main one first.
pub fn areas(event_loop: &ActiveEventLoop) -> Vec<Area> {
    let main = event_loop.primary_monitor();
    let others = event_loop
        .available_monitors()
        .filter(|monitor| Some(monitor) != main.as_ref());
    let all = main.iter().cloned().chain(others);
    all.map(|monitor| area_of(&monitor))
        .filter(|area| area.size.0 > 0 && area.size.1 > 0)
        .collect()
}

/// The part of a monitor windows may take.
pub fn area_of(monitor: &MonitorHandle) -> Area {
    let (at, size) = (monitor.position(), monitor.size());
    let whole = Area {
        at: (at.x, at.y),
        size: (size.width, size.height),
        scale: monitor.scale_factor(),
        exact: false,
    };
    #[cfg(windows)]
    if let Some(area) = without_taskbar(monitor, &whole) {
        return area;
    }
    whole
}

/// The part of a monitor its taskbar and docked bars leave.
#[cfg(windows)]
fn without_taskbar(monitor: &MonitorHandle, whole: &Area) -> Option<Area> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    use winit::platform::windows::MonitorHandleExtWindows as _;

    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `info` is a MONITORINFO of the size it names, written to during the call alone, and
    // a handle of a monitor that is gone makes the call fail.
    let told = unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &raw mut info) };
    let work = info.rcWork;
    let side = |from: i32, to: i32| u32::try_from(to.checked_sub(from)?).ok();
    (told != 0).then_some(())?;
    Some(Area {
        at: (work.left, work.top),
        size: (side(work.left, work.right)?, side(work.top, work.bottom)?),
        exact: true,
        ..*whole
    })
}

/// Where a window is now, or `before` with what still holds while it is maximized; nothing new while
/// it is out of sight or fills the screen.
pub fn now(window: &Window, before: Option<WindowPlace>) -> Option<WindowPlace> {
    if window.is_minimized() == Some(true) || window.fullscreen().is_some() {
        return before;
    }
    if window.is_maximized() {
        return before.map(|before| WindowPlace {
            maximized: true,
            ..before
        });
    }
    let (size, scale) = (window.inner_size(), window.scale_factor().max(0.1));
    if size.width == 0 || size.height == 0 {
        return before;
    }
    Some(WindowPlace {
        at: window.outer_position().ok().map(|at| (at.x, at.y)),
        size: (
            f64::from(size.width) / scale,
            f64::from(size.height) / scale,
        ),
        maximized: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn area(at: (i32, i32), size: (u32, u32), scale: f64, exact: bool) -> Area {
        Area {
            at,
            size,
            scale,
            exact,
        }
    }

    const fn left(at: Option<(i32, i32)>, size: (f64, f64)) -> WindowPlace {
        WindowPlace {
            at,
            size,
            maximized: false,
        }
    }

    fn whole(opening: &Opening, area: &Area) -> bool {
        let fits = |at: i32, size: u32, from: i32, room: u32| {
            at >= from && i64::from(at) + i64::from(size) <= i64::from(from) + i64::from(room)
        };
        fits(opening.at.0, opening.size.0, area.at.0, area.size.0)
            && fits(opening.at.1, opening.size.1, area.at.1, area.size.1)
    }

    #[test]
    fn the_first_window_is_whole_on_a_small_screen() {
        // A screen of 1024x768 with a taskbar of 48.
        let small = area((0, 0), (1024, 720), 1.0, true);
        let opening = first(None, &[small]).expect("a place");
        assert_eq!(opening.size, (1024, 720));
        assert!(whole(&opening, &small) && small.is_small());
        // The same screen, where the system does not tell of its panels.
        let untold = area((0, 0), (1024, 768), 1.0, false);
        let opening = first(None, &[untold]).expect("a place");
        assert_eq!((opening.at, opening.size), ((102, 77), (819, 614)));
        let large = area((0, 0), (3840, 2160), 2.0, true);
        let opening = first(None, &[large]).expect("a place");
        assert_eq!((opening.at, opening.size), ((640, 280), (2560, 1600)));
        assert!(!large.is_small());
        assert_eq!(first(None, &[]), None);
    }

    #[test]
    fn a_window_opens_where_it_was_left_as_far_as_that_is_still_there() {
        let main = area((0, 0), (1920, 1080), 1.0, true);
        let other = area((1920, 0), (2560, 1440), 2.0, true);
        let on_other = left(Some((2000, 100)), (900.0, 600.0));
        let opening = first(Some(&on_other), &[main, other]).expect("a place");
        assert_eq!((opening.at, opening.size), ((2000, 100), (1800, 1200)));
        // Without that monitor it is in the middle of the main one, as large to the eye.
        let opening = first(Some(&on_other), &[main]).expect("a place");
        assert_eq!((opening.at, opening.size), ((510, 240), (900, 600)));
        // Half out of sight, too large for the screen there is now, or nonsense.
        for kept in [
            left(Some((1500, -200)), (900.0, 600.0)),
            left(Some((-3000, 5000)), (9000.0, 9000.0)),
            left(None, (f64::NAN, 600.0)),
            left(Some((i32::MAX, i32::MIN)), (-5.0, 0.0)),
        ] {
            let opening = first(Some(&kept), &[main]).expect("a place");
            assert!(whole(&opening, &main), "{kept:?} opened as {opening:?}");
            assert!(opening.size.0 >= 320 && opening.size.1 >= 240);
        }
    }

    #[test]
    fn another_window_does_not_cover_the_corners_of_those_there() {
        let main = area((0, 0), (1920, 1080), 1.0, true);
        let middle = main.middle();
        assert_eq!(main.beside(&[]), middle);
        let second = main.beside(&[middle.at]);
        assert_eq!(second.at, (middle.at.0 + 32, middle.at.1 + 32));
        let beside = main.beside(&[middle.at, second.at]);
        assert_eq!(beside.at, (middle.at.0 + 64, middle.at.1 + 64));
        assert!(whole(&beside, &main));
    }
}
