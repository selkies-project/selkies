/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure configuration, geometry bounds, and in-process seat state for X11 MPX
//! Computer Use (`"Agent"` master seat).

use std::sync::Mutex;
use std::time::Duration;

use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, MapState};
use x11rb::rust_connection::RustConnection;

pub(crate) const AGENT_SCREEN_ATOM: &[u8] = b"_SELKIES_AGENT_SCREEN";
pub(crate) const AGENT_SEAT_STATE_ATOM: &[u8] = b"_SELKIES_AGENT_SEAT_STATE";
pub(crate) const DEFAULT_MPX_SEAT_NAME: &str = "Agent";
pub(crate) const CORE_MASTER_POINTER_ID: u16 = 2;

/// Settle after creating `"Agent"` via `XIChangeHierarchy::AddMaster` so GTK 3 (`gtk+-3.0`
/// `<= 3.24`, `gdk/x11/gdkdevicemanager-xi2.c`, `gdk/x11/gdkwindow-x11.c`) finishes processing
/// `XI_HierarchyChanged` before subsequent pointer/focus requests.
///
/// The `"Agent"` master pair is kept persistent for the X server's lifetime (never removed via
/// `XIRemoveMaster`): Qt `6.10.2` (`QTBUG-152681`, fixed in `qt/qtbase@00bdf5fabe`, `6.12`)
/// double-frees slave/XTEST `QInputDevice`s in `QXcbConnection::xi2SetupDevices()` when a
/// master is removed.
///
/// In default `PIXELFLUX_MPX_SEAT=auto` mode, `"Agent"` is enabled whenever an agent screen
/// is configured (`set_agent_screen_rect` / `--agent-screen` or `_SELKIES_AGENT_SCREEN`) on
/// any X11 server alike (with no custom X server extension dependency), and disabled when no
/// agent screen is active (unless `PIXELFLUX_MPX_SEAT=on` explicitly opts in, or
/// `PIXELFLUX_MPX_SEAT=off` forces core XTEST). Note: Chromium / Electron `< 160`
/// (`crbug.com/573208179`, fixed in `chromium@daacc04550`, `160.0.8157.0`) overwrites
/// `virtual_core_keyboard_device_` with the last `MasterKeyboard` in `XIQueryDevice`
/// (`TouchFactory::UpdateDeviceList()`), dropping Seat 0 keystrokes unless the X server orders
/// `"Agent keyboard"` last when `ClientPointer` is not `"Agent pointer"`.
pub(crate) const MPX_ADD_SETTLE: Duration = Duration::from_millis(30);

pub(crate) static AGENT_SCREEN_RECT_OVERRIDE: Mutex<Option<(i32, i32, i32, i32)>> =
    Mutex::new(None);

/// Set (or clear with `None`) an in-process agent screen rectangle `[x, y, w, h]`,
/// overriding `_SELKIES_AGENT_SCREEN` on the root window when provided by a trusted
/// in-process window manager.
pub fn set_agent_screen_rect(rect: Option<(i32, i32, i32, i32)>) {
    *AGENT_SCREEN_RECT_OVERRIDE
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = rect;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MpxSeatDevices {
    pub(crate) ptr_xtest_id: u8,
    pub(crate) kbd_xtest_id: u8,
    pub(crate) master_ptr_id: Option<u16>,
    pub(crate) master_kbd_id: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SeatTarget {
    #[default]
    Unknown,
    Agent,
    Core,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InProcessSeatState {
    pub(crate) last_acting_seat: SeatTarget,
    pub(crate) pressed_seat: SeatTarget,
    pub(crate) held_buttons: u8,
    pub(crate) orphaned_seat_checked: bool,
}

static IN_PROCESS_SEAT_STATE: Mutex<Vec<(Option<String>, InProcessSeatState)>> =
    Mutex::new(Vec::new());

pub(crate) fn with_in_process_seat_state<R>(
    display: Option<&str>,
    f: impl FnOnce(&mut InProcessSeatState) -> R,
) -> R {
    let mut table = IN_PROCESS_SEAT_STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some((_, state)) = table.iter_mut().find(|(k, _)| k.as_deref() == display) {
        return f(state);
    }
    table.push((
        display.map(ToOwned::to_owned),
        InProcessSeatState::default(),
    ));
    let idx = table.len() - 1;
    f(&mut table[idx].1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MpxSeatSwitch {
    Auto,
    On,
    Off,
}

/// Parse `PIXELFLUX_MPX_SEAT` (`auto` | `on` | `off`, also accepting `1`/`true` -> `on`
/// and `0`/`false`/`none` -> `off`; default `auto`).
pub(crate) fn resolve_mpx_seat_switch(env_seat: Option<&str>) -> MpxSeatSwitch {
    let Some(raw) = env_seat.map(str::trim).filter(|s| !s.is_empty()) else {
        return MpxSeatSwitch::Auto;
    };
    if raw.eq_ignore_ascii_case("off")
        || raw == "0"
        || raw.eq_ignore_ascii_case("false")
        || raw.eq_ignore_ascii_case("none")
    {
        return MpxSeatSwitch::Off;
    }
    if raw.eq_ignore_ascii_case("on") || raw == "1" || raw.eq_ignore_ascii_case("true") {
        return MpxSeatSwitch::On;
    }
    MpxSeatSwitch::Auto
}

pub(crate) fn select_mpx_seat_name(
    switch: MpxSeatSwitch,
    has_agent_rect: bool,
) -> Option<&'static str> {
    match switch {
        MpxSeatSwitch::Off => None,
        MpxSeatSwitch::On => Some(DEFAULT_MPX_SEAT_NAME),
        MpxSeatSwitch::Auto => has_agent_rect.then_some(DEFAULT_MPX_SEAT_NAME),
    }
}

pub(crate) fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

pub(crate) fn effective_bounds(
    agent_rect: Option<(i32, i32, i32, i32)>,
    root_size: (u16, u16),
) -> (i32, i32, i32, i32) {
    agent_rect.unwrap_or((0, 0, i32::from(root_size.0), i32::from(root_size.1)))
}

pub(crate) fn point_in_rect(x: i32, y: i32, (rx, ry, rw, rh): (i32, i32, i32, i32)) -> bool {
    rw > 0 && rh > 0 && x >= rx && y >= ry && x < rx.saturating_add(rw) && y < ry.saturating_add(rh)
}

pub(crate) fn clamp_point_to_rect(
    px: i32,
    py: i32,
    (rx, ry, rw, rh): (i32, i32, i32, i32),
) -> (i32, i32) {
    if rw <= 0 || rh <= 0 {
        return (rx, ry);
    }
    let max_x = rx.saturating_add(rw - 1);
    let max_y = ry.saturating_add(rh - 1);
    (px.clamp(rx, max_x), py.clamp(ry, max_y))
}

/// Validate `_SELKIES_AGENT_SCREEN` (`[x, y, w, h]`) against the X11 root screen's
/// `width_in_pixels` and `height_in_pixels`. Rejects negative coordinates, non-positive
/// dimensions, arithmetic overflows, or rectangles extending outside `[0..root_w, 0..root_h]`.
pub(crate) fn validate_agent_screen_rect(
    raw: [u32; 4],
    root_w: u16,
    root_h: u16,
) -> Option<(i32, i32, i32, i32)> {
    let rw = i32::from(root_w);
    let rh = i32::from(root_h);
    if rw <= 0 || rh <= 0 {
        return None;
    }
    let x = i32::try_from(raw[0]).ok()?;
    let y = i32::try_from(raw[1]).ok()?;
    let w = i32::try_from(raw[2]).ok()?;
    let h = i32::try_from(raw[3]).ok()?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let right = x.checked_add(w)?;
    let bottom = y.checked_add(h)?;
    if right > rw || bottom > rh {
        return None;
    }
    Some((x, y, w, h))
}

pub(crate) fn rect_on_agent_screen(
    win_rect: (i32, i32, i32, i32),
    agent_rect: (i32, i32, i32, i32),
) -> bool {
    let (wx, wy, ww, wh) = win_rect;
    let (ax, ay, aw, ah) = agent_rect;
    if ww <= 0 || wh <= 0 || aw <= 0 || ah <= 0 {
        return false;
    }
    let cx = wx.saturating_add(ww / 2);
    let cy = wy.saturating_add(wh / 2);
    if !point_in_rect(cx, cy, agent_rect) {
        return false;
    }
    let ix0 = wx.max(ax);
    let iy0 = wy.max(ay);
    let ix1 = wx.saturating_add(ww).min(ax.saturating_add(aw));
    let iy1 = wy.saturating_add(wh).min(ay.saturating_add(ah));
    if ix1 <= ix0 || iy1 <= iy0 {
        return false;
    }
    let inter_area = i64::from(ix1 - ix0) * i64::from(iy1 - iy0);
    let win_area = i64::from(ww) * i64::from(wh);
    inter_area.saturating_mul(2) >= win_area
}

pub(crate) fn is_valid_agent_focus_window(
    conn: &RustConnection,
    root: u32,
    win: u32,
    agent_rect: Option<(i32, i32, i32, i32)>,
) -> bool {
    if win <= 1 || win == root {
        return false;
    }
    let Some(attrs) = conn
        .get_window_attributes(win)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return false;
    };
    if attrs.map_state != MapState::VIEWABLE {
        return false;
    }
    let Some(geom) = conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    if geom.root != root || geom.width == 0 || geom.height == 0 {
        return false;
    }
    let Some(tr) = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return false;
    };
    if !tr.same_screen {
        return false;
    }
    let win_rect = (
        i32::from(tr.dst_x),
        i32::from(tr.dst_y),
        i32::from(geom.width),
        i32::from(geom.height),
    );
    agent_rect.is_none_or(|ar| rect_on_agent_screen(win_rect, ar))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpx_seat_switch_parses_auto_on_off_and_aliases() {
        assert_eq!(resolve_mpx_seat_switch(None), MpxSeatSwitch::Auto);
        assert_eq!(resolve_mpx_seat_switch(Some("   ")), MpxSeatSwitch::Auto);
        assert_eq!(resolve_mpx_seat_switch(Some("auto")), MpxSeatSwitch::Auto);
        assert_eq!(resolve_mpx_seat_switch(Some("AUTO")), MpxSeatSwitch::Auto);
        for on in ["1", "on", "ON", "true", "TRUE"] {
            assert_eq!(resolve_mpx_seat_switch(Some(on)), MpxSeatSwitch::On);
        }
        for off in ["off", "OFF", "0", "false", "FALSE", "none", "NONE"] {
            assert_eq!(resolve_mpx_seat_switch(Some(off)), MpxSeatSwitch::Off);
        }

        assert_eq!(select_mpx_seat_name(MpxSeatSwitch::Auto, false), None);
        assert_eq!(
            select_mpx_seat_name(MpxSeatSwitch::Auto, true),
            Some(DEFAULT_MPX_SEAT_NAME)
        );
        assert_eq!(select_mpx_seat_name(MpxSeatSwitch::Off, true), None);
        assert_eq!(
            select_mpx_seat_name(MpxSeatSwitch::On, false),
            Some(DEFAULT_MPX_SEAT_NAME)
        );
    }

    #[test]
    fn agent_screen_rect_validation_rejects_negative_empty_and_overflowing_rects() {
        assert_eq!(
            validate_agent_screen_rect([1928, 1088, 1920, 1080], 4096, 2400),
            Some((1928, 1088, 1920, 1080))
        );
        assert_eq!(
            validate_agent_screen_rect([0, 0, 1920, 1080], 1920, 1080),
            Some((0, 0, 1920, 1080))
        );
        assert_eq!(
            validate_agent_screen_rect([0, 0, 0, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([0, 0, 1920, 0], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([(-10_i32) as u32, 0, 1920, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([0, (-1_i32) as u32, 1920, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([3000, 1088, 1920, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([1928, 1500, 1920, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_rect([u32::MAX, 0, 100, 100], 4096, 2400),
            None
        );
    }

    #[test]
    fn point_in_rect_and_clamp_enforce_half_open_bounds() {
        let r = (1920, 0, 1920, 1080);
        assert!(point_in_rect(1920, 0, r));
        assert!(point_in_rect(3839, 1079, r));
        assert!(!point_in_rect(1919, 0, r));
        assert!(!point_in_rect(3840, 0, r));
        assert!(!point_in_rect(1920, 1080, r));
        assert!(!point_in_rect(0, 0, (0, 0, 0, 100)));

        assert_eq!(clamp_point_to_rect(0, 0, r), (1920, 0));
        assert_eq!(clamp_point_to_rect(5000, 2000, r), (3839, 1079));
        assert_eq!(clamp_point_to_rect(2500, 500, r), (2500, 500));
    }

    #[test]
    fn rect_on_agent_screen_requires_center_and_majority_area() {
        let ar = (1928, 1088, 1920, 1080);
        assert!(rect_on_agent_screen((2004, 1180, 492, 366), ar));
        assert!(rect_on_agent_screen((2600, 1150, 400, 300), ar));
        assert!(!rect_on_agent_screen((50, 50, 400, 300), ar));
        assert!(!rect_on_agent_screen((0, 0, 4096, 2400), ar));
    }
}
