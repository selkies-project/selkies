/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! XInput2 MPX `"Agent"` master seat discovery, creation, keymap synchronization,
//! validated `_SELKIES_AGENT_SEAT_STATE` persistence, geometry bounds, and in-process seat
//! state for X11 Computer Use.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xinput::{self, ConnectionExt as XinputExt};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as XprotoExt, KeyButMask, MOTION_NOTIFY_EVENT, MapState, PropMode,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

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
/// (`crbug.com/573208179`, fixed in `chromium@daacc04550`, `160.0.8157.0`) keeps only the last
/// `MasterKeyboard` of `XIQueryDevice` (`TouchFactory::UpdateDeviceList()`) and drops the keys of
/// every other one, the user's, from the time the seat exists.
pub(crate) const MPX_ADD_SETTLE: Duration = Duration::from_millis(30);

/// What the process that hosts Computer Use says of its agent screen: the outer `None` until it
/// says anything, the inner one where it has no agent screen.
pub(crate) type HostAgentScreen = Option<Option<(i32, i32, i32, i32)>>;

static HOST_AGENT_SCREEN: Mutex<HostAgentScreen> = Mutex::new(None);

/// The agent screen `(x, y, w, h)` of the process that hosts Computer Use, or that it has none.
/// From then on `_SELKIES_AGENT_SCREEN` on the root window, which any program of the display can
/// write, is not read.
pub fn set_agent_screen_rect(rect: Option<(i32, i32, i32, i32)>) {
    *HOST_AGENT_SCREEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(rect);
}

/// The word of [`set_agent_screen_rect`].
pub(crate) fn host_agent_screen() -> HostAgentScreen {
    *HOST_AGENT_SCREEN.lock().unwrap_or_else(|p| p.into_inner())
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

/// A keyboard's keymap and modifier map as the server tells them: keysyms per keycode, keysyms,
/// and modifier keycodes.
type Keymap = (u8, Vec<u32>, Vec<u8>);

#[derive(Clone, Debug, Default)]
pub(crate) struct InProcessSeatState {
    pub(crate) last_acting_seat: SeatTarget,
    pub(crate) pressed_seat: SeatTarget,
    pub(crate) held_buttons: u8,
    pub(crate) orphaned_seat_checked: bool,
    /// The keymaps of both keyboards after the last copy, the user's first.
    copied_keymaps: Option<(Keymap, Keymap)>,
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

/// The environment variable that chooses whether Computer Use has a seat of its own.
pub(crate) const MPX_SEAT_ENV: &str = "PIXELFLUX_MPX_SEAT";

/// Whether `PIXELFLUX_MPX_SEAT` turns the agent's seat off, so that Computer Use acts with the
/// user's pointer and keyboard on the agent screen too.
pub fn agent_seat_off() -> bool {
    resolve_mpx_seat_switch(std::env::var(MPX_SEAT_ENV).ok().as_deref()) == MpxSeatSwitch::Off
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

/// Whether `win` belongs to the window manager's own connection: a menu, a switcher, or a frame.
/// With `ClientPointer` set to `"Agent pointer"`, a manager that focuses with core
/// `XSetInputFocus` would give every window the user clicks to `"Agent keyboard"`.
fn is_window_manager_window(conn: &RustConnection, root: u32, win: u32) -> bool {
    let check = conn
        .intern_atom(true, b"_NET_SUPPORTING_WM_CHECK")
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|a| a.atom != x11rb::NONE)
        .and_then(|a| {
            conn.get_property(false, root, a.atom, AtomEnum::WINDOW, 0, 1)
                .ok()?
                .reply()
                .ok()
        })
        .and_then(|r| r.value32()?.next());
    let client = !conn.setup().resource_id_mask;
    check.is_some_and(|w| w & client == win & client)
}

/// Whether `"Agent keyboard"` may have `win` and its program `"Agent pointer"`: a viewable window
/// of a program, not of the window manager, on the agent screen.
pub(crate) fn is_valid_agent_focus_window(
    conn: &RustConnection,
    root: u32,
    win: u32,
    agent_rect: Option<(i32, i32, i32, i32)>,
) -> bool {
    if win <= 1 || win == root || is_window_manager_window(conn, root, win) {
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

/// RAII server grab release: the grab is dropped (and the request flushed) on every exit
/// path, early error returns and panics included — a leaked server grab freezes every
/// client on the display.
pub(crate) struct ServerGrabGuard<'a> {
    pub(crate) conn: &'a RustConnection,
}

impl Drop for ServerGrabGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_server().map(|c| c.ignore_error());
        let _ = self.conn.flush();
    }
}

pub(crate) fn reconcile_in_process_seat_state(
    conn: &RustConnection,
    root: u32,
    display: Option<&str>,
) {
    let (held_buttons, pressed_seat) =
        with_in_process_seat_state(display, |s| (s.held_buttons, s.pressed_seat));
    if held_buttons == 0 {
        return;
    }
    match pressed_seat {
        SeatTarget::Agent => {
            let Some(mpx) = probe_existing_mpx_seat(conn, DEFAULT_MPX_SEAT_NAME) else {
                with_in_process_seat_state(display, |s| {
                    *s = InProcessSeatState::default();
                });
                return;
            };
            let still_held = mpx.master_ptr_id.is_some_and(|ptr_id| {
                conn.xinput_xi_query_pointer(root, ptr_id)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.buttons.iter().any(|&b| b != 0))
            });
            if !still_held {
                with_in_process_seat_state(display, |s| {
                    s.held_buttons = 0;
                    s.pressed_seat = SeatTarget::Unknown;
                });
            }
        }
        SeatTarget::Core => {
            let button_mask = u16::from(KeyButMask::BUTTON1)
                | u16::from(KeyButMask::BUTTON2)
                | u16::from(KeyButMask::BUTTON3)
                | u16::from(KeyButMask::BUTTON4)
                | u16::from(KeyButMask::BUTTON5);
            let still_held = conn
                .query_pointer(root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| (u16::from(r.mask) & button_mask) != 0);
            if !still_held {
                with_in_process_seat_state(display, |s| {
                    s.held_buttons = 0;
                    s.pressed_seat = SeatTarget::Unknown;
                });
            }
        }
        SeatTarget::Unknown => {
            with_in_process_seat_state(display, |s| {
                s.held_buttons = 0;
            });
        }
    }
}

pub(crate) fn trim_device_name(name: &[u8]) -> &[u8] {
    let end = name.iter().rposition(|&b| b != 0).map_or(0, |idx| idx + 1);
    &name[..end]
}

pub(crate) fn find_mpx_devices_in_list(
    devices: &[xinput::XIDeviceInfo],
    seat: &str,
) -> Option<MpxSeatDevices> {
    let master_ptr_name = format!("{seat} pointer");
    let master_kbd_name = format!("{seat} keyboard");
    let xtest_ptr_name = format!("{seat} XTEST pointer");
    let xtest_kbd_name = format!("{seat} XTEST keyboard");

    let master_ptr_id = devices
        .iter()
        .filter(|d| {
            d.type_ == xinput::DeviceType::MASTER_POINTER
                && trim_device_name(&d.name) == master_ptr_name.as_bytes()
        })
        .map(|d| d.deviceid)
        .min()?;
    let master_kbd_id = devices
        .iter()
        .filter(|d| {
            d.type_ == xinput::DeviceType::MASTER_KEYBOARD
                && trim_device_name(&d.name) == master_kbd_name.as_bytes()
        })
        .map(|d| d.deviceid)
        .min()?;

    let ptr_xtest_id = devices
        .iter()
        .filter(|d| {
            d.type_ == xinput::DeviceType::SLAVE_POINTER
                && trim_device_name(&d.name) == xtest_ptr_name.as_bytes()
        })
        .min_by_key(|d| (d.attachment != master_ptr_id, d.deviceid))
        .and_then(|d| u8::try_from(d.deviceid).ok())
        .filter(|&id| id != 0)?;

    let kbd_xtest_id = devices
        .iter()
        .filter(|d| {
            d.type_ == xinput::DeviceType::SLAVE_KEYBOARD
                && trim_device_name(&d.name) == xtest_kbd_name.as_bytes()
        })
        .min_by_key(|d| (d.attachment != master_kbd_id, d.deviceid))
        .and_then(|d| u8::try_from(d.deviceid).ok())
        .filter(|&id| id != 0)?;

    Some(MpxSeatDevices {
        ptr_xtest_id,
        kbd_xtest_id,
        master_ptr_id: Some(master_ptr_id),
        master_kbd_id: Some(master_kbd_id),
    })
}

/// The agent screen within the root window: the one `host` names, or the root window's property
/// where no host said anything.
pub(crate) fn read_agent_screen_rect(
    host: HostAgentScreen,
    conn: &RustConnection,
    root: u32,
    root_w: u16,
    root_h: u16,
) -> Option<(i32, i32, i32, i32)> {
    if let Some(said) = host {
        let (x, y, w, h) = said?;
        let raw = [x, y, w, h].map(|v| u32::try_from(v).ok());
        return validate_agent_screen_rect([raw[0]?, raw[1]?, raw[2]?, raw[3]?], root_w, root_h);
    }
    let atom = conn
        .intern_atom(true, AGENT_SCREEN_ATOM)
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == x11rb::NONE {
        return None;
    }
    let prop = conn
        .get_property(false, root, atom, AtomEnum::CARDINAL, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    if prop.type_ != u32::from(AtomEnum::CARDINAL) {
        return None;
    }
    let mut vals = prop.value32()?;
    let raw = [vals.next()?, vals.next()?, vals.next()?, vals.next()?];
    validate_agent_screen_rect(raw, root_w, root_h)
}

pub(crate) fn read_raw_agent_seat_state(
    conn: &RustConnection,
    root: u32,
) -> Option<(u32, i32, i32)> {
    let atom = conn
        .intern_atom(true, AGENT_SEAT_STATE_ATOM)
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == x11rb::NONE {
        return None;
    }
    let prop = conn
        .get_property(false, root, atom, AtomEnum::CARDINAL, 0, 3)
        .ok()?
        .reply()
        .ok()?;
    if prop.type_ != u32::from(AtomEnum::CARDINAL) {
        return None;
    }
    let mut vals = prop.value32()?;
    let focus_win = vals.next()?;
    let px = vals.next()? as i32;
    let py = vals.next()? as i32;
    Some((focus_win, px, py))
}

/// Read and validate `_SELKIES_AGENT_SEAT_STATE` (`[focus_win, ptr_x, ptr_y]`): clamps
/// `(ptr_x, ptr_y)` into `agent_rect` (or root screen bounds) and clears `focus_win` to `0`
/// unless it is a real viewable window whose geometry lies on the agent screen.
pub(crate) fn read_validated_agent_seat_state(
    conn: &RustConnection,
    root: u32,
    agent_rect: Option<(i32, i32, i32, i32)>,
    root_size: (u16, u16),
) -> Option<(u32, i32, i32)> {
    let (raw_win, raw_x, raw_y) = read_raw_agent_seat_state(conn, root)?;
    let bounds = effective_bounds(agent_rect, root_size);
    let (px, py) = clamp_point_to_rect(raw_x, raw_y, bounds);
    let focus_win = if is_valid_agent_focus_window(conn, root, raw_win, agent_rect) {
        raw_win
    } else {
        0
    };
    Some((focus_win, px, py))
}

pub(crate) fn write_agent_seat_state(
    conn: &RustConnection,
    root: u32,
    mpx: MpxSeatDevices,
    fallback: Option<(u32, i32, i32)>,
    agent_rect: Option<(i32, i32, i32, i32)>,
    root_size: (u16, u16),
) {
    let Ok(atom_cookie) = conn.intern_atom(false, AGENT_SEAT_STATE_ATOM) else {
        return;
    };
    let Ok(atom_reply) = atom_cookie.reply() else {
        return;
    };
    let live_focus = mpx
        .master_kbd_id
        .and_then(|kbd| conn.xinput_xi_get_focus(kbd).ok()?.reply().ok())
        .map(|r| r.focus);
    let live_ptr = mpx
        .master_ptr_id
        .and_then(|ptr| conn.xinput_xi_query_pointer(root, ptr).ok()?.reply().ok())
        .map(|r| (r.root_x >> 16, r.root_y >> 16));
    if live_ptr.is_none() && fallback.is_none() {
        return;
    }
    let bounds = effective_bounds(agent_rect, root_size);
    let focus_win = live_focus
        .filter(|&w| is_valid_agent_focus_window(conn, root, w, agent_rect))
        .or_else(|| {
            fallback
                .map(|f| f.0)
                .filter(|&w| is_valid_agent_focus_window(conn, root, w, agent_rect))
        })
        .unwrap_or(0);
    let (raw_x, raw_y) = live_ptr
        .or_else(|| fallback.map(|f| (f.1, f.2)))
        .unwrap_or((bounds.0, bounds.1));
    let (px, py) = clamp_point_to_rect(raw_x, raw_y, bounds);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        root,
        atom_reply.atom,
        AtomEnum::CARDINAL,
        &[focus_win, px.max(0) as u32, py.max(0) as u32],
    );
    let _ = conn.flush();
}

/// Warp `"Agent pointer"` directly in root coordinates using `XIWarpPointer`.
///
/// GTK 3 (`gtk+-3.0 <= 3.24`, `gdk/x11/gdkdevice-xi2.c`, `GdkX11DeviceManagerXI2`) requires
/// `send_core: true` on `XIChangeHierarchy::AddMaster` and `XIWarpPointer` on `"Agent pointer"`
/// so per-master cursor position and XI2 crossing/button state stay coherent without moving
/// Seat 0's `Virtual core pointer`.
pub(crate) fn warp_mpx_pointer(
    conn: &RustConnection,
    root: u32,
    master_ptr_id: u16,
    x: i32,
    y: i32,
) {
    let fp_x = i32::from(clamp_i16(x)) << 16;
    let fp_y = i32::from(clamp_i16(y)) << 16;
    let _ = conn
        .xinput_xi_warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, fp_x, fp_y, master_ptr_id)
        .map(|c| c.ignore_error());
}

pub(crate) fn probe_existing_mpx_seat(conn: &RustConnection, seat: &str) -> Option<MpxSeatDevices> {
    conn.extension_information(xinput::X11_EXTENSION_NAME)
        .ok()??;
    let ver = conn.xinput_xi_query_version(2, 0).ok()?.reply().ok()?;
    if ver.major_version < 2 {
        return None;
    }
    let infos = conn
        .xinput_xi_query_device(xinput::Device::ALL)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.infos)?;
    find_mpx_devices_in_list(&infos, seat)
}

/// Give `"Agent keyboard"` the keymap and the modifier map of `Virtual core keyboard`, unless both
/// keyboards are as the last copy left them: every change is announced to all programs on the
/// display, and they read their keymap again. The two maps are not compared with each other, as the
/// server tells a layout of several levels differently once it was written back.
fn copy_core_keymap_to_mpx_keyboard(
    conn: &RustConnection,
    display: Option<&str>,
    master_ptr_id: u16,
) {
    let setup = conn.setup();
    let (lo, hi) = (setup.min_keycode, setup.max_keycode);
    let count = hi - lo + 1;
    let select = |pointer: u16| {
        let _ = conn
            .xinput_xi_set_client_pointer(x11rb::NONE, pointer)
            .map(|c| c.ignore_error());
    };
    let keymap = |pointer: u16| -> Option<Keymap> {
        select(pointer);
        let keys = conn.get_keyboard_mapping(lo, count).ok()?;
        let modifiers = conn.get_modifier_mapping().ok()?;
        let (keys, modifiers) = (keys.reply().ok()?, modifiers.reply().ok()?);
        (keys.keysyms_per_keycode > 0).then_some((
            keys.keysyms_per_keycode,
            keys.keysyms,
            modifiers.keycodes,
        ))
    };
    let copied = with_in_process_seat_state(display, |s| s.copied_keymaps.take());
    if let Some(core) = keymap(CORE_MASTER_POINTER_ID) {
        let now = keymap(master_ptr_id).map(|agent| (core.clone(), agent));
        let left = if now.is_none() || now != copied {
            let _ = conn
                .change_keyboard_mapping(count, lo, core.0, &core.1)
                .map(|c| c.ignore_error());
            let _ = conn
                .set_modifier_mapping(&core.2)
                .map(|c| c.discard_reply_and_errors());
            keymap(master_ptr_id).map(|agent| (core, agent))
        } else {
            now
        };
        with_in_process_seat_state(display, |s| s.copied_keymaps = left);
    }
    select(CORE_MASTER_POINTER_ID);
}

/// Lazily locate/adopt or create the persistent `"Agent"` MPX master pair (`Agent pointer` +
/// `Agent keyboard`, `send_core: true`). When adopting an existing pair, syncs the keymap and
/// modifier map from `Virtual core keyboard` in place without disturbing its live pointer
/// position or focus. When creating a new pair, copies the core keymap/modmap and restores
/// `[focus_win, ptr_x, ptr_y]` from validated `_SELKIES_AGENT_SEAT_STATE` (or centers in
/// `agent_rect`).
///
/// GTK 3 (`gtk+-3.0 <= 3.24`, `gdk/x11/gdkdevicemanager-xi2.c`, `gdk/x11/gdkwindow-x11.c`)
/// requires `send_core: true` on `XIChangeHierarchy::AddMaster` and `XIWarpPointer` on
/// `"Agent pointer"` so per-master cursor position and XI2 crossing/button state stay coherent
/// without moving Seat 0's cursor. Creation runs under a server grab to prevent duplicate
/// `"Agent"` pairs, and initial positioning uses `XIWarpPointer` (after releasing the grab so
/// clients can process `XI_HierarchyChanged`) because an immediate `XTestFakeInput` motion
/// right after `AddMaster` can still warp `Virtual core pointer` on Xorg/XLibre.
pub(crate) fn negotiate_mpx_seat(
    conn: &RustConnection,
    display: Option<&str>,
    root: u32,
    seat: &str,
    agent_rect: Option<(i32, i32, i32, i32)>,
    root_size: (u16, u16),
) -> Option<(MpxSeatDevices, bool)> {
    conn.extension_information(xinput::X11_EXTENSION_NAME)
        .ok()??;
    let ver = conn.xinput_xi_query_version(2, 0).ok()?.reply().ok()?;
    if ver.major_version < 2 {
        return None;
    }
    let query_all = || {
        conn.xinput_xi_query_device(xinput::Device::ALL)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.infos)
    };
    let infos = query_all()?;
    if let Some(found) = find_mpx_devices_in_list(&infos, seat) {
        if let Some(master_ptr_id) = found.master_ptr_id {
            copy_core_keymap_to_mpx_keyboard(conn, display, master_ptr_id);
        }
        return Some((found, false));
    }

    let saved_state = read_validated_agent_seat_state(conn, root, agent_rect, root_size);
    let (created, adopted) = {
        conn.grab_server().ok()?;
        let _guard = ServerGrabGuard { conn };
        let infos = query_all()?;
        if let Some(found) = find_mpx_devices_in_list(&infos, seat) {
            if let Some(master_ptr_id) = found.master_ptr_id {
                copy_core_keymap_to_mpx_keyboard(conn, display, master_ptr_id);
            }
            (found, true)
        } else {
            let name_bytes = seat.as_bytes().to_vec();
            let len = 2u16.checked_add(u16::try_from(name_bytes.len().div_ceil(4)).ok()?)?;
            let add_master = xinput::HierarchyChange {
                len,
                data: xinput::HierarchyChangeData::AddMaster(
                    xinput::HierarchyChangeDataAddMaster {
                        send_core: true,
                        enable: true,
                        name: name_bytes,
                    },
                ),
            };
            conn.xinput_xi_change_hierarchy(&[add_master])
                .ok()?
                .check()
                .ok()?;
            let infos = query_all()?;
            let created = find_mpx_devices_in_list(&infos, seat)?;
            if let Some(master_ptr_id) = created.master_ptr_id {
                copy_core_keymap_to_mpx_keyboard(conn, display, master_ptr_id);
            }
            (created, false)
        }
    };
    if adopted {
        return Some((created, false));
    }

    let init_pos = saved_state
        .map(|(_, px, py)| (px, py))
        .or_else(|| agent_rect.map(|(ax, ay, aw, ah)| (ax + aw / 2, ay + ah / 2)));
    if let Some((px, py)) = init_pos {
        if let Some(master_ptr_id) = created.master_ptr_id {
            warp_mpx_pointer(conn, root, master_ptr_id, px, py);
        } else {
            let px_i16 = clamp_i16(px);
            let py_i16 = clamp_i16(py);
            let _ = conn
                .xtest_fake_input(
                    MOTION_NOTIFY_EVENT,
                    0,
                    x11rb::CURRENT_TIME,
                    root,
                    px_i16,
                    py_i16,
                    created.ptr_xtest_id,
                )
                .map(|c| c.ignore_error());
        }
    }
    if let (Some((focus_win, _, _)), Some(master_kbd_id)) = (saved_state, created.master_kbd_id)
        && is_valid_agent_focus_window(conn, root, focus_win, agent_rect)
    {
        if let Some(master_ptr_id) = created.master_ptr_id {
            let _ = conn
                .xinput_xi_set_client_pointer(focus_win, master_ptr_id)
                .map(|c| c.ignore_error());
        }
        let _ = conn
            .xinput_xi_set_focus(focus_win, x11rb::CURRENT_TIME, master_kbd_id)
            .map(|c| c.ignore_error());
    }
    let _ = conn.flush();
    thread::sleep(MPX_ADD_SETTLE);
    Some((created, true))
}

fn has_wm_state(conn: &RustConnection, window: u32, wm_state_atom: u32) -> bool {
    if wm_state_atom == x11rb::NONE || window == x11rb::NONE {
        return false;
    }
    conn.get_property(false, window, wm_state_atom, AtomEnum::ANY, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.type_ != x11rb::NONE)
}

pub(crate) fn is_same_or_descendant(
    conn: &RustConnection,
    root: u32,
    ancestor: u32,
    mut window: u32,
) -> bool {
    if window == 0 || window == 1 || ancestor == 0 {
        return false;
    }
    for _ in 0..16 {
        if window == ancestor {
            return true;
        }
        if window == root {
            return false;
        }
        let Some(tree) = conn.query_tree(window).ok().and_then(|c| c.reply().ok()) else {
            return false;
        };
        if tree.parent == 0 || tree.parent == window {
            return false;
        }
        window = tree.parent;
    }
    false
}

/// Locate the top-level client window under `master_ptr_id` along with its root `(x, y)`
/// coordinates. Descends reparenting WM frames by looking for `WM_STATE`, falling back
/// to the direct mapped root child on unmanaged Xvfb displays.
pub(crate) fn client_window_under_pointer(
    conn: &RustConnection,
    root: u32,
    master_ptr_id: u16,
) -> Option<(i32, i32, u32)> {
    let ptr = conn
        .xinput_xi_query_pointer(root, master_ptr_id)
        .ok()?
        .reply()
        .ok()?;
    let rx = ptr.root_x >> 16;
    let ry = ptr.root_y >> 16;
    let top = ptr.child;
    if top == x11rb::NONE {
        return None;
    }
    let wm_state_atom = conn
        .intern_atom(true, b"WM_STATE")
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or(x11rb::NONE, |r| r.atom);
    if has_wm_state(conn, top, wm_state_atom) {
        return Some((rx, ry, top));
    }
    let rx_i16 = clamp_i16(rx);
    let ry_i16 = clamp_i16(ry);
    let mut cur = top;
    for _ in 0..8 {
        let Some(tr) = conn
            .translate_coordinates(root, cur, rx_i16, ry_i16)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            break;
        };
        if tr.child == x11rb::NONE {
            break;
        }
        if has_wm_state(conn, tr.child, wm_state_atom) {
            return Some((rx, ry, tr.child));
        }
        cur = tr.child;
    }
    if wm_state_atom != x11rb::NONE
        && let Some(tree) = conn.query_tree(top).ok().and_then(|c| c.reply().ok())
    {
        for &child in &tree.children {
            if has_wm_state(conn, child, wm_state_atom) {
                return Some((rx, ry, child));
            }
        }
        for &child in &tree.children {
            if let Some(sub) = conn.query_tree(child).ok().and_then(|c| c.reply().ok()) {
                for &grand in &sub.children {
                    if has_wm_state(conn, grand, wm_state_atom) {
                        return Some((rx, ry, grand));
                    }
                }
            }
        }
    }
    Some((rx, ry, top))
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

    #[test]
    fn device_matcher_picks_attached_xtest_slaves() {
        let dev = |id: u16, type_: xinput::DeviceType, attachment: u16, name: &[u8]| {
            xinput::XIDeviceInfo {
                deviceid: id,
                type_,
                attachment,
                enabled: true,
                name: name.to_vec(),
                classes: Vec::new(),
            }
        };
        let list = vec![
            dev(
                2,
                xinput::DeviceType::MASTER_POINTER,
                3,
                b"Virtual core pointer",
            ),
            dev(
                3,
                xinput::DeviceType::MASTER_KEYBOARD,
                2,
                b"Virtual core keyboard",
            ),
            dev(
                4,
                xinput::DeviceType::SLAVE_POINTER,
                2,
                b"Virtual core XTEST pointer",
            ),
            dev(
                5,
                xinput::DeviceType::SLAVE_KEYBOARD,
                3,
                b"Virtual core XTEST keyboard",
            ),
            dev(
                10,
                xinput::DeviceType::MASTER_POINTER,
                11,
                b"Agent pointer\0",
            ),
            dev(
                11,
                xinput::DeviceType::MASTER_KEYBOARD,
                10,
                b"Agent keyboard",
            ),
            dev(
                12,
                xinput::DeviceType::SLAVE_POINTER,
                10,
                b"Agent XTEST pointer",
            ),
            dev(
                13,
                xinput::DeviceType::SLAVE_KEYBOARD,
                11,
                b"Agent XTEST keyboard",
            ),
        ];
        assert_eq!(
            find_mpx_devices_in_list(&list, "Agent"),
            Some(MpxSeatDevices {
                ptr_xtest_id: 12,
                kbd_xtest_id: 13,
                master_ptr_id: Some(10),
                master_kbd_id: Some(11),
            })
        );
        assert_eq!(find_mpx_devices_in_list(&list, "Missing"), None);
    }
}
