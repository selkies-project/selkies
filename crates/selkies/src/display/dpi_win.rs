/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display-density names on Windows, whose desktop has a density of its own for each monitor. Its
//! user sets it in the display settings, and no interface of Windows lets a program do so for a
//! running desktop, so what is asked for here is refused and what is told is the desktop's own.

/// The density in effect: the primary monitor's at the user's sign-in.
pub fn applied_dpi() -> Option<i32> {
    // SAFETY: takes no arguments and returns a plain number.
    unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }
        .try_into()
        .ok()
        .filter(|dpi| *dpi > 0)
}

/// The desktop's own density, which nothing here changes.
pub async fn desktop_dpi() -> Option<i32> {
    applied_dpi()
}

/// The density at startup, `configured` where Windows tells none.
pub async fn restore_dpi(configured: i32, locked: bool) -> i32 {
    if locked {
        log::warn!(
            target: "display",
            "scaling_dpi has no effect on Windows: set the scale of the monitor in the display settings."
        );
    }
    applied_dpi().unwrap_or(configured)
}

/// Refused: the scale of a monitor is its user's.
pub async fn set_dpi(_dpi: i32) -> bool {
    false
}

/// The cursor size is a Windows accessibility setting; the session does not change it.
pub async fn set_cursor_size(_size: i32) -> bool {
    false
}
