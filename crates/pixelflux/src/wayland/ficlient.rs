/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `org_kde_kwin_fake_input` client: relative pointer motion and typed keysyms
//! for a nested KWin session.
//!
//! A nested compositor learns the pointer from pixelflux's seat. wlroots sessions
//! bind the seat's `zwp_relative_pointer_v1` and forward each delta to their
//! own relative-pointer clients, so a game under labwc turns with the mouse.
//! KWin's nested backend turns the host seat's motion into absolute-only events
//! and hands its relative-pointer clients — Xwayland's relative device included,
//! which SDL reads under a pointer grab — an empty delta; it binds the host's
//! relative pointer only behind its Right-Ctrl debug lock, which also freezes
//! absolute positioning. KWin has no `zwlr_virtual_pointer_v1` either. What it
//! offers is `org_kde_kwin_fake_input`, whose `pointer_motion` enters KWin's
//! delta path, so a relative move is delivered here as a client of the app
//! compositor, followed by the seat's own absolute move to the same position:
//! KWin sets its pointer from that rather than adding to it, which keeps the
//! two aligned — and realigns a KWin that moved its pointer by itself, as it
//! does when its screens change — while the composited cursor follows the seat
//! as always. Buttons and scrolling keep riding the seat. A compositor that
//! does not advertise the global keeps the seat path for deltas too.
//!
//! KWin has no `zwp_virtual_keyboard_manager_v1` either, so text the seat's
//! keymap cannot spell has no key path into it but this device's
//! `keyboard_keysym` (version 6): KWin presses the keysym's key in its own
//! keymap with the modifiers its level needs, so every toolkit sees a real key
//! ([`type_keysyms`]). A keysym that keymap lacks goes out on a key of a
//! temporary keymap KWin puts back right after the press, which only a toolkit
//! reading each key against the keymap it came with sees (Qt; not Chromium,
//! nor Xwayland's X clients). A `Caps_Lock` the caller asks for is tapped as
//! the Caps Lock key itself. An older KWin leaves the caller its next rung.
//!
//! KWin restricts the global to trusted clients unless
//! `KWIN_WAYLAND_NO_PERMISSION_CHECKS` is set in its environment; a session that
//! withholds it simply never shows the global here. Authentication is requested
//! once after binding, as the protocol requires before any event is honored.
//!
//! The connection is made on its own thread when selkies names the app
//! compositor ([`arm`]), and re-made on demand, rate-limited, after a failure,
//! so the compositor thread only ever performs a non-blocking write per delta.

use std::os::unix::net::UnixStream;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};

use crate::wayland::kdeproto::fake_input::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use crate::wayland::wlclient::{SyncState, bounded_roundtrip, impl_sync_callback};

/// Highest `org_kde_kwin_fake_input` version the bindings describe; `authenticate`
/// and `pointer_motion` are version 1, `keyboard_keysym` version 6.
const FAKE_INPUT_VERSION: u32 = 6;
/// The version that brought `keyboard_keysym`.
const KEYSYM_VERSION: u32 = 6;
/// `wl_keyboard`'s key states, which `keyboard_keysym` takes.
const RELEASED: u32 = 0;
const PRESSED: u32 = 1;
/// The keysym a caller asks the Caps Lock key with, and that key's evdev code.
const CAPS_LOCK_KEYSYM: u32 = 0xFFE5;
const KEY_CAPSLOCK: u32 = 58;
/// A connection that failed (socket not there yet, KWin restarting) is tried again
/// on a relative move this long after the last attempt.
const RETRY_AFTER: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Globals {
    fake_input: Option<OrgKdeKwinFakeInput>,
    sync_done: bool,
}

impl SyncState for Globals {
    fn sync_done_mut(&mut self) -> &mut bool {
        &mut self.sync_done
    }
}
impl_sync_callback!(Globals);

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == "org_kde_kwin_fake_input"
            && state.fake_input.is_none()
        {
            state.fake_input = Some(registry.bind(name, version.min(FAKE_INPUT_VERSION), qh, ()));
        }
    }
}

delegate_noop!(Globals: OrgKdeKwinFakeInput);

struct Device {
    conn: Connection,
    queue: EventQueue<Globals>,
    state: Globals,
    device: OrgKdeKwinFakeInput,
}

impl Device {
    /// Connect to the app compositor and bind its fake-input device; `Ok(None)`
    /// when the compositor answers but does not offer the global.
    fn connect(socket_path: &str) -> Result<Option<Device>, String> {
        let stream =
            UnixStream::connect(socket_path).map_err(|e| format!("connect {socket_path}: {e}"))?;
        let conn = Connection::from_socket(stream).map_err(|e| format!("wayland setup: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = Globals::default();
        bounded_roundtrip(&conn, &mut queue, &mut state)?;
        let Some(device) = state.fake_input.take() else {
            return Ok(None);
        };
        device.authenticate("pixelflux".to_string(), "remote input".to_string());
        // Surfaces a bind or authentication error before the first delta.
        bounded_roundtrip(&conn, &mut queue, &mut state)?;
        Ok(Some(Device {
            conn,
            queue,
            state,
            device,
        }))
    }

    /// Read and dispatch whatever the compositor sent since the last call
    /// (registry changes as screens come and go), so its side never backs up
    /// against an unread socket.
    fn drain(&mut self) -> Result<(), String> {
        if let Some(guard) = self.conn.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(|_| ())
            .map_err(|e| format!("dispatch: {e}"))
    }

    /// Wait for the compositor to have handled everything sent to it before,
    /// on this connection and, as it serves each client in turn, what reached
    /// its other connections before this one: the seat's keys among them.
    fn sync(&mut self) -> Result<(), String> {
        bounded_roundtrip(&self.conn, &mut self.queue, &mut self.state)
    }

    /// Press and release each keysym in order, then wait for the compositor to
    /// have handled them, so keys the seat injects next land after them. A
    /// `Caps_Lock` is tapped as the Caps Lock key itself (`keyboard_key`):
    /// `keyboard_keysym` puts KWin's modifier state back after each key, a
    /// lock it toggled included.
    fn keysyms(&mut self, keysyms: &[u32]) -> Result<(), String> {
        for &keysym in keysyms {
            if keysym == CAPS_LOCK_KEYSYM {
                self.device.keyboard_key(KEY_CAPSLOCK, PRESSED);
                self.device.keyboard_key(KEY_CAPSLOCK, RELEASED);
            } else {
                self.device.keyboard_keysym(keysym, PRESSED);
                self.device.keyboard_keysym(keysym, RELEASED);
            }
        }
        self.sync()
    }

    /// One delta as a non-blocking write, after a [`Self::drain`].
    fn motion(&mut self, dx: f64, dy: f64) -> Result<(), String> {
        self.drain()?;
        self.device.pointer_motion(dx, dy);
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(format!("flush: {e}")),
        }
    }
}

#[derive(Default)]
struct Slot {
    /// The app compositor socket; None means nothing is nested.
    socket: Option<String>,
    device: Option<Device>,
    /// The compositor answered without the global (a wlroots session): the seat
    /// path serves it, and nothing is retried until the socket is re-armed.
    absent: bool,
    connecting: bool,
    /// The device is out typing keysyms ([`type_keysyms`]), whose round trip
    /// waits on KWin, which may itself wait on the compositor thread that
    /// moves the pointer here: the seat carries relative motion meanwhile, and
    /// no second connection starts.
    lent: bool,
    last_attempt: Option<Instant>,
    failure_logged: bool,
    /// Bumped per [`arm`] so a connection still in flight for an older socket
    /// cannot land in the slot.
    generation: u64,
}

fn slot() -> &'static Mutex<Slot> {
    static SLOT: OnceLock<Mutex<Slot>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

fn lock_slot() -> std::sync::MutexGuard<'static, Slot> {
    slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Point the client at the app compositor's socket path (None clears it), dropping
/// any device held on the previous one; the new connection is made off the
/// caller's thread.
pub fn arm(socket_path: Option<String>) {
    let mut s = lock_slot();
    s.socket = socket_path;
    s.device = None;
    s.absent = false;
    s.last_attempt = None;
    s.failure_logged = false;
    s.generation += 1;
    spawn_connect(&mut s);
}

/// Start a connection attempt for the armed socket unless one is running, the
/// compositor is known to lack the global, or the last attempt is too recent.
fn spawn_connect(s: &mut Slot) {
    let Some(sock) = s.socket.clone() else {
        return;
    };
    if s.connecting
        || s.lent
        || s.absent
        || s.last_attempt.is_some_and(|t| t.elapsed() < RETRY_AFTER)
    {
        return;
    }
    s.connecting = true;
    s.last_attempt = Some(Instant::now());
    let generation = s.generation;
    let spawned = std::thread::Builder::new()
        .name("pixelflux-fake-input".into())
        .spawn(move || {
            let outcome = Device::connect(&sock);
            let mut s = lock_slot();
            s.connecting = false;
            if s.generation != generation {
                // Re-armed meanwhile: this result belongs to the old socket, and
                // the new one was held back by the attempt in flight.
                spawn_connect(&mut s);
                return;
            }
            match outcome {
                Ok(Some(device)) => {
                    let what = if device.device.version() >= KEYSYM_VERSION {
                        "relative pointer motion and typed keysyms ride"
                    } else {
                        "relative pointer motion rides"
                    };
                    eprintln!("[FakeInput] {what} org_kde_kwin_fake_input on {sock}");
                    s.device = Some(device);
                    s.failure_logged = false;
                }
                Ok(None) => s.absent = true,
                Err(e) => {
                    if !s.failure_logged {
                        eprintln!("[FakeInput] {sock}: {e}; the seat carries relative motion until it is reachable");
                        s.failure_logged = true;
                    }
                }
            }
        });
    if spawned.is_err() {
        s.connecting = false;
    }
}

/// Deliver one delta through the app compositor's fake-input device. False when
/// no device serves it — nothing armed, a compositor without the global, or KWin
/// not reachable right now — in which case the caller's own seat carries the move.
pub fn pointer_motion_rel(dx: f64, dy: f64) -> bool {
    let mut s = lock_slot();
    if let Some(device) = s.device.as_mut() {
        match device.motion(dx, dy) {
            Ok(()) => return true,
            Err(e) => {
                eprintln!("[FakeInput] {e}; reconnecting");
                s.device = None;
                s.last_attempt = None;
            }
        }
    }
    spawn_connect(&mut s);
    false
}

/// Type `keysyms` through the app compositor's fake-input device, each pressed
/// and released in order, with the device lent out of the slot so the
/// compositor thread's relative moves never wait on KWin. `Ok(false)` when no
/// device serves them — nothing armed, a compositor without the global or
/// older than `keyboard_keysym`, or KWin not reachable right now — and nothing
/// was typed, so the caller takes its next rung; `Err` when the device failed
/// once the keysyms were sent, some of which KWin may have typed. `first` runs
/// once a device is there to type them, before anything is sent on it.
pub fn type_keysyms(keysyms: &[u32], first: impl FnOnce()) -> Result<bool, String> {
    let (mut device, generation) = {
        let mut s = lock_slot();
        let Some(device) = s.device.take_if(|d| d.device.version() >= KEYSYM_VERSION) else {
            if s.device.is_none() {
                spawn_connect(&mut s);
            }
            return Ok(false);
        };
        s.lent = true;
        (device, s.generation)
    };
    first();
    let typed = device
        .sync()
        .map_err(|e| (false, e))
        .and_then(|()| device.keysyms(keysyms).map_err(|e| (true, e)));
    let mut s = lock_slot();
    s.lent = false;
    match typed {
        Ok(()) => {
            if s.generation == generation {
                s.device = Some(device);
            } else {
                spawn_connect(&mut s);
            }
            Ok(true)
        }
        Err((sent, e)) => {
            eprintln!("[FakeInput] {e}; reconnecting");
            s.last_attempt = None;
            spawn_connect(&mut s);
            if sent { Err(e) } else { Ok(false) }
        }
    }
}
