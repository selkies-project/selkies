/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display-density names. On Windows the density the session asked for is recorded and
//! reported back; the desktop's own DPI comes from Win32. Windows sets DPI per monitor in the
//! display settings, so `set_dpi` records the session's value rather than changing the
//! system-wide setting behind the user's back.

/// The density the last `set_dpi` gave the session, or `None` before the first.
#[cfg(target_os = "windows")]
pub fn applied_dpi() -> Option<i32> {
    super::win32_display::applied_dpi()
}

#[cfg(not(target_os = "windows"))]
pub fn applied_dpi() -> Option<i32> {
    None
}

/// The desktop's density before this session applied one: Win32's system DPI where it can be
/// read, else the configured value the caller falls back to.
#[cfg(target_os = "windows")]
pub async fn desktop_dpi() -> Option<i32> {
    unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }
        .try_into()
        .ok()
}

#[cfg(not(target_os = "windows"))]
pub async fn desktop_dpi() -> Option<i32> {
    None
}

/// Settle the session's density at startup and return the one in effect.
#[cfg(target_os = "windows")]
pub async fn restore_dpi(configured: i32, _locked: bool) -> i32 {
    if configured > 0 {
        super::win32_display::note_dpi(configured);
        configured
    } else {
        desktop_dpi().await.unwrap_or(configured)
    }
}

#[cfg(not(target_os = "windows"))]
pub async fn restore_dpi(configured: i32, _locked: bool) -> i32 {
    configured
}

/// Record the session's density. Windows does not change the user's system DPI from here.
#[cfg(target_os = "windows")]
pub async fn set_dpi(dpi: i32) -> bool {
    if dpi <= 0 {
        return false;
    }
    super::win32_display::note_dpi(dpi);
    true
}

#[cfg(not(target_os = "windows"))]
pub async fn set_dpi(_dpi: i32) -> bool {
    false
}

/// The cursor size is a Windows accessibility setting; the session does not change it.
pub async fn set_cursor_size(_size: i32) -> bool {
    false
}
