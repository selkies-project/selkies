/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The logical-monitor names. On Windows they lay out the displays Win32 offers — including
//! any monitors a virtual display driver created — through [`super::win32_display`]. There is
//! no X server and no logical-monitor object to create, so `replace`/`clear` report that the
//! native set was used and the layout calls apply it.

use super::Layouts;

/// The once-per-session window-manager decision. Windows has no second window manager to
/// restart for a monitor change.
#[derive(Default)]
pub struct MultiMonitorWindowManager;

impl MultiMonitorWindowManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn ensure_for(&self, _display_count: usize, _is_wayland: bool) {}
}

/// Tell running applications the monitor set changed.
pub async fn announce_monitor_change() {
    super::win32_display::announce_change();
}

/// Apply `layouts` to the displays Windows offers. The native set is used as it stands, so
/// there is no `selkies-*` monitor set to swap in and the call reports its success.
pub async fn replace_selkies_monitors(layouts: &Layouts, _screen_name: Option<&str>) -> bool {
    let mut layouts = layouts.clone();
    super::win32_display::apply_layout(&mut layouts, None)
}

/// Windows keeps the displays the driver offers; there is no software monitor set to clear.
pub async fn clear_selkies_monitors() {}

/// Drive the desktop into a logical-monitor layout covering `layouts`.
pub async fn apply_monitor_layout(
    layouts: &mut Layouts,
    _total_w: i32,
    _total_h: i32,
    refresh: Option<f64>,
) -> bool {
    let ok = super::win32_display::apply_layout(layouts, refresh);
    if ok {
        super::win32_display::announce_change();
    }
    ok
}
