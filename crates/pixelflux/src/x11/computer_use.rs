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

pub use super::mpx_seat::set_agent_screen_rect;
use super::mpx_seat::{
    CORE_MASTER_POINTER_ID, DEFAULT_MPX_SEAT_NAME, MpxSeatDevices, SeatTarget, ServerGrabGuard,
    clamp_i16, client_window_under_pointer, is_same_or_descendant, is_valid_agent_focus_window,
    negotiate_mpx_seat, point_in_rect, probe_existing_mpx_seat, read_agent_screen_rect,
    read_validated_agent_seat_state, reconcile_in_process_seat_state, resolve_mpx_seat_switch,
    select_mpx_seat_name, warp_mpx_pointer, with_in_process_seat_state, write_agent_seat_state,
};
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
        let env_seat = std::env::var("PIXELFLUX_MPX_SEAT").ok();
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
        let agent_rect = read_agent_screen_rect(&conn, root, root_size.0, root_size.1);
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

    /// Lazily ensure the persistent `"Agent"` MPX master seat exists (creating or adopting it
    /// in place).
    fn ensure_mpx_for_input(&self) -> MpxSeatDevices {
        let current = self.mpx_devices.get();
        if current.master_ptr_id.is_some() {
            self.seat_target.set(SeatTarget::Agent);
            return current;
        }
        let Some(seat) = self.mpx_seat_name.as_deref() else {
            self.seat_target.set(SeatTarget::Core);
            return current;
        };
        let Some((mpx, created)) =
            negotiate_mpx_seat(&self.conn, self.root, seat, self.agent_rect, self.root_size)
        else {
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
            let _ = self
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, master_ptr_id)
                .map(|c| c.ignore_error());
            let _ = self.conn.flush();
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

    /// Fire one XTEST fake event on `deviceid` (`0` for core XTEST, or the MPX seat's XTEST
    /// slave pointer/keyboard device) and flush so it reaches the server before the action
    /// layer's inter-event pacing sleep, matching the immediacy of real input.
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
        seq: &mut dyn FnMut(&HashMap<u32, u32>),
    ) -> Result<(), String> {
        let setup = self.conn.setup();
        let (lo, hi) = (setup.min_keycode, setup.max_keycode);
        let agent_ptr_id = self.mpx_devices.get().master_ptr_id;
        let mut chosen: Vec<u32> = Vec::with_capacity(keysyms.len());
        let (span_lo, count, per, bound_syms, map) = {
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
            // Spares are all-NoSymbol keycodes taken DESCENDING from the top of the
            // range. selkies' overlay allocator scans ASCENDING, so the two only meet
            // when nearly every spare on the server is taken; and any held key
            // (selkies' overlay binds included) lives on a BOUND, non-NoSymbol keycode,
            // so an all-NoSymbol spare can never steal a key that is currently down.
            for (i, syms) in reply.keysyms.chunks_exact(per).enumerate().rev() {
                if syms.iter().all(|&s| s == 0) {
                    chosen.push(u32::from(lo) + i as u32);
                    if chosen.len() == keysyms.len() {
                        break;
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
            let span_lo = *chosen.last().unwrap();
            let span_hi = chosen[0];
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
            // Also bind on Virtual core keyboard so apps reading the core keymap translate
            // transient keysyms identically.
            if let Some(agent_ptr_id) = agent_ptr_id {
                let _ = self
                    .conn
                    .xinput_xi_set_client_pointer(x11rb::NONE, CORE_MASTER_POINTER_ID)
                    .map(|c| c.ignore_error());
                if let Ok(Ok(core_reply)) = self
                    .conn
                    .get_keyboard_mapping(span_lo as u8, count)
                    .map(|c| c.reply())
                {
                    let core_per = core_reply.keysyms_per_keycode as usize;
                    if core_per > 0 {
                        let mut core_syms = core_reply.keysyms;
                        for (&sym, &kc) in keysyms.iter().zip(chosen.iter()) {
                            let off = ((kc - span_lo) as usize) * core_per;
                            if off < core_syms.len() {
                                core_syms[off] = sym;
                            }
                            if core_per > 1 && off + 1 < core_syms.len() {
                                core_syms[off + 1] = sym;
                            }
                        }
                        let _ = self
                            .conn
                            .change_keyboard_mapping(
                                count,
                                span_lo as u8,
                                core_per as u8,
                                &core_syms,
                            )
                            .map(|c| c.ignore_error());
                    }
                }
                let _ = self
                    .conn
                    .xinput_xi_set_client_pointer(x11rb::NONE, agent_ptr_id)
                    .map(|c| c.ignore_error());
            }
            // The binding must be live server-side before the first fake press resolves
            // against it.
            self.sync()?;
            (span_lo, count, per, bound_syms, map)
            // Guard drops: ungrab + flush.
        };
        seq(&map);
        // Settle: clients consume the queued MappingNotify + key events and re-fetch the
        // BOUND map before the spares disappear again.
        thread::sleep(TRANSIENT_BIND_SETTLE);
        if let Err(e) = self.restore_transient_binds(span_lo, count, per, &bound_syms, &chosen) {
            eprintln!("[ComputerUse] transient keysym restore failed: {e}");
        }
        Ok(())
    }

    fn restore_transient_binds_on_current_kbd(
        &self,
        span_lo: u32,
        count: u8,
        per: usize,
        bound_syms: &[u32],
        chosen: &[u32],
    ) -> Result<(), String> {
        let reply = self
            .conn
            .get_keyboard_mapping(span_lo as u8, count)
            .map_err(|e| format!("get_keyboard_mapping: {e}"))?
            .reply()
            .map_err(|e| format!("get_keyboard_mapping reply: {e}"))?;
        let cur_per = reply.keysyms_per_keycode as usize;
        if cur_per == 0 || per == 0 {
            return Err("empty keymap".to_string());
        }
        let mut restore = reply.keysyms;
        let mut changed = false;
        for &kc in chosen {
            let sym = bound_syms[((kc - span_lo) as usize) * per];
            let cur = &mut restore[((kc - span_lo) as usize) * cur_per..][..cur_per];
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
                .change_keyboard_mapping(count, span_lo as u8, cur_per as u8, &restore)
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
        span_lo: u32,
        count: u8,
        per: usize,
        bound_syms: &[u32],
        chosen: &[u32],
    ) -> Result<(), String> {
        self.conn
            .grab_server()
            .map_err(|e| format!("grab_server: {e}"))?;
        let _guard = ServerGrabGuard { conn: &self.conn };
        let res =
            self.restore_transient_binds_on_current_kbd(span_lo, count, per, bound_syms, chosen);
        if let Some(agent_ptr_id) = self.mpx_devices.get().master_ptr_id {
            let _ = self
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, CORE_MASTER_POINTER_ID)
                .map(|c| c.ignore_error());
            let _ = self
                .restore_transient_binds_on_current_kbd(span_lo, count, per, bound_syms, chosen);
            let _ = self
                .conn
                .xinput_xi_set_client_pointer(x11rb::NONE, agent_ptr_id)
                .map(|c| c.ignore_error());
        }
        res
    }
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
        if let Ok(cookie) = self.conn.get_input_focus() {
            let _ = cookie.reply();
        }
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
                let _ = self
                    .conn
                    .xinput_xi_set_client_pointer(x11rb::NONE, CORE_MASTER_POINTER_ID)
                    .map(|c| c.ignore_error());
            }
            // detail = 0 makes the motion absolute in root coordinates.
            self.fake_input(MOTION_NOTIFY_EVENT, 0, self.root, rx_i16, ry_i16, 0);
            return;
        }
        let mpx = self.ensure_mpx_for_input();
        // Warp `"Agent pointer"` explicitly with `XIWarpPointer` before `XTestFakeInput` so
        // GTK 3 (`gtk+-3.0 <= 3.24`, `gdk/x11/gdkdevicemanager-xi2.c`, `gdk/x11/gdkwindow-x11.c`)
        // keeps per-master cursor position and XI2 crossing/button state coherent without
        // moving Seat 0's `Virtual core pointer`.
        if let Some(master_ptr_id) = mpx.master_ptr_id {
            self.set_in_process_last_acting_seat(SeatTarget::Agent);
            self.mpx_focus_checked.set(false);
            warp_mpx_pointer(&self.conn, self.root, master_ptr_id, rx, ry);
        } else {
            self.set_in_process_last_acting_seat(SeatTarget::Core);
        }
        // detail = 0 makes the motion absolute in root coordinates.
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
        let _ = self.active_mpx_devices();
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
        if let Err(e) = self.type_with_transient_binds(&unique, seq) {
            eprintln!("[ComputerUse] transient keysym bind failed ({e}); typing without it");
            seq(&HashMap::new());
        }
    }
}
