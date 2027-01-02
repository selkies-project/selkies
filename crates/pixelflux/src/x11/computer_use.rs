/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! X11 backend for the Computer Use actions: XTEST injection and one-shot root screenshots
//! over a private x11rb connection, so the agent can drive an X session with no active capture
//! and no shared state with any streaming capture thread (the X server itself serializes).
//!
//! Keysyms the active layout cannot produce (after base+AltGr resolution, which stays the
//! preferred path) are typed through a transient remap: under `XGrabServer` the keymap is
//! re-fetched, the needed keysyms are bound onto all-NoSymbol spare keycodes with ONE
//! `XChangeKeyboardMapping`, and the key sequence is injected; after a settle window (which
//! lets the focused client re-fetch the bound map — see `type_with_transient_binds`) one
//! conditional `XChangeKeyboardMapping` under a second grab puts the spares back — two
//! MappingNotify broadcasts per action. This coexists with a selkies session's own
//! spare-keycode overlay allocator on the same server: spares here are chosen DESCENDING
//! from the top of the keycode range while selkies allocates ASCENDING, each grab re-fetches
//! the keymap so every binding selkies already made is respected, the restore clears only
//! keycodes still carrying our content, and selkies' foreign-change invalidation (fired by
//! each MappingNotify) is self-healing because its held keys live on BOUND (non-NoSymbol)
//! keycodes an all-NoSymbol spare can never steal.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xfixes::ConnectionExt as XfixesExt;
use x11rb::protocol::xinput::ConnectionExt as XinputExt;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as XprotoExt, ImageFormat,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

use super::mpx_seat::{
    CORE_MASTER_POINTER_ID, DEFAULT_MPX_SEAT_NAME, MPX_SEAT_ENV, MpxSeatDevices, SeatTarget,
    ServerGrabGuard, clamp_i16, client_window_under_pointer, host_agent_screen,
    is_same_or_descendant, is_valid_agent_focus_window, negotiate_mpx_seat, point_in_rect,
    probe_existing_mpx_seat, read_agent_screen_rect, read_validated_agent_seat_state,
    reconcile_in_process_seat_state, resolve_mpx_seat_switch, select_mpx_seat_name,
    warp_mpx_pointer, with_in_process_seat_state, write_agent_seat_state,
};
pub use super::mpx_seat::{agent_seat_off, set_agent_screen_rect};
use crate::computer_use::{CuBackend, CuButton, encode_png_rgba};

/// One wheel "click" of scroll per unit of CU `scroll_amount`, capped so a hostile amount
/// cannot flood the server with press/release pairs.
const MAX_SCROLL_CLICKS: i32 = 100;

const KEYSYM_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const KEYSYM_MODE_SWITCH: u32 = 0xff7e;

/// Reverse view of the server's current keymap.
struct ServerKeymap {
    /// keysym -> (keycode, shift level); level bit 0 = Shift, bit 1 = AltGr, lowest
    /// level wins across ALL keys so a keysym reachable unshifted never resolves to a
    /// modified position.
    by_sym: HashMap<u32, (u32, u32)>,
    /// Keycode carrying `ISO_Level3_Shift` (or, failing that, `Mode_switch`) in the core
    /// map — the key synthesized around AltGr-level hits. 0 when the layout has neither,
    /// in which case no AltGr levels are offered at all.
    altgr_keycode: u32,
}

pub struct CuX11Backend {
    conn: RustConnection,
    root: u32,
    root_size: (u16, u16),
    has_xfixes: bool,
    display_name: Option<String>,
    mpx_seat_name: Option<String>,
    mpx_devices: Cell<MpxSeatDevices>,
    seat_target: Cell<SeatTarget>,
    conn_client_ptr: Cell<u16>,
    agent_rect: Option<(i32, i32, i32, i32)>,
    /// Latches once MPX keyboard focus has been verified during a typing burst on this
    /// connection, cleared whenever pointer motion or a button press could change the target.
    mpx_focus_checked: Cell<bool>,
    /// Reverse map of the SERVER keymap, built lazily from `GetKeyboardMapping` and kept
    /// for this backend's lifetime — one request (the backend is per-request), so a
    /// `setxkbmap` switch is seen by the next request.
    reverse_keymap: RefCell<Option<ServerKeymap>>,
}

static X11_WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);
static X11_WATCHER_LOCK: Mutex<()> = Mutex::new(());

/// Ensures a background X11 `DAMAGE` watcher is subscribed to the root window so
/// [`crate::screen_change::global`] advances on every significant visual change even when no
/// capture stream is running (or when DRI3/NvFBC/shared-framebuffer capture is active).
///
/// Waits briefly for the watcher's initial `damage_create` handshake to complete on first
/// start so a change landing immediately after the calling action is never missed. If the X
/// connection closes (for example on X server restart), the thread clears the running flag so
/// the next call re-subscribes.
pub(crate) fn ensure_x11_change_watcher() {
    if X11_WATCHER_RUNNING.load(Ordering::Acquire) {
        return;
    }
    let _guard = X11_WATCHER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if X11_WATCHER_RUNNING.load(Ordering::Acquire) {
        return;
    }
    let (ready_tx, ready_rx) = mpsc::channel::<bool>();
    let spawned = thread::Builder::new()
        .name("pf-x11-damage".into())
        .spawn(move || {
            let Ok((conn, screen_num)) = x11rb::connect(None) else {
                let _ = ready_tx.send(false);
                return;
            };
            let screen = &conn.setup().roots[screen_num];
            let root = screen.root;
            let root_rect = crate::screen_change::ChangeRect {
                x: 0,
                y: 0,
                width: u32::from(screen.width_in_pixels),
                height: u32::from(screen.height_in_pixels),
            };
            let Some(damage) = super::RootDamage::create(&conn, root) else {
                let _ = ready_tx.send(false);
                return;
            };
            // The server reports the whole root damaged as the watch is created, which is no change.
            let _ = damage.take_reported(&conn);
            let _ = conn.flush();
            X11_WATCHER_RUNNING.store(true, Ordering::Release);
            let _ = ready_tx.send(true);

            loop {
                // A report read while the connection waited for a reply sits in x11rb's queue,
                // where the socket's readiness cannot show it, and the server sends no other
                // until it is taken.
                if !damage.reported_anew(&conn) && !super::readable(&conn, Duration::from_secs(5)) {
                    // Check liveness on idle ticks so a dead display clears the flag.
                    if conn
                        .get_input_focus()
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .is_none()
                    {
                        break;
                    }
                    continue;
                }
                match damage.take_reported(&conn) {
                    Some(rects) if !rects.is_empty() => {
                        let converted: Vec<crate::screen_change::ChangeRect> = rects
                            .into_iter()
                            .map(|r| crate::screen_change::ChangeRect {
                                x: i32::from(r.x),
                                y: i32::from(r.y),
                                width: u32::from(r.width),
                                height: u32::from(r.height),
                            })
                            .collect();
                        crate::screen_change::global().note_damage(0, &converted);
                        if conn.flush().is_err() {
                            break;
                        }
                    }
                    Some(_) => {
                        // Readable without a DamageNotify: verify the connection is still alive.
                        if conn
                            .get_input_focus()
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_none()
                        {
                            break;
                        }
                    }
                    None => {
                        crate::screen_change::global().note_change(0, Some(root_rect));
                        if conn.flush().is_err() {
                            break;
                        }
                    }
                }
            }
            X11_WATCHER_RUNNING.store(false, Ordering::Release);
        });
    if spawned.is_ok() {
        let _ = ready_rx.recv_timeout(Duration::from_millis(500));
    }
}

/// Why the X server did not take a bind, without the value it names, which is the character.
fn refused_bind(error: &x11rb::errors::ReplyError) -> String {
    match error {
        x11rb::errors::ReplyError::X11Error(e) => {
            format!("the X server refused the keymap ({:?})", e.error_kind)
        }
        e => format!("change_keyboard_mapping check: {e}"),
    }
}

/// Whether the X server acts on a key with this keysym by itself, whatever has the focus: it locks
/// a level or a group, turns an accessibility feature on, moves the pointer, breaks a grab, or ends
/// the server (`Terminate_Server`). None is bound to a spare keycode.
fn acts_on_the_server(keysym: u32) -> bool {
    matches!(keysym,
        0xFE01..=0xFE02 | 0xFE04..=0xFE10 | 0xFE12..=0xFE13
        | 0xFE70..=0xFE7A | 0xFED0..=0xFED5 | 0xFEE0..=0xFEFF
        | 0x1008_FE00..=0x1008_FEFF)
}

impl CuX11Backend {
    /// Connect to the X server named by `DISPLAY` and negotiate XTEST (required for any
    /// injection). XFixes is optional and only gates cursor compositing in screenshots.
    pub fn connect() -> Result<Self, String> {
        ensure_x11_change_watcher();
        let env_seat = std::env::var(MPX_SEAT_ENV).ok();
        Self::connect_with_env(None, env_seat.as_deref())
    }

    fn connect_with_env(display: Option<&str>, env_seat: Option<&str>) -> Result<Self, String> {
        let display_name = display
            .map(ToOwned::to_owned)
            .or_else(|| std::env::var("DISPLAY").ok());
        let (conn, screen_num) =
            x11rb::connect(display).map_err(|e| format!("X11 connect failed: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_size = (screen.width_in_pixels, screen.height_in_pixels);
        conn.xtest_get_version(2, 2)
            .map_err(|e| format!("xtest_get_version: {e}"))?
            .reply()
            .map_err(|e| format!("XTEST unavailable: {e}"))?;
        let has_xfixes = conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        reconcile_in_process_seat_state(&conn, root, display_name.as_deref());
        let agent_rect =
            read_agent_screen_rect(host_agent_screen(), &conn, root, root_size.0, root_size.1);
        let switch = resolve_mpx_seat_switch(env_seat);
        let mpx_seat_name =
            select_mpx_seat_name(switch, agent_rect.is_some()).map(ToOwned::to_owned);
        if mpx_seat_name.is_none() {
            let should_check = with_in_process_seat_state(display_name.as_deref(), |s| {
                if s.orphaned_seat_checked {
                    false
                } else {
                    s.orphaned_seat_checked = true;
                    true
                }
            });
            if should_check && probe_existing_mpx_seat(&conn, DEFAULT_MPX_SEAT_NAME).is_some() {
                eprintln!(
                    "[ComputerUse] Existing \"{DEFAULT_MPX_SEAT_NAME}\" MPX seat found on display without active MPX seat; leaving it in place (QTBUG-152681)"
                );
            }
        }
        let initial_target = if mpx_seat_name.is_none() {
            SeatTarget::Core
        } else {
            SeatTarget::Unknown
        };
        Ok(Self {
            conn,
            root,
            root_size,
            has_xfixes,
            display_name,
            mpx_seat_name,
            mpx_devices: Cell::new(MpxSeatDevices::default()),
            seat_target: Cell::new(initial_target),
            conn_client_ptr: Cell::new(0),
            agent_rect,
            mpx_focus_checked: Cell::new(false),
            reverse_keymap: RefCell::new(None),
        })
    }

    fn in_process_last_acting_seat(&self) -> SeatTarget {
        with_in_process_seat_state(self.display_name.as_deref(), |s| s.last_acting_seat)
    }

    fn set_in_process_last_acting_seat(&self, seat: SeatTarget) {
        with_in_process_seat_state(self.display_name.as_deref(), |s| {
            s.last_acting_seat = seat;
        });
    }

    fn pinned_drag_seat(&self) -> Option<SeatTarget> {
        with_in_process_seat_state(self.display_name.as_deref(), |s| {
            (s.held_buttons != 0 && s.pressed_seat != SeatTarget::Unknown).then_some(s.pressed_seat)
        })
    }

    fn update_in_process_button_state(&self, seat: SeatTarget, detail: u8, pressed: bool) {
        let bit = 1u8 << detail;
        with_in_process_seat_state(self.display_name.as_deref(), |s| {
            if pressed {
                if s.held_buttons == 0 {
                    s.pressed_seat = seat;
                }
                s.held_buttons |= bit;
            } else {
                s.held_buttons &= !bit;
                if s.held_buttons == 0 {
                    s.pressed_seat = SeatTarget::Unknown;
                }
            }
            s.last_acting_seat = seat;
        });
    }

    /// Resolve which device pair (`"Agent"` MPX vs core XTEST `0`) an input action without
    /// explicit coordinates (`button`, `scroll`, `key`, keymap lookup) should target.
    fn active_mpx_devices(&self) -> MpxSeatDevices {
        if self.mpx_seat_name.is_none() {
            self.seat_target.set(SeatTarget::Core);
            return MpxSeatDevices::default();
        }
        if let Some(pinned) = self.pinned_drag_seat() {
            return match pinned {
                SeatTarget::Core => {
                    self.seat_target.set(SeatTarget::Core);
                    MpxSeatDevices::default()
                }
                SeatTarget::Agent => self.ensure_mpx_for_input(),
                SeatTarget::Unknown => MpxSeatDevices::default(),
            };
        }
        match self.seat_target.get() {
            SeatTarget::Core => return MpxSeatDevices::default(),
            SeatTarget::Agent => return self.ensure_mpx_for_input(),
            SeatTarget::Unknown => {}
        }
        let should_use_mpx = self.in_process_last_acting_seat() != SeatTarget::Core;
        if should_use_mpx {
            self.ensure_mpx_for_input()
        } else {
            self.seat_target.set(SeatTarget::Core);
            MpxSeatDevices::default()
        }
    }

    fn set_conn_client_pointer(&self, master_ptr_id: u16) {
        if self.conn_client_ptr.get() != master_ptr_id {
            let _ = self
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, master_ptr_id)
                .map(|c| c.ignore_error());
            let _ = self.conn.flush();
            self.conn_client_ptr.set(master_ptr_id);
        }
    }

    /// Lazily ensure the persistent `"Agent"` MPX master seat exists (creating or adopting it
    /// in place) and restore the connection's `ClientPointer` to `"Agent pointer"` whenever
    /// it was switched back to `Virtual core pointer`.
    fn ensure_mpx_for_input(&self) -> MpxSeatDevices {
        let current = self.mpx_devices.get();
        if let Some(master_ptr_id) = current.master_ptr_id {
            self.seat_target.set(SeatTarget::Agent);
            self.set_conn_client_pointer(master_ptr_id);
            return current;
        }
        let Some(seat) = self.mpx_seat_name.as_deref() else {
            self.seat_target.set(SeatTarget::Core);
            return current;
        };
        let Some((mpx, created)) = negotiate_mpx_seat(
            &self.conn,
            self.display_name.as_deref(),
            self.root,
            seat,
            self.agent_rect,
            self.root_size,
        ) else {
            eprintln!(
                "[ComputerUse] MPX seat {seat:?} negotiation failed; falling back to core XTEST"
            );
            self.seat_target.set(SeatTarget::Core);
            return MpxSeatDevices::default();
        };
        if created {
            with_in_process_seat_state(self.display_name.as_deref(), |s| {
                s.held_buttons = 0;
                s.pressed_seat = SeatTarget::Unknown;
            });
        }
        self.seat_target.set(SeatTarget::Agent);
        if let Some(master_ptr_id) = mpx.master_ptr_id {
            self.set_conn_client_pointer(master_ptr_id);
            *self.reverse_keymap.borrow_mut() = None;
        }
        self.mpx_devices.set(mpx);
        mpx
    }

    /// Build the reverse view of the server's current keymap from `GetKeyboardMapping`.
    ///
    /// Column -> (group, level) convention, as observed on XKB-compat servers (Xvfb/Xorg
    /// under `setxkbmap de`: keycode 24 = `q Q q Q at Greek_OMEGA at`): columns 0/1 are
    /// group-1 plain/Shift, columns 2/3 mirror them as core group 2, and columns 4/5
    /// carry group-1 levels 3/4 (AltGr, Shift+AltGr). Columns 4/5 are consulted only
    /// when the map carries a level-3 modifier key to synthesize; columns 2/3 (group 2)
    /// never are.
    fn build_reverse_keymap(&self) -> ServerKeymap {
        let mut km = ServerKeymap {
            by_sym: HashMap::new(),
            altgr_keycode: 0,
        };
        let setup = self.conn.setup();
        let (lo, hi) = (setup.min_keycode, setup.max_keycode);
        let Some(reply) = self
            .conn
            .get_keyboard_mapping(lo, hi - lo + 1)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return km;
        };
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return km;
        }
        let keycode_of = |wanted: u32| {
            reply
                .keysyms
                .chunks_exact(per)
                .position(|syms| syms.contains(&wanted))
                .map(|i| u32::from(lo) + i as u32)
        };
        km.altgr_keycode = keycode_of(KEYSYM_ISO_LEVEL3_SHIFT)
            .or_else(|| keycode_of(KEYSYM_MODE_SWITCH))
            .unwrap_or(0);
        // Ascending level order so lower levels win; level bit 0 = Shift, bit 1 = AltGr.
        let columns: [(usize, u32); 4] = [(0, 0), (1, 1), (4, 2), (5, 3)];
        for (col, level) in columns {
            if col >= per || (level & 2 != 0 && km.altgr_keycode == 0) {
                continue;
            }
            for (i, syms) in reply.keysyms.chunks_exact(per).enumerate() {
                let sym = syms[col];
                if sym != 0 {
                    km.by_sym
                        .entry(sym)
                        .or_insert((u32::from(lo) + i as u32, level));
                }
            }
        }
        km
    }

    /// Fire one XTEST fake event and flush so it reaches the server before the action layer's
    /// inter-event pacing sleep, matching the immediacy of real input. Core XTEST events route
    /// via the connection's `ClientPointer` (`PickPointer`/`PickKeyboard` in Xorg/XLibre, which
    /// ignores `deviceid`); `deviceid` is passed for completeness.
    fn fake_input(&self, kind: u8, detail: u8, root: u32, x: i16, y: i16, deviceid: u8) {
        let _ = self
            .conn
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, root, x, y, deviceid)
            .map(|c| c.ignore_error());
        let _ = self.conn.flush();
    }

    fn client_window_under_agent_pointer(&self, master_ptr_id: u16) -> Option<u32> {
        let (rx, ry, win) = client_window_under_pointer(&self.conn, self.root, master_ptr_id)?;
        if let Some(rect) = self.agent_rect
            && !point_in_rect(rx, ry, rect)
        {
            return None;
        }
        Some(win)
    }

    /// Reset `ClientPointer` on the client window under `Virtual core pointer` when Seat 0
    /// clicks outside the agent screen, in case that client was previously on the agent screen.
    fn reset_core_client_pointer_under_cursor(&self) {
        if let Some((rx, ry, win)) =
            client_window_under_pointer(&self.conn, self.root, CORE_MASTER_POINTER_ID)
            && self.agent_rect.is_none_or(|r| !point_in_rect(rx, ry, r))
        {
            let _ = self
                .conn
                .xinput_xi_set_client_pointer(win, CORE_MASTER_POINTER_ID)
                .map(|c| c.ignore_error());
            let _ = self.conn.flush();
        }
    }

    /// Guarantee `Agent keyboard` holds XI2 focus and `XISetClientPointer(target, agent_ptr_id)`
    /// on the client window under `Agent pointer` without ever touching Seat 0 (`Virtual core
    /// keyboard`). Setting `ClientPointer` on the target window routes core `XSetInputFocus` /
    /// `XGetInputFocus` / `XGrabPointer` / `XGrabKeyboard` / `XQueryPointer` (including GTK 3.24
    /// `override_redirect` popup menus) to `"Agent"` via `PickPointer`/`PickKeyboard`.
    fn ensure_mpx_keyboard_focus(&self, on_click: bool) {
        let mpx = self.ensure_mpx_for_input();
        let (Some(master_ptr_id), Some(master_kbd_id)) = (mpx.master_ptr_id, mpx.master_kbd_id)
        else {
            return;
        };
        if !on_click && self.mpx_focus_checked.get() {
            return;
        }
        let cur_focus = self
            .conn
            .xinput_xi_get_focus(master_kbd_id)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.focus);
        let unset = cur_focus == 0
            || cur_focus == 1
            || cur_focus == self.root
            || !is_valid_agent_focus_window(&self.conn, self.root, cur_focus, self.agent_rect);
        if !on_click && !unset {
            self.mpx_focus_checked.set(true);
            return;
        }
        let Some(target) = self
            .client_window_under_agent_pointer(master_ptr_id)
            .filter(|&w| is_valid_agent_focus_window(&self.conn, self.root, w, self.agent_rect))
        else {
            if cur_focus != 0 && unset {
                let _ = self
                    .conn
                    .xinput_xi_set_focus(x11rb::NONE, x11rb::CURRENT_TIME, master_kbd_id)
                    .map(|c| c.ignore_error());
                let _ = self.conn.flush();
            }
            self.mpx_focus_checked.set(true);
            return;
        };
        let _ = self
            .conn
            .xinput_xi_set_client_pointer(target, master_ptr_id)
            .map(|c| c.ignore_error());
        if !unset && is_same_or_descendant(&self.conn, self.root, target, cur_focus) {
            let _ = self.conn.flush();
            self.mpx_focus_checked.set(true);
            return;
        }
        let _ = self
            .conn
            .xinput_xi_set_focus(target, x11rb::CURRENT_TIME, master_kbd_id)
            .map(|c| c.ignore_error());
        let _ = self.conn.flush();
        self.mpx_focus_checked.set(true);
    }

    fn root_geometry(&self) -> Result<(u16, u16), String> {
        let geo = self
            .conn
            .get_geometry(self.root)
            .map_err(|e| format!("get_geometry: {e}"))?
            .reply()
            .map_err(|e| format!("get_geometry reply: {e}"))?;
        Ok((geo.width, geo.height))
    }

    /// One server round trip, forcing everything already sent on this connection to be
    /// processed before the next request is issued (the XSync idiom).
    fn sync(&self) -> Result<(), String> {
        self.conn
            .get_input_focus()
            .map_err(|e| format!("sync: {e}"))?
            .reply()
            .map_err(|e| format!("sync reply: {e}"))?;
        Ok(())
    }

    /// Bind `keysyms` onto spare keycodes, chosen and bound under a server grab, and run `seq` with
    /// the keysym -> keycode map once it is released: `seq` paces its keys and may take seconds, in
    /// which nobody else's request would be served. Then, after a settle window, restore the spares
    /// under a second grab. The settle exists because clients translate a keycode by RE-FETCHING
    /// the keymap when they process the bind's MappingNotify, so a restore right after the last key
    /// would be what they read back and that key would translate to nothing (observed with xterm).
    /// Once `seq` has run, every failure is logged and swallowed so the caller never re-runs the
    /// sequence.
    fn type_with_transient_binds(
        &self,
        keysyms: &[u32],
        agent_ptr_id: Option<u16>,
        seq: &mut dyn FnMut(&HashMap<u32, u32>),
    ) -> Result<(), String> {
        let setup = self.conn.setup();
        let (lo, hi) = (setup.min_keycode, setup.max_keycode);
        let mut chosen: Vec<u32> = Vec::with_capacity(keysyms.len());
        let (span_lo, count, per, bound_syms, map, core_chosen) = {
            self.conn
                .grab_server()
                .map_err(|e| format!("grab_server: {e}"))?;
            let _guard = ServerGrabGuard { conn: &self.conn };
            // Re-fetched UNDER the grab: a spare keycode any other client bound before
            // the grab is visible as bound here and never chosen.
            let reply = self
                .conn
                .get_keyboard_mapping(lo, hi - lo + 1)
                .map_err(|e| format!("get_keyboard_mapping: {e}"))?
                .reply()
                .map_err(|e| format!("get_keyboard_mapping reply: {e}"))?;
            let per = reply.keysyms_per_keycode as usize;
            if per == 0 {
                return Err("empty keymap".to_string());
            }
            let core_reply = if let Some(agent_id) = agent_ptr_id {
                self.set_conn_client_pointer(CORE_MASTER_POINTER_ID);
                let res = self
                    .conn
                    .get_keyboard_mapping(lo, hi - lo + 1)
                    .ok()
                    .and_then(|c| c.reply().ok());
                self.set_conn_client_pointer(agent_id);
                res
            } else {
                None
            };
            let core_is_spare = |idx: usize| -> bool {
                let Some(ref cr) = core_reply else {
                    return false;
                };
                let cper = cr.keysyms_per_keycode as usize;
                cper > 0
                    && cr
                        .keysyms
                        .get(idx * cper..(idx + 1) * cper)
                        .is_some_and(|syms| syms.iter().all(|&s| s == 0))
            };
            let mut core_chosen: Vec<u32> = Vec::new();
            // Spares are all-NoSymbol keycodes taken DESCENDING from the top of the
            // range. selkies' overlay allocator scans ASCENDING, so the two only meet
            // when nearly every spare on the server is taken; and any held key
            // (selkies' overlay binds included) lives on a BOUND, non-NoSymbol keycode,
            // so an all-NoSymbol spare can never steal a key that is currently down.
            for (i, syms) in reply.keysyms.chunks_exact(per).enumerate().rev() {
                if syms.iter().all(|&s| s == 0) && (agent_ptr_id.is_none() || core_is_spare(i)) {
                    let kc = u32::from(lo) + i as u32;
                    chosen.push(kc);
                    if agent_ptr_id.is_some() {
                        core_chosen.push(kc);
                    }
                    if chosen.len() == keysyms.len() {
                        break;
                    }
                }
            }
            if chosen.len() < keysyms.len() {
                for (i, syms) in reply.keysyms.chunks_exact(per).enumerate().rev() {
                    let kc = u32::from(lo) + i as u32;
                    if syms.iter().all(|&s| s == 0) && !chosen.contains(&kc) {
                        chosen.push(kc);
                        if chosen.len() == keysyms.len() {
                            break;
                        }
                    }
                }
            }
            if chosen.len() < keysyms.len() {
                return Err(format!(
                    "only {} spare keycodes for {} unresolved keysyms",
                    chosen.len(),
                    keysyms.len()
                ));
            }
            // ONE ChangeKeyboardMapping over the span from the lowest chosen spare
            // upward. Every all-NoSymbol keycode above the lowest chosen one was itself
            // chosen, so the span's other keycodes are bound ones, rewritten with their
            // existing content (a content no-op). Each transient key carries its keysym
            // at the plain and Shift levels so a stray held Shift cannot change what it
            // types.
            let span_lo = *chosen.iter().min().unwrap();
            let span_hi = *chosen.iter().max().unwrap();
            let base = ((span_lo - u32::from(lo)) as usize) * per;
            let end = ((span_hi - u32::from(lo)) as usize + 1) * per;
            let mut bound_syms = reply.keysyms[base..end].to_vec();
            let mut map = HashMap::new();
            for (&sym, &kc) in keysyms.iter().zip(chosen.iter()) {
                let off = ((kc - span_lo) as usize) * per;
                bound_syms[off] = sym;
                if per > 1 {
                    bound_syms[off + 1] = sym;
                }
                map.insert(sym, kc);
            }
            let count = (span_hi - span_lo + 1) as u8;
            self.conn
                .change_keyboard_mapping(count, span_lo as u8, per as u8, &bound_syms)
                .map_err(|e| format!("change_keyboard_mapping: {e}"))?
                .check()
                .map_err(|e| refused_bind(&e))?;
            if let Some(agent_ptr_id) = agent_ptr_id
                && !core_chosen.is_empty()
                && let Some(cr) = core_reply
            {
                let core_per = cr.keysyms_per_keycode as usize;
                let c_lo = *core_chosen.iter().min().unwrap();
                let c_hi = *core_chosen.iter().max().unwrap();
                let c_count = (c_hi - c_lo + 1) as u8;
                let c_base = ((c_lo - u32::from(lo)) as usize) * core_per;
                let c_end = ((c_hi - u32::from(lo)) as usize + 1) * core_per;
                let mut core_syms = cr.keysyms[c_base..c_end].to_vec();
                for (&sym, &kc) in keysyms.iter().zip(chosen.iter()) {
                    if core_chosen.contains(&kc) {
                        let off = ((kc - c_lo) as usize) * core_per;
                        core_syms[off] = sym;
                        if core_per > 1 {
                            core_syms[off + 1] = sym;
                        }
                    }
                }
                self.set_conn_client_pointer(CORE_MASTER_POINTER_ID);
                let _ = self
                    .conn
                    .change_keyboard_mapping(c_count, c_lo as u8, core_per as u8, &core_syms)
                    .map(|c| c.ignore_error());
                self.set_conn_client_pointer(agent_ptr_id);
            }
            // The binding must be live server-side before the first fake press resolves
            // against it.
            self.sync()?;
            (span_lo, count, per, bound_syms, map, core_chosen)
            // Guard drops: ungrab + flush.
        };
        seq(&map);
        // Settle: clients consume the queued MappingNotify + key events and re-fetch the
        // BOUND map before the spares disappear again.
        thread::sleep(TRANSIENT_BIND_SETTLE);
        let span = TransientBindSpan {
            span_lo,
            count,
            per,
            bound_syms: &bound_syms,
        };
        if let Err(e) = self.restore_transient_binds(&span, &chosen, &core_chosen, agent_ptr_id) {
            eprintln!("[ComputerUse] transient keysym restore failed: {e}");
        }
        Ok(())
    }

    fn restore_transient_binds_on_current_kbd(
        &self,
        span: &TransientBindSpan<'_>,
        chosen: &[u32],
    ) -> Result<(), String> {
        let reply = self
            .conn
            .get_keyboard_mapping(span.span_lo as u8, span.count)
            .map_err(|e| format!("get_keyboard_mapping: {e}"))?
            .reply()
            .map_err(|e| format!("get_keyboard_mapping reply: {e}"))?;
        let cur_per = reply.keysyms_per_keycode as usize;
        if cur_per == 0 || span.per == 0 {
            return Err("empty keymap".to_string());
        }
        let mut restore = reply.keysyms;
        let mut changed = false;
        for &kc in chosen {
            let sym = span.bound_syms[((kc - span.span_lo) as usize) * span.per];
            let cur = &mut restore[((kc - span.span_lo) as usize) * cur_per..][..cur_per];
            // Still ours when every populated level carries OUR keysym: the server's XKB
            // integration mirrors a core single-group binding into the group-2 columns,
            // so the refetch shows `sym` at more levels than the bind wrote.
            let still_ours = cur.contains(&sym) && cur.iter().all(|&s| s == 0 || s == sym);
            if still_ours {
                cur.fill(0);
                changed = true;
            }
        }
        if changed {
            self.conn
                .change_keyboard_mapping(span.count, span.span_lo as u8, cur_per as u8, &restore)
                .map_err(|e| format!("change_keyboard_mapping: {e}"))?
                .check()
                .map_err(|e| refused_bind(&e))?;
        }
        Ok(())
    }

    /// Return the transiently bound spares to all-NoSymbol with ONE conditional
    /// `ChangeKeyboardMapping` under its own grab. The span is re-fetched under that
    /// grab and only spares still carrying OUR content are cleared; a keycode another
    /// client (selkies' allocator) claimed during the settle window keeps that client's
    /// content — this restore can never clobber a foreign binding.
    fn restore_transient_binds(
        &self,
        span: &TransientBindSpan<'_>,
        chosen: &[u32],
        core_chosen: &[u32],
        agent_ptr_id: Option<u16>,
    ) -> Result<(), String> {
        self.conn
            .grab_server()
            .map_err(|e| format!("grab_server: {e}"))?;
        let _guard = ServerGrabGuard { conn: &self.conn };
        let res = self.restore_transient_binds_on_current_kbd(span, chosen);
        if let Some(agent_ptr_id) = agent_ptr_id
            && !core_chosen.is_empty()
        {
            self.set_conn_client_pointer(CORE_MASTER_POINTER_ID);
            let _ = self.restore_transient_binds_on_current_kbd(span, core_chosen);
            self.set_conn_client_pointer(agent_ptr_id);
        }
        res
    }
}

struct TransientBindSpan<'a> {
    span_lo: u32,
    count: u8,
    per: usize,
    bound_syms: &'a [u32],
}

/// How long transient binds outlive the injected key events before being restored: the
/// focused client has to wake up, see the bind's MappingNotify, and re-fetch the keymap
/// while the bindings are still live, or the presses translate against the restored map
/// and type nothing.
const TRANSIENT_BIND_SETTLE: Duration = Duration::from_millis(50);

impl Drop for CuX11Backend {
    /// Closing the connection can race the server's client teardown against still-buffered
    /// fake-input requests (observed as lost button releases); one round trip forces the
    /// server to consume everything sent on this connection before it goes away. When MPX
    /// acted, also writes Seat 1's `[focus_win, ptr_x, ptr_y]` to `_SELKIES_AGENT_SEAT_STATE`
    /// for external/WM coordination.
    fn drop(&mut self) {
        let mpx = self.mpx_devices.get();
        if mpx.master_ptr_id.is_some() && self.seat_target.get() == SeatTarget::Agent {
            let saved = read_validated_agent_seat_state(
                &self.conn,
                self.root,
                self.agent_rect,
                self.root_size,
            );
            write_agent_seat_state(
                &self.conn,
                self.root,
                mpx,
                saved,
                self.agent_rect,
                self.root_size,
            );
        }
        if let Ok(cookie) = self.conn.get_input_focus() {
            let _ = cookie.reply();
        }
    }
}

impl CuBackend for CuX11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn fb_size(&self) -> Result<(i32, i32), String> {
        let (w, h) = self.root_geometry()?;
        Ok((i32::from(w), i32::from(h)))
    }

    fn key(&self, scancode: u32, pressed: bool) {
        if scancode > u32::from(u8::MAX) {
            return;
        }
        let mpx = self.active_mpx_devices();
        if pressed && mpx.master_kbd_id.is_some() {
            self.ensure_mpx_keyboard_focus(false);
        }
        let kind = if pressed {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        self.fake_input(kind, scancode as u8, x11rb::NONE, 0, 0, mpx.kbd_xtest_id);
    }

    fn mouse_move(&self, x: f64, y: f64) {
        let rx = x.round() as i32;
        let ry = y.round() as i32;
        let rx_i16 = clamp_i16(rx);
        let ry_i16 = clamp_i16(ry);
        let use_mpx = if self.mpx_seat_name.is_none() {
            false
        } else if let Some(pinned) = self.pinned_drag_seat() {
            pinned == SeatTarget::Agent
        } else {
            self.agent_rect.is_none_or(|r| point_in_rect(rx, ry, r))
        };
        if !use_mpx {
            self.seat_target.set(SeatTarget::Core);
            if self.mpx_seat_name.is_some() {
                self.set_in_process_last_acting_seat(SeatTarget::Core);
            }
            if self.mpx_devices.get().master_ptr_id.is_some() {
                self.set_conn_client_pointer(CORE_MASTER_POINTER_ID);
            }
            self.fake_input(MOTION_NOTIFY_EVENT, 0, self.root, rx_i16, ry_i16, 0);
            return;
        }
        let mpx = self.ensure_mpx_for_input();
        if let Some(master_ptr_id) = mpx.master_ptr_id {
            self.set_in_process_last_acting_seat(SeatTarget::Agent);
            self.mpx_focus_checked.set(false);
            warp_mpx_pointer(&self.conn, self.root, master_ptr_id, rx, ry);
        } else {
            self.set_in_process_last_acting_seat(SeatTarget::Core);
        }
        self.fake_input(
            MOTION_NOTIFY_EVENT,
            0,
            self.root,
            rx_i16,
            ry_i16,
            mpx.ptr_xtest_id,
        );
    }

    fn button(&self, btn: CuButton, pressed: bool) {
        let mpx = self.active_mpx_devices();
        let acting_seat = if mpx.master_ptr_id.is_some() {
            SeatTarget::Agent
        } else {
            SeatTarget::Core
        };
        if pressed {
            if mpx.master_kbd_id.is_some() {
                self.mpx_focus_checked.set(false);
                self.ensure_mpx_keyboard_focus(true);
            } else if self.mpx_seat_name.is_some() {
                self.reset_core_client_pointer_under_cursor();
            }
        }
        let detail = match btn {
            CuButton::Left => 1,
            CuButton::Middle => 2,
            CuButton::Right => 3,
        };
        if self.mpx_seat_name.is_some() {
            self.update_in_process_button_state(acting_seat, detail, pressed);
        }
        let kind = if pressed {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.fake_input(kind, detail, x11rb::NONE, 0, 0, mpx.ptr_xtest_id);
    }

    fn scroll(&self, dx: f64, dy: f64) {
        let mpx = self.active_mpx_devices();
        // X has no smooth axis over XTEST: a scroll is N discrete clicks of the wheel
        // buttons (4 = up, 5 = down, 6 = left, 7 = right), one press/release pair each.
        let emit = |button: u8, clicks: i32| {
            for _ in 0..clicks.min(MAX_SCROLL_CLICKS) {
                self.fake_input(
                    BUTTON_PRESS_EVENT,
                    button,
                    x11rb::NONE,
                    0,
                    0,
                    mpx.ptr_xtest_id,
                );
                self.fake_input(
                    BUTTON_RELEASE_EVENT,
                    button,
                    x11rb::NONE,
                    0,
                    0,
                    mpx.ptr_xtest_id,
                );
            }
        };
        let vy = dy.round() as i32;
        let vx = dx.round() as i32;
        if vy != 0 {
            emit(if vy < 0 { 4 } else { 5 }, vy.abs());
        }
        if vx != 0 {
            emit(if vx < 0 { 6 } else { 7 }, vx.abs());
        }
    }

    fn screenshot_png(&self, display: u32) -> Result<Vec<u8>, String> {
        // One X server, one root: only display 0 exists on this backend.
        if display != 0 {
            return Err(format!("Unknown display: {display}"));
        }
        let (w, h) = self.root_geometry()?;
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, 0, 0, w, h, !0u32)
            .map_err(|e| format!("get_image: {e}"))?
            .reply()
            .map_err(|e| format!("get_image reply: {e}"))?;
        let mut data = img.data;
        let expected = w as usize * h as usize * 4;
        if data.len() != expected {
            return Err(format!(
                "unexpected image size {} for {}x{} (only 32-bpp roots are supported)",
                data.len(),
                w,
                h
            ));
        }
        // The agent needs to see the pointer; the stream's cursor settings do not apply here.
        if self.has_xfixes
            && let Some(c) = self
                .conn
                .xfixes_get_cursor_image()
                .ok()
                .and_then(|c| c.reply().ok())
            && c.width > 0
            && c.height > 0
        {
            let (cx, cy) = if self.mpx_seat_name.is_some()
                && let Ok((ax, ay)) = self.cursor_pos()
            {
                (clamp_i16(ax.round() as i32), clamp_i16(ay.round() as i32))
            } else {
                (c.x, c.y)
            };
            let (img_x, img_y) = super::cursor_image_origin(cx, cy, c.xhot, c.yhot, 0, 0);
            super::overlay_cursor(
                &mut data,
                w as usize * 4,
                i32::from(w),
                i32::from(h),
                i32::from(c.width),
                i32::from(c.height),
                &c.cursor_image,
                img_x,
                img_y,
            );
        }
        // The grab is BGRX; the padding byte is undefined for depth-24 roots, so alpha is
        // forced opaque or the PNG would come out transparent.
        for px in data.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
            px[3] = 0xFF;
        }
        encode_png_rgba(&data, u32::from(w), u32::from(h))
    }

    fn cursor_pos(&self) -> Result<(f64, f64), String> {
        let target_is_core = if self.mpx_seat_name.is_none() {
            true
        } else if let Some(pinned) = self.pinned_drag_seat() {
            pinned == SeatTarget::Core
        } else {
            self.seat_target.get() == SeatTarget::Core
                || (self.seat_target.get() == SeatTarget::Unknown
                    && self.in_process_last_acting_seat() == SeatTarget::Core)
        };
        if !target_is_core && let Some(seat) = self.mpx_seat_name.as_deref() {
            let active_ptr = self.mpx_devices.get().master_ptr_id.or_else(|| {
                probe_existing_mpx_seat(&self.conn, seat).and_then(|d| d.master_ptr_id)
            });
            if let Some(master_ptr_id) = active_ptr {
                let ptr = self
                    .conn
                    .xinput_xi_query_pointer(self.root, master_ptr_id)
                    .map_err(|e| format!("xi_query_pointer: {e}"))?
                    .reply()
                    .map_err(|e| format!("xi_query_pointer reply: {e}"))?;
                return Ok((f64::from(ptr.root_x >> 16), f64::from(ptr.root_y >> 16)));
            }
            if let Some((_, px, py)) = read_validated_agent_seat_state(
                &self.conn,
                self.root,
                self.agent_rect,
                self.root_size,
            ) {
                return Ok((f64::from(px), f64::from(py)));
            }
            if let Some((ax, ay, aw, ah)) = self.agent_rect {
                return Ok((f64::from(ax + aw / 2), f64::from(ay + ah / 2)));
            }
        }
        let ptr = self
            .conn
            .query_pointer(self.root)
            .map_err(|e| format!("query_pointer: {e}"))?
            .reply()
            .map_err(|e| format!("query_pointer reply: {e}"))?;
        Ok((f64::from(ptr.root_x), f64::from(ptr.root_y)))
    }

    fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
        let _ = self.active_mpx_devices();
        let mut cached = self.reverse_keymap.borrow_mut();
        let km = cached.get_or_insert_with(|| self.build_reverse_keymap());
        keysyms
            .iter()
            .map(|sym| km.by_sym.get(sym).copied().unwrap_or((0, 0)))
            .collect()
    }

    fn altgr_keycode(&self) -> u32 {
        let _ = self.active_mpx_devices();
        let mut cached = self.reverse_keymap.borrow_mut();
        cached
            .get_or_insert_with(|| self.build_reverse_keymap())
            .altgr_keycode
    }

    fn with_transient_keysyms(&self, keysyms: &[u32], seq: &mut dyn FnMut(&HashMap<u32, u32>)) {
        let agent_ptr_id = self.active_mpx_devices().master_ptr_id;
        // Dedup defensively; a duplicate would burn a spare keycode for nothing.
        let mut unique: Vec<u32> = Vec::with_capacity(keysyms.len());
        for &s in keysyms {
            if s != 0 && !acts_on_the_server(s) && !unique.contains(&s) {
                unique.push(s);
            }
        }
        if unique.is_empty() {
            seq(&HashMap::new());
            return;
        }
        if let Err(e) = self.type_with_transient_binds(&unique, agent_ptr_id, seq) {
            eprintln!("[ComputerUse] transient keysym bind failed ({e}); typing without it");
            seq(&HashMap::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::mpx_seat::{
        AGENT_SCREEN_ATOM, AGENT_SEAT_STATE_ATOM, SeatTarget, read_raw_agent_seat_state,
        trim_device_name, with_in_process_seat_state,
    };
    use super::*;
    use std::process::{Child, Command, Stdio};
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{CreateWindowAux, EventMask, InputFocus, PropMode, WindowClass};

    use x11rb::protocol::xinput;
    use x11rb::protocol::xproto::AtomEnum;
    use x11rb::wrapper::ConnectionExt as _;

    /// A throwaway X server, ended with SIGTERM so that it takes its socket and its lock along.
    struct Xvfb(Child);

    impl Drop for Xvfb {
        fn drop(&mut self) {
            // SAFETY: the process is a child not waited for yet, so the number is still its own.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let _ = self.0.wait();
        }
    }

    /// `Xvfb` on PATH, on the free display number it finds itself, and its display name.
    fn spawn_test_xvfb(screen_spec: &str) -> (Xvfb, String) {
        let mut child = Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", screen_spec])
            .args(["-nolisten", "tcp", "-noreset"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Xvfb on PATH");
        let mut number = String::new();
        let out = child.stdout.take().expect("the server's output");
        let server = Xvfb(child);
        std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut number)
            .expect("the server's display number");
        assert!(!number.trim().is_empty(), "Xvfb ended before it listened");
        let display = format!(":{}", number.trim());
        // An earlier test's server may have had the number.
        with_in_process_seat_state(Some(&display), |s| *s = Default::default());
        (server, display)
    }

    #[test]
    fn mpx_agent_seat_injects_clicks_and_keys_without_moving_core_pointer_or_focus() {
        let (_xvfb, test_display) = spawn_test_xvfb("4096x2400x24");
        let (obs, screen_num) = x11rb::connect(Some(&test_display)).unwrap();
        let root = obs.setup().roots[screen_num].root;

        let core_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert_eq!(core_be.mpx_seat_name, None);
        assert_eq!(core_be.mpx_devices.get().ptr_xtest_id, 0);
        assert_eq!(core_be.mpx_devices.get().kbd_xtest_id, 0);
        drop(core_be);

        let agent_atom = obs
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;

        for bad_rect in [
            [(-10_i32) as u32, 0, 1920, 1080],
            [0, 0, 0, 1080],
            [3000, 1088, 1920, 1080],
        ] {
            obs.change_property32(
                PropMode::REPLACE,
                root,
                agent_atom,
                AtomEnum::CARDINAL,
                &bad_rect,
            )
            .unwrap()
            .check()
            .unwrap();
            let bad_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
            assert_eq!(bad_be.agent_rect, None);
            assert_eq!(bad_be.mpx_seat_name, None);
            drop(bad_be);
        }

        obs.change_property32(
            PropMode::REPLACE,
            root,
            agent_atom,
            AtomEnum::CARDINAL,
            &[1928, 1088, 1920, 1080],
        )
        .unwrap()
        .check()
        .unwrap();

        let default_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert_eq!(default_be.mpx_seat_name.as_deref(), Some("Agent"));
        drop(default_be);
        let auto_be = CuX11Backend::connect_with_env(Some(&test_display), Some("auto")).unwrap();
        assert_eq!(auto_be.mpx_seat_name.as_deref(), Some("Agent"));
        drop(auto_be);
        let forced_core = CuX11Backend::connect_with_env(Some(&test_display), Some("off")).unwrap();
        assert_eq!(forced_core.mpx_seat_name, None);
        drop(forced_core);

        let count_agent_masters = || -> usize {
            obs.xinput_xi_query_device(xinput::Device::ALL)
                .unwrap()
                .reply()
                .unwrap()
                .infos
                .iter()
                .filter(|d| {
                    (d.type_ == xinput::DeviceType::MASTER_POINTER
                        || d.type_ == xinput::DeviceType::MASTER_KEYBOARD)
                        && trim_device_name(&d.name).starts_with(b"Agent ")
                })
                .count()
        };

        let ro_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert_eq!(ro_be.agent_rect, Some((1928, 1088, 1920, 1080)));
        assert_eq!(ro_be.mpx_seat_name.as_deref(), Some("Agent"));
        let ro_png = ro_be.screenshot_png(0).unwrap();
        assert!(ro_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(
            count_agent_masters(),
            0,
            "read-only screenshot must not create Agent MPX master"
        );
        drop(ro_be);

        let be1 = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        let mpx1 = be1.ensure_mpx_for_input();
        assert_ne!(mpx1.ptr_xtest_id, 0);
        assert_ne!(mpx1.kbd_xtest_id, 0);
        let agent_master_ptr = mpx1.master_ptr_id.unwrap();
        let agent_master_kbd = mpx1.master_kbd_id.unwrap();

        let be2 = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        let mpx2 = be2.ensure_mpx_for_input();
        assert_eq!(mpx2, mpx1, "second instance must adopt existing Agent seat");
        drop(be2);
        assert_eq!(
            count_agent_masters(),
            2,
            "must keep existing Agent master pair alive after second instance drops"
        );

        let mask = EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::FOCUS_CHANGE;
        let (agent_obs, _) = x11rb::connect(Some(&test_display)).unwrap();
        let make_win = |c: &RustConnection,
                        parent: u32,
                        x: i16,
                        y: i16,
                        w: u16,
                        h: u16,
                        ev: EventMask|
         -> u32 {
            let wid = c.generate_id().unwrap();
            c.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                wid,
                parent,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(ev),
            )
            .unwrap()
            .check()
            .unwrap();
            c.map_window(wid).unwrap().check().unwrap();
            wid
        };

        let user_win = make_win(&obs, root, 50, 50, 400, 300, mask);
        let agent_frame = make_win(&agent_obs, root, 2000, 1150, 500, 400, EventMask::NO_EVENT);
        let agent_win = make_win(&agent_obs, agent_frame, 4, 30, 492, 366, mask);
        let wm_state_atom = agent_obs
            .intern_atom(false, b"WM_STATE")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        agent_obs
            .change_property32(
                PropMode::REPLACE,
                agent_win,
                wm_state_atom,
                wm_state_atom,
                &[1, 0],
            )
            .unwrap()
            .check()
            .unwrap();
        let agent_unmanaged = make_win(&agent_obs, root, 2600, 1150, 400, 300, mask);

        obs.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 150, 150)
            .unwrap()
            .check()
            .unwrap();
        obs.set_input_focus(InputFocus::PARENT, user_win, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let _ = obs.get_input_focus().unwrap().reply().unwrap();
        while obs.poll_for_event().unwrap().is_some() {}

        assert_eq!(
            obs.query_pointer(root).unwrap().reply().unwrap().root_x,
            150
        );
        assert_eq!(
            obs.get_input_focus().unwrap().reply().unwrap().focus,
            user_win
        );

        be1.mouse_move(2200.0, 1300.0);
        assert_eq!(be1.cursor_pos().unwrap(), (2200.0, 1300.0));
        be1.button(CuButton::Left, true);
        be1.button(CuButton::Left, false);
        be1.scroll(0.0, 2.0);

        let resolved = be1.resolve_keysyms(&[0x61, 0x62, 0x63, 0x7a]);
        let (kc_a, _) = resolved[0];
        let (kc_b, _) = resolved[1];
        let (kc_c, _) = resolved[2];
        let (kc_z, _) = resolved[3];
        assert!(kc_a != 0 && kc_b != 0 && kc_c != 0 && kc_z != 0);
        for kc in [kc_a, kc_b, kc_c] {
            be1.key(kc, true);
            be1.key(kc, false);
        }
        let _ = be1.sync();

        let xi_focus = obs
            .xinput_xi_get_focus(agent_master_kbd)
            .unwrap()
            .reply()
            .unwrap()
            .focus;
        assert_eq!(xi_focus, agent_win);
        let cp_agent = obs
            .xinput_xi_get_client_pointer(agent_win)
            .unwrap()
            .reply()
            .unwrap();
        assert!(cp_agent.set);
        assert_eq!(cp_agent.deviceid, agent_master_ptr);

        let png = be1.screenshot_png(0).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        be1.mouse_move(2750.0, 1250.0);
        assert_eq!(be1.cursor_pos().unwrap(), (2750.0, 1250.0));
        be1.button(CuButton::Left, true);
        be1.button(CuButton::Left, false);
        be1.key(kc_z, true);
        be1.key(kc_z, false);
        let _ = be1.sync();

        let xi_focus_after = obs
            .xinput_xi_get_focus(agent_master_kbd)
            .unwrap()
            .reply()
            .unwrap()
            .focus;
        assert_eq!(xi_focus_after, agent_unmanaged);
        drop(be1);

        assert_eq!(
            count_agent_masters(),
            2,
            "persistent Agent master seat must stay alive after Drop"
        );
        assert_eq!(
            read_raw_agent_seat_state(&obs, root),
            Some((agent_unmanaged, 2750, 1250)),
            "saved seat state must preserve focus window and Agent pointer position"
        );

        let be_followup = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        be_followup.key(kc_a, true);
        be_followup.key(kc_a, false);
        drop(be_followup);

        let (_xvfb_forged, forged_display) = spawn_test_xvfb("4096x2400x24");
        let (f_obs, f_screen) = x11rb::connect(Some(&forged_display)).unwrap();
        let f_root = f_obs.setup().roots[f_screen].root;
        let f_agent_atom = f_obs
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let f_seat_state_atom = f_obs
            .intern_atom(false, AGENT_SEAT_STATE_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        f_obs
            .change_property32(
                PropMode::REPLACE,
                f_root,
                f_agent_atom,
                AtomEnum::CARDINAL,
                &[1928, 1088, 1920, 1080],
            )
            .unwrap()
            .check()
            .unwrap();
        let f_user_win = make_win(&f_obs, f_root, 50, 50, 400, 300, EventMask::NO_EVENT);
        let _f_agent_win = make_win(&f_obs, f_root, 2000, 1150, 500, 400, EventMask::NO_EVENT);
        f_obs
            .change_property32(
                PropMode::REPLACE,
                f_root,
                f_seat_state_atom,
                AtomEnum::CARDINAL,
                &[f_user_win, 10, 99999],
            )
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            read_validated_agent_seat_state(
                &f_obs,
                f_root,
                Some((1928, 1088, 1920, 1080)),
                (4096, 2400)
            ),
            Some((0, 1928, 2167))
        );
        let be_forged = CuX11Backend::connect_with_env(Some(&forged_display), Some("on")).unwrap();
        let forged_mpx = be_forged.ensure_mpx_for_input();
        let forged_focus = f_obs
            .xinput_xi_get_focus(forged_mpx.master_kbd_id.unwrap())
            .unwrap()
            .reply()
            .unwrap()
            .focus;
        assert_ne!(
            forged_focus, f_user_win,
            "forged Seat 0 window in _SELKIES_AGENT_SEAT_STATE must never receive Seat 1 focus"
        );
        let forged_ptr = f_obs
            .xinput_xi_query_pointer(f_root, forged_mpx.master_ptr_id.unwrap())
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            (forged_ptr.root_x >> 16, forged_ptr.root_y >> 16),
            (1928, 2167),
            "creation-time _SELKIES_AGENT_SEAT_STATE must clamp pointer to agent_rect"
        );
        drop(be_forged);

        let (_xvfb_restored, restored_display) = spawn_test_xvfb("4096x2400x24");
        let (r_obs, r_screen) = x11rb::connect(Some(&restored_display)).unwrap();
        let r_root = r_obs.setup().roots[r_screen].root;
        let r_agent_atom = r_obs
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let r_seat_state_atom = r_obs
            .intern_atom(false, AGENT_SEAT_STATE_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        r_obs
            .change_property32(
                PropMode::REPLACE,
                r_root,
                r_agent_atom,
                AtomEnum::CARDINAL,
                &[1928, 1088, 1920, 1080],
            )
            .unwrap()
            .check()
            .unwrap();
        let r_agent_win = make_win(&r_obs, r_root, 2000, 1150, 500, 400, EventMask::NO_EVENT);
        let _ = r_obs.get_input_focus().unwrap().reply();
        r_obs
            .change_property32(
                PropMode::REPLACE,
                r_root,
                r_seat_state_atom,
                AtomEnum::CARDINAL,
                &[r_agent_win, 2100, 1200],
            )
            .unwrap()
            .check()
            .unwrap();
        let be_restored =
            CuX11Backend::connect_with_env(Some(&restored_display), Some("on")).unwrap();
        let restored_mpx = be_restored.ensure_mpx_for_input();
        let restored_focus = r_obs
            .xinput_xi_get_focus(restored_mpx.master_kbd_id.unwrap())
            .unwrap()
            .reply()
            .unwrap()
            .focus;
        assert_eq!(
            restored_focus, r_agent_win,
            "creation-time _SELKIES_AGENT_SEAT_STATE must restore valid agent window focus"
        );
        let restored_ptr = r_obs
            .xinput_xi_query_pointer(r_root, restored_mpx.master_ptr_id.unwrap())
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            (restored_ptr.root_x >> 16, restored_ptr.root_y >> 16),
            (2100, 1200),
            "creation-time _SELKIES_AGENT_SEAT_STATE must restore agent pointer position"
        );
        drop(be_restored);

        let core_ptr = obs.query_pointer(root).unwrap().reply().unwrap();
        let vcp_ptr = obs
            .xinput_xi_query_pointer(root, 2u16)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            (vcp_ptr.root_x >> 16, vcp_ptr.root_y >> 16),
            (150, 150),
            "Virtual core pointer (XI2 device 2) must never move during Agent MPX actions"
        );
        assert_eq!(
            (core_ptr.root_x, core_ptr.root_y),
            (150, 150),
            "Virtual core pointer must never move during Agent MPX actions"
        );
        let core_focus = obs.get_input_focus().unwrap().reply().unwrap().focus;
        assert_eq!(
            core_focus, user_win,
            "Virtual core keyboard focus must never leave Seat 0 user_win"
        );

        let mut user_inputs = Vec::new();
        let mut agent_buttons = Vec::new();
        let mut agent_keys = Vec::new();
        let mut unmanaged_buttons = Vec::new();
        let mut unmanaged_keys = Vec::new();

        while let Some(ev) = obs.poll_for_event().unwrap() {
            match ev {
                Event::ButtonPress(e) if e.event == user_win => {
                    user_inputs.push(format!("ButtonPress({})", e.detail));
                }
                Event::KeyPress(e) if e.event == user_win => {
                    user_inputs.push(format!("KeyPress({})", e.detail));
                }
                Event::MotionNotify(e) if e.event == user_win => {
                    user_inputs.push(format!("Motion({},{})", e.root_x, e.root_y));
                }
                Event::FocusOut(e) if e.event == user_win => {
                    user_inputs.push("FocusOut".to_string());
                }
                _ => {}
            }
        }
        while let Some(ev) = agent_obs.poll_for_event().unwrap() {
            match ev {
                Event::ButtonPress(e) => {
                    if e.event == agent_win {
                        agent_buttons.push(e.detail);
                    } else if e.event == agent_unmanaged {
                        unmanaged_buttons.push(e.detail);
                    }
                }
                Event::KeyPress(e) => {
                    if e.event == agent_win {
                        agent_keys.push(u32::from(e.detail));
                    } else if e.event == agent_unmanaged {
                        unmanaged_keys.push(u32::from(e.detail));
                    }
                }
                _ => {}
            }
        }

        assert!(
            user_inputs.is_empty(),
            "Seat 0 user_win received unexpected events: {user_inputs:?}"
        );
        assert_eq!(agent_buttons, vec![1, 5, 5]);
        assert_eq!(agent_keys, vec![kc_a, kc_b, kc_c]);
        assert_eq!(unmanaged_buttons, vec![1]);
        assert_eq!(unmanaged_keys, vec![kc_z, kc_a]);

        obs.xinput_xi_set_client_pointer(user_win, agent_master_ptr)
            .unwrap()
            .check()
            .unwrap();
        let seat0_be = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        seat0_be.mouse_move(160.0, 160.0);
        seat0_be.button(CuButton::Left, true);
        seat0_be.button(CuButton::Left, false);
        drop(seat0_be);

        let core_after = obs.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((core_after.root_x, core_after.root_y), (160, 160));
        let cp_user = obs
            .xinput_xi_get_client_pointer(user_win)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            cp_user.deviceid, CORE_MASTER_POINTER_ID,
            "Seat 0 click outside agent_rect must reset ClientPointer to Virtual core pointer"
        );

        let seat0_type = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        assert_eq!(seat0_type.cursor_pos().unwrap(), (160.0, 160.0));
        seat0_type.key(kc_a, true);
        seat0_type.key(kc_a, false);
        drop(seat0_type);
        let mut seat0_got_key = false;
        while let Some(ev) = obs.poll_for_event().unwrap() {
            if let Event::KeyPress(e) = ev
                && e.event == user_win
                && u32::from(e.detail) == kc_a
            {
                seat0_got_key = true;
            }
        }
        assert!(
            seat0_got_key,
            "coordinate-less key after Seat-0 mouse_move must target user_win"
        );

        let switch_be = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        switch_be.mouse_move(2150.0, 1250.0);
        assert_eq!(switch_be.conn_client_ptr.get(), agent_master_ptr);
        switch_be.mouse_move(160.0, 160.0);
        assert_eq!(switch_be.conn_client_ptr.get(), CORE_MASTER_POINTER_ID);
        while obs.poll_for_event().unwrap().is_some() {}
        while agent_obs.poll_for_event().unwrap().is_some() {}
        let mut core_transient_kc = 0u32;
        switch_be.with_transient_keysyms(&[0x20ac], &mut |map| {
            assert_eq!(
                switch_be.conn_client_ptr.get(),
                CORE_MASTER_POINTER_ID,
                "transient keysym bind after Agent -> Core switch must keep ClientPointer on Core"
            );
            core_transient_kc = *map
                .get(&0x20ac)
                .expect("transient keysym must bind on Core");
            switch_be.key(core_transient_kc, true);
            switch_be.key(core_transient_kc, false);
        });
        assert_eq!(
            switch_be.conn_client_ptr.get(),
            CORE_MASTER_POINTER_ID,
            "transient keysym restore after Agent -> Core switch must keep ClientPointer on Core"
        );
        let _ = switch_be.sync();
        let mut core_transient_user = false;
        let mut core_transient_agent = false;
        while let Some(ev) = obs.poll_for_event().unwrap() {
            if let Event::KeyPress(e) = ev
                && u32::from(e.detail) == core_transient_kc
                && e.event == user_win
            {
                core_transient_user = true;
            }
        }
        while let Some(ev) = agent_obs.poll_for_event().unwrap() {
            if let Event::KeyPress(e) = ev
                && u32::from(e.detail) == core_transient_kc
                && e.event == agent_win
            {
                core_transient_agent = true;
            }
        }
        assert!(
            core_transient_user && !core_transient_agent,
            "transient keysym after Agent -> Core switch must type into user_win, not agent_win"
        );
        switch_be.mouse_move(2150.0, 1250.0);
        let _ = switch_be.sync();
        assert_eq!(
            switch_be.conn_client_ptr.get(),
            agent_master_ptr,
            "switching Agent -> Core -> Agent on the same backend must restore ClientPointer"
        );
        assert_eq!(
            obs.query_pointer(root).unwrap().reply().unwrap().root_x,
            160,
            "switching Agent -> Core -> Agent on the same backend must not warp Virtual core pointer"
        );
        drop(switch_be);

        let drag_down = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        drag_down.mouse_move(2200.0, 1300.0);
        drag_down.button(CuButton::Left, true);
        drop(drag_down);

        let drag_move = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        drag_move.mouse_move(160.0, 160.0);
        drop(drag_move);
        let drag_move2 = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        drag_move2.mouse_move(200.0, 200.0);
        drop(drag_move2);
        assert_eq!(
            obs.query_pointer(root).unwrap().reply().unwrap().root_x,
            160,
            "cross-screen drag started on Agent must stay pinned to Agent"
        );

        let drag_up = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        drag_up.button(CuButton::Left, false);
        drop(drag_up);

        let agent_ptr_after_drag = obs
            .xinput_xi_query_pointer(root, agent_master_ptr)
            .unwrap()
            .reply()
            .unwrap();
        assert!(
            agent_ptr_after_drag.buttons.iter().all(|&b| b == 0),
            "cross-screen drag release must release button on Agent pointer"
        );
        while obs.poll_for_event().unwrap().is_some() {}

        let fr_status = Command::new("setxkbmap")
            .args(["-display", &test_display, "fr"])
            .status()
            .expect("setxkbmap must run");
        assert!(fr_status.success(), "setxkbmap fr failed");
        let km_be = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        let _ = km_be.ensure_mpx_for_input();
        let resolved_fr = km_be.resolve_keysyms(&[0x61]);
        assert_ne!(resolved_fr[0].0, 0);
        assert_ne!(
            resolved_fr[0].0, kc_a,
            "French AZERTY layout must remap 'a' onto a different keycode than US"
        );
        let mut saw_both = false;
        km_be.with_transient_keysyms(&[0x20ac], &mut |map| {
            let Some(&kc) = map.get(&0x20ac) else {
                return;
            };
            let agent_has = km_be
                .conn
                .get_keyboard_mapping(kc as u8, 1)
                .unwrap()
                .reply()
                .unwrap()
                .keysyms
                .contains(&0x20ac);
            let agent_ptr = km_be.mpx_devices.get().master_ptr_id.unwrap();
            let _ = km_be
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, CORE_MASTER_POINTER_ID)
                .map(|c| c.ignore_error());
            let core_has = km_be
                .conn
                .get_keyboard_mapping(kc as u8, 1)
                .unwrap()
                .reply()
                .unwrap()
                .keysyms
                .contains(&0x20ac);
            let _ = km_be
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, agent_ptr)
                .map(|c| c.ignore_error());
            saw_both = agent_has && core_has;
        });
        assert!(
            saw_both,
            "transient keysym must be visible on Virtual core keyboard too"
        );
        drop(km_be);
    }

    #[test]
    fn fresh_in_process_state_defaults_coordinate_less_action_to_agent() {
        let (_xvfb, test_display) = spawn_test_xvfb("1920x1080x24");
        let (obs, screen_num) = x11rb::connect(Some(&test_display)).unwrap();
        let root = obs.setup().roots[screen_num].root;
        let agent_atom = obs
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        obs.change_property32(
            PropMode::REPLACE,
            root,
            agent_atom,
            AtomEnum::CARDINAL,
            &[960, 0, 960, 1080],
        )
        .unwrap()
        .check()
        .unwrap();

        let fresh_ro = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        assert_eq!(fresh_ro.cursor_pos().unwrap(), (1440.0, 540.0));
        drop(fresh_ro);

        let fresh_key = CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        let kc_b = fresh_key.resolve_keysyms(&[0x62])[0].0;
        assert_ne!(kc_b, 0);
        fresh_key.key(kc_b, true);
        fresh_key.key(kc_b, false);
        assert_eq!(fresh_key.seat_target.get(), SeatTarget::Agent);
    }

    #[test]
    fn startup_without_agent_screen_logs_once_and_leaves_orphaned_agent_seat_untouched() {
        let (_xvfb, test_display) = spawn_test_xvfb("1920x1080x24");
        let (obs, screen_num) = x11rb::connect(Some(&test_display)).unwrap();
        let root = obs.setup().roots[screen_num].root;
        let agent_atom = obs
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;

        obs.change_property32(
            PropMode::REPLACE,
            root,
            agent_atom,
            AtomEnum::CARDINAL,
            &[960, 0, 960, 1080],
        )
        .unwrap()
        .check()
        .unwrap();
        let init_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert!(init_be.ensure_mpx_for_input().master_ptr_id.is_some());
        drop(init_be);
        obs.delete_property(root, agent_atom)
            .unwrap()
            .check()
            .unwrap();

        let count_agent_masters = || -> usize {
            obs.xinput_xi_query_device(xinput::Device::ALL)
                .unwrap()
                .reply()
                .unwrap()
                .infos
                .iter()
                .filter(|d| {
                    (d.type_ == xinput::DeviceType::MASTER_POINTER
                        || d.type_ == xinput::DeviceType::MASTER_KEYBOARD)
                        && trim_device_name(&d.name).starts_with(b"Agent ")
                })
                .count()
        };
        assert_eq!(count_agent_masters(), 2);

        let no_agent_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert_eq!(no_agent_be.agent_rect, None);
        assert_eq!(no_agent_be.mpx_seat_name, None);
        assert_eq!(count_agent_masters(), 2);
        assert!(with_in_process_seat_state(Some(&test_display), |s| {
            s.orphaned_seat_checked
        }));
        drop(no_agent_be);

        let no_agent_be2 = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        assert_eq!(no_agent_be2.mpx_seat_name, None);
        assert_eq!(count_agent_masters(), 2);
        drop(no_agent_be2);

        with_in_process_seat_state(Some(&test_display), |s| {
            s.held_buttons = 1 << 1;
            s.pressed_seat = SeatTarget::Agent;
            s.last_acting_seat = SeatTarget::Agent;
        });
        let reconciled_be =
            CuX11Backend::connect_with_env(Some(&test_display), Some("on")).unwrap();
        assert_eq!(reconciled_be.pinned_drag_seat(), None);
        drop(reconciled_be);
    }

    #[test]
    fn menus_grabbed_on_both_screens_keep_their_own_pointer_and_keyboard() {
        let (_xvfb, test_display) = spawn_test_xvfb("4096x2400x24");
        let (user_client, screen_num) = x11rb::connect(Some(&test_display)).unwrap();
        let (agent_client, _) = x11rb::connect(Some(&test_display)).unwrap();
        let root = user_client.setup().roots[screen_num].root;

        user_client
            .xinput_xi_query_version(2, 0)
            .unwrap()
            .reply()
            .unwrap();
        agent_client
            .xinput_xi_query_version(2, 0)
            .unwrap()
            .reply()
            .unwrap();

        let agent_atom = user_client
            .intern_atom(false, AGENT_SCREEN_ATOM)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        user_client
            .change_property32(
                PropMode::REPLACE,
                root,
                agent_atom,
                AtomEnum::CARDINAL,
                &[1928, 1088, 1920, 1080],
            )
            .unwrap()
            .check()
            .unwrap();

        let ev_mask = EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::FOCUS_CHANGE;
        let create_mapped =
            |c: &RustConnection, x: i16, y: i16, w: u16, h: u16, override_redirect: bool| -> u32 {
                let wid = c.generate_id().unwrap();
                c.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    wid,
                    root,
                    x,
                    y,
                    w,
                    h,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new()
                        .event_mask(ev_mask)
                        .override_redirect(u32::from(override_redirect)),
                )
                .unwrap()
                .check()
                .unwrap();
                c.map_window(wid).unwrap().check().unwrap();
                wid
            };

        let _user_win = create_mapped(&user_client, 100, 100, 400, 300, false);
        let user_menu = create_mapped(&user_client, 120, 140, 200, 160, true);
        user_client
            .set_input_focus(InputFocus::PARENT, user_menu, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();

        let ptr_xi_mask = [u32::from(
            xinput::XIEventMask::BUTTON_PRESS
                | xinput::XIEventMask::BUTTON_RELEASE
                | xinput::XIEventMask::MOTION,
        )];
        let kbd_xi_mask = [u32::from(
            xinput::XIEventMask::KEY_PRESS | xinput::XIEventMask::KEY_RELEASE,
        )];
        let user_ptr_grab = user_client
            .xinput_xi_grab_device(
                user_menu,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                CORE_MASTER_POINTER_ID,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                false.into(),
                &ptr_xi_mask,
            )
            .unwrap()
            .reply()
            .unwrap();
        let user_kbd_grab = user_client
            .xinput_xi_grab_device(
                user_menu,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                3u16,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                false.into(),
                &kbd_xi_mask,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            user_ptr_grab.status,
            x11rb::protocol::xproto::GrabStatus::SUCCESS
        );
        assert_eq!(
            user_kbd_grab.status,
            x11rb::protocol::xproto::GrabStatus::SUCCESS
        );

        let _agent_win = create_mapped(&agent_client, 2000, 1150, 500, 400, false);
        let cu_be = CuX11Backend::connect_with_env(Some(&test_display), None).unwrap();
        cu_be.mouse_move(2100.0, 1250.0);
        cu_be.button(CuButton::Left, true);
        cu_be.button(CuButton::Left, false);
        let mpx = cu_be.mpx_devices.get();
        let agent_ptr = mpx.master_ptr_id.unwrap();
        let agent_kbd = mpx.master_kbd_id.unwrap();
        let _ = cu_be.conn.get_input_focus().unwrap().reply();

        let agent_menu = create_mapped(&agent_client, 2050, 1200, 220, 180, true);
        agent_client
            .set_input_focus(InputFocus::PARENT, agent_menu, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let agent_ptr_grab = agent_client
            .xinput_xi_grab_device(
                agent_menu,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                agent_ptr,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                false.into(),
                &ptr_xi_mask,
            )
            .unwrap()
            .reply()
            .unwrap();
        let agent_kbd_grab = agent_client
            .xinput_xi_grab_device(
                agent_menu,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                agent_kbd,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                false.into(),
                &kbd_xi_mask,
            )
            .unwrap()
            .reply()
            .unwrap();

        assert_eq!(
            agent_ptr_grab.status,
            x11rb::protocol::xproto::GrabStatus::SUCCESS
        );
        assert_eq!(
            agent_kbd_grab.status,
            x11rb::protocol::xproto::GrabStatus::SUCCESS
        );

        assert_eq!(
            user_client
                .get_input_focus()
                .unwrap()
                .reply()
                .unwrap()
                .focus,
            user_menu
        );
        assert_eq!(
            agent_client
                .get_input_focus()
                .unwrap()
                .reply()
                .unwrap()
                .focus,
            agent_menu
        );
        assert_eq!(
            user_client
                .xinput_xi_get_focus(3u16)
                .unwrap()
                .reply()
                .unwrap()
                .focus,
            user_menu
        );
        assert_eq!(
            agent_client
                .xinput_xi_get_focus(agent_kbd)
                .unwrap()
                .reply()
                .unwrap()
                .focus,
            agent_menu
        );

        while user_client.poll_for_event().unwrap().is_some() {}
        while agent_client.poll_for_event().unwrap().is_some() {}

        let resolved = cu_be.resolve_keysyms(&[0x61, 0x62]);
        let (kc_a, _) = resolved[0];
        let (kc_b, _) = resolved[1];
        assert!(kc_a != 0 && kc_b != 0);

        cu_be.mouse_move(2120.0, 1260.0);
        cu_be.button(CuButton::Left, true);
        cu_be.button(CuButton::Left, false);
        cu_be.key(kc_a, true);
        cu_be.key(kc_a, false);

        cu_be.mouse_move(180.0, 190.0);
        cu_be.button(CuButton::Left, true);
        cu_be.button(CuButton::Left, false);
        cu_be.key(kc_b, true);
        cu_be.key(kc_b, false);

        let _ = agent_client.get_input_focus().unwrap().reply().unwrap();
        let _ = user_client.get_input_focus().unwrap().reply().unwrap();

        let mut agent_got_btn = false;
        let mut agent_got_key = false;
        while let Some(ev) = agent_client.poll_for_event().unwrap() {
            match ev {
                Event::XinputButtonPress(e) if e.event == agent_menu && e.deviceid == agent_ptr => {
                    agent_got_btn = true;
                }
                Event::XinputKeyPress(e)
                    if e.event == agent_menu && e.deviceid == agent_kbd && e.detail == kc_a =>
                {
                    agent_got_key = true;
                }
                _ => {}
            }
        }
        let mut user_got_btn = false;
        let mut user_got_key = false;
        while let Some(ev) = user_client.poll_for_event().unwrap() {
            match ev {
                Event::XinputButtonPress(e)
                    if e.event == user_menu && e.deviceid == CORE_MASTER_POINTER_ID =>
                {
                    user_got_btn = true;
                }
                Event::XinputKeyPress(e)
                    if e.event == user_menu && e.deviceid == 3 && e.detail == kc_b =>
                {
                    user_got_key = true;
                }
                _ => {}
            }
        }
        assert!(agent_got_btn, "agent_menu must receive Agent pointer click");
        assert!(agent_got_key, "agent_menu must receive Agent keyboard key");
        assert!(user_got_btn, "user_menu must receive Seat 0 pointer click");
        assert!(user_got_key, "user_menu must receive Seat 0 keyboard key");

        let _ = agent_client.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, agent_ptr);
        let _ = agent_client.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, agent_kbd);
        let _ = user_client.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, CORE_MASTER_POINTER_ID);
        let _ = user_client.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, 3u16);
    }

    /// A display with the agent screen on its root, and a client on it.
    fn display_with_agent_screen() -> (Xvfb, String, RustConnection, u32) {
        let (server, display) = spawn_test_xvfb("4096x2400x24");
        let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = conn.setup().roots[screen].root;
        let atom = conn.intern_atom(false, AGENT_SCREEN_ATOM).unwrap();
        let atom = atom.reply().unwrap().atom;
        let rect = [1928, 1088, 1920, 1080];
        conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &rect)
            .unwrap()
            .check()
            .unwrap();
        (server, display, conn, root)
    }

    /// A mapped window of `conn` that takes button presses.
    fn clickable(conn: &RustConnection, root: u32, x: i16, y: i16) -> u32 {
        let window = conn.generate_id().unwrap();
        let aux = CreateWindowAux::new()
            .event_mask(EventMask::BUTTON_PRESS)
            .override_redirect(1);
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            x,
            y,
            200,
            150,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &aux,
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        window
    }

    #[test]
    fn a_click_on_the_window_managers_menu_leaves_the_manager_the_users_pointer() {
        let (_server, display, manager, root) = display_with_agent_screen();
        let (program, _) = x11rb::connect(Some(&display)).unwrap();
        let check = clickable(&manager, root, 0, 0);
        let atom = manager
            .intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
            .unwrap();
        let atom = atom.reply().unwrap().atom;
        manager
            .change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &[check])
            .unwrap()
            .check()
            .unwrap();
        let menu = clickable(&manager, root, 2000, 1200);
        let window = clickable(&program, root, 2400, 1200);

        let agent = CuX11Backend::connect_with_env(Some(&display), None).unwrap();
        for (x, y) in [(2450.0, 1250.0), (2050.0, 1250.0)] {
            agent.mouse_move(x, y);
            agent.button(CuButton::Left, true);
            agent.button(CuButton::Left, false);
        }
        agent.sync().unwrap();
        let mpx = agent.mpx_devices.get();
        let pointer_of = |w: u32| {
            let cookie = manager.xinput_xi_get_client_pointer(w).unwrap();
            cookie.reply().unwrap().deviceid
        };
        assert_eq!(pointer_of(window), mpx.master_ptr_id.unwrap());
        assert_eq!(pointer_of(menu), CORE_MASTER_POINTER_ID);
        let focus = manager
            .xinput_xi_get_focus(mpx.master_kbd_id.unwrap())
            .unwrap();
        assert_eq!(focus.reply().unwrap().focus, window);
        manager.get_input_focus().unwrap().reply().unwrap();
        let clicked = std::iter::from_fn(|| manager.poll_for_event().unwrap())
            .any(|e| matches!(e, Event::ButtonPress(e) if e.event == menu));
        assert!(clicked, "the menu gets the click");
    }

    #[test]
    fn the_keymap_is_written_to_the_agents_keyboard_only_where_it_differs() {
        let (_server, display, listener, _root) = display_with_agent_screen();
        let act = || {
            let agent = CuX11Backend::connect_with_env(Some(&display), None).unwrap();
            agent.mouse_move(2000.0, 1200.0);
            agent.mpx_devices.get().master_ptr_id.unwrap()
        };
        let pointer = act();
        listener
            .xinput_xi_set_client_pointer(x11rb::NONE, pointer)
            .unwrap()
            .check()
            .unwrap();
        let told = || {
            listener.get_input_focus().unwrap().reply().unwrap();
            std::iter::from_fn(|| listener.poll_for_event().unwrap())
                .filter(|e| matches!(e, Event::MappingNotify(_)))
                .count()
        };
        told();
        act();
        assert_eq!(told(), 0, "the same keymap once more");
        let french = Command::new("setxkbmap")
            .args(["-display", &display, "fr"])
            .status()
            .expect("setxkbmap on PATH");
        assert!(french.success());
        told();
        act();
        assert_ne!(told(), 0, "the user's new layout");
        act();
        assert_eq!(told(), 0, "and the same one once more");
    }

    #[test]
    fn the_hosts_word_on_the_agent_screen_goes_before_the_root_windows_property() {
        let (_server, _display, conn, root) = display_with_agent_screen();
        let read = |host| read_agent_screen_rect(host, &conn, root, 4096, 2400);
        assert_eq!(read(None), Some((1928, 1088, 1920, 1080)));
        assert_eq!(read(Some(None)), None);
        let own = (2000, 1100, 1280, 800);
        assert_eq!(read(Some(Some(own))), Some(own));
        assert_eq!(read(Some(Some((-1, 0, 1280, 800)))), None);
    }
}
