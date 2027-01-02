/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The X11 backend: the engine's decisions carried out on an X server, the Xvfb a session runs
//! on, from a thread of its own with its own connection.
//!
//! [`Manager`] claims `WM_S0`, redirects the root's substructure, and manages every client the
//! ICCCM way: a client is reparented into a frame window the engine's frame image is painted
//! into, placed and sized as the engine configures it, told its state through `WM_STATE` and
//! `_NET_WM_STATE`, and focused through `set_input_focus` and `WM_TAKE_FOCUS`. EWMH is served to
//! the level a desktop and the applications read: the supporting check window, the client lists,
//! the active window, the workarea from the docks' struts, the frame extents, the allowed
//! actions, `_NET_WM_MOVERESIZE`, `_NET_MOVERESIZE_WINDOW`, `_NET_CLOSE_WINDOW`,
//! `_NET_ACTIVE_WINDOW`, `_NET_SHOWING_DESKTOP`, and the window types and states. RandR's
//! monitors are the engine's outputs, followed live through its notifications, so no restart
//! re-reads a layout.
//!
//! Input reaches the engine as the X server reports it: the frames' own button and motion
//! events, the root's buttons where no client lies, the key chords grabbed on the root for the
//! bindings, and the buttons grabbed on each client for the bindings that act inside a client
//! (a click to focus, Alt and a drag to move), replayed to the client when the engine passes
//! them. While a menu or the Alt-Tab list is open the pointer and the keyboard are grabbed, so
//! the engine sees every event until it closes them.
//!
//! The server composites nothing, so an effect that scales a live window on Wayland is a frame
//! moving without its client here: a minimize shrinks the empty frame toward the taskbar and a
//! restore grows it back before the client is shown again; a map fades nothing.
//!
//! The engine works in logical coordinates on every backend, so the manager converts at the
//! server's edge with the session's integer scale: the one `Xft.dpi` in the root's resource
//! database names, the resource the server writes for a display's density and the toolkits
//! size themselves by. Geometry read from the server (monitors, struts, a client's requested
//! rectangle, its size hints, the pointer) is divided by it, geometry sent (frames, clients,
//! overlays, the EWMH extents and workarea) multiplied, and the engine draws its frames and
//! menus at that scale, so the decorations keep pace with the applications where openbox
//! leaves them a quarter their size. A scale change keeps every client's pixel size and
//! re-dresses it, since only the applications that read the resource rescale themselves.
//!
//! A panic in the engine or the manager would end the thread and, with it, the shell's
//! supervision, so the thread catches it as the Wayland compositor catches a panic in its policy:
//! every client is handed back to the root as it stands, the connection closes (which releases
//! `WM_S0` and every grab, and maps what the save-set still holds), and the thread goes on
//! supervising the shell alone, so a window-manager bug leaves the session unmanaged rather than
//! without its desktop.

pub mod frame;
pub mod props;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use pixelflux::chop::MAX_SHAPE_RECTS;
use pixelflux::wm::{
    Command, DesktopView, Event, Extents, Frame, KeyEvent, Modifiers, OutputInfo, POPUP_IDS, PointerEvent,
    PointerKind, PopupView, Rect, Request, ResizeEdge, Size, SizeHints, States, Transform, Under, Verdict,
    WindowId, WindowPolicy, WindowType,
};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    GrabMode, InputFocus, ModMask, PropMode, SetMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::{Event as XEvent, shape, shape::ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use self::frame::{FrameWindow, OverlayWindow, Visual};
use self::props::{Atoms, Props, Strut};
use crate::config::Backend;
use crate::core::Engine;
use crate::session::{SessionControl, SessionEnv, ShellSupervisor};

/// Largest integer scale honored from `Xft.dpi`, the same cap the desktop shell applies.
const MAX_SCALE: i32 = 4;

/// The manager's name on the supporting check window, which clients read to decide how to
/// behave: Chromium and Electron draw their own frame only under a window manager they know by
/// this name and ask for a server frame under any other, so the manager answers to the name of
/// the one whose configuration and behavior it carries rather than an unknown one.
const NET_WM_NAME: &str = "Openbox";
/// The `_NET_WM_DESKTOP` value of a window on every desktop.
const ALL_DESKTOPS: u32 = 0xffff_ffff;

/// The session's integer scale from the `Xft.dpi` resource in the root's database, 1 without
/// one; 96 dots an inch is scale 1, with the rounding the shell uses so the two agree.
fn read_scale(conn: &RustConnection) -> i32 {
    let Ok(db) = x11rb::resource_manager::new_from_default(conn) else {
        return 1;
    };
    let dpi: Option<f64> = db.get_value("Xft.dpi", "Xft.Dpi").ok().flatten();
    dpi.map(|d| ((d + 48.0) / 96.0) as i32)
        .unwrap_or(1)
        .clamp(1, MAX_SCALE)
}

/// Linux event codes of the pointer buttons the engine reads.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Keysyms of the modifier keys the modifier map is read by.
const XK_ALT_L: u32 = 0xffe9;
const XK_META_L: u32 = 0xffe7;
const XK_SUPER_L: u32 = 0xffeb;
const XK_HYPER_L: u32 = 0xffed;
const XK_NUM_LOCK: u32 = 0xff7f;
const XK_SCROLL_LOCK: u32 = 0xff14;

/// The keyboard as the core protocol describes it: the keysyms of each keycode and which
/// modifier bits the Alt, Super, and lock keys set.
struct Keymap {
    min_keycode: u8,
    per_keycode: usize,
    keysyms: Vec<u32>,
    alt: u16,
    logo: u16,
    num_lock: u16,
    scroll_lock: u16,
}

impl Keymap {
    fn read(conn: &RustConnection) -> Result<Keymap, String> {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let mapping = conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let modifiers = conn
            .get_modifier_mapping()
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let mut keymap = Keymap {
            min_keycode: min,
            per_keycode: mapping.keysyms_per_keycode as usize,
            keysyms: mapping.keysyms,
            alt: 0,
            logo: 0,
            num_lock: 0,
            scroll_lock: 0,
        };
        keymap.read_modifier_map(&modifiers.keycodes, modifiers.keycodes_per_modifier() as usize);
        Ok(keymap)
    }

    /// Resolve modifier bits from a core-protocol modifier mapping reply.
    ///
    /// Prefer `Alt_L` over `Meta_L` and `Super_L` over `Hyper_L` rather than ORing them
    /// together: standard XKB layouts put `Hyper_L` on `Mod3` and `Super_L` on `Mod4`, and
    /// combining both produces a `Mod3|Mod4` mask that never matches a plain Super press.
    fn read_modifier_map(&mut self, keycodes: &[u8], per: usize) {
        let mut alt = 0u16;
        let mut meta = 0u16;
        let mut super_mask = 0u16;
        let mut hyper = 0u16;
        for (index, chunk) in keycodes.chunks(per.max(1)).enumerate().take(8) {
            let mask = 1u16 << index;
            for &keycode in chunk {
                if keycode == 0 {
                    continue;
                }
                for sym in self.syms_of(keycode) {
                    match sym {
                        XK_ALT_L => alt |= mask,
                        XK_META_L => meta |= mask,
                        XK_SUPER_L => super_mask |= mask,
                        XK_HYPER_L => hyper |= mask,
                        XK_NUM_LOCK => self.num_lock |= mask,
                        XK_SCROLL_LOCK => self.scroll_lock |= mask,
                        _ => {}
                    }
                }
            }
        }
        self.alt = if alt != 0 {
            alt
        } else if meta != 0 {
            meta
        } else {
            ModMask::M1.into()
        };
        self.logo = if super_mask != 0 {
            super_mask
        } else if hyper != 0 {
            hyper
        } else {
            ModMask::M4.into()
        };
    }

    /// The keysyms of a keycode, level 0 first.
    fn syms_of(&self, keycode: u8) -> Vec<u32> {
        if keycode < self.min_keycode || self.per_keycode == 0 {
            return Vec::new();
        }
        let start = (keycode - self.min_keycode) as usize * self.per_keycode;
        self.keysyms
            .get(start..start + self.per_keycode)
            .map(|s| s.iter().copied().filter(|k| *k != 0).collect())
            .unwrap_or_default()
    }

    /// The keysym a key produces: the shifted one with Shift held where the keycode has one.
    fn keysym(&self, keycode: u8, shift: bool) -> (u32, u32) {
        let syms = self.syms_of(keycode);
        let base = syms.first().copied().unwrap_or(0);
        let shifted = if shift {
            syms.get(1).copied().unwrap_or(base)
        } else {
            base
        };
        (shifted, base)
    }

    /// The keycodes producing a keysym at level 0 or 1, letters case aside.
    fn keycodes_for(&self, keysym: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let count = self.keysyms.len() / self.per_keycode.max(1);
        for i in 0..count {
            let keycode = self.min_keycode as usize + i;
            if keycode > 255 {
                break;
            }
            let syms = self.syms_of(keycode as u8);
            if syms
                .iter()
                .take(2)
                .any(|s| crate::config::lower_keysym(*s) == keysym)
            {
                out.push(keycode as u8);
            }
        }
        out
    }

    /// The engine's modifiers for an X state mask.
    fn modifiers(&self, state: u16) -> Modifiers {
        Modifiers {
            shift: state & u16::from(ModMask::SHIFT) != 0,
            ctrl: state & u16::from(ModMask::CONTROL) != 0,
            alt: state & self.alt != 0,
            logo: state & self.logo != 0,
            caps_lock: state & u16::from(ModMask::LOCK) != 0,
            num_lock: state & self.num_lock != 0,
        }
    }

    /// The X modifier mask of a bind's modifiers.
    fn mask(&self, modifiers: Modifiers) -> u16 {
        let mut mask = 0u16;
        if modifiers.shift {
            mask |= u16::from(ModMask::SHIFT);
        }
        if modifiers.ctrl {
            mask |= u16::from(ModMask::CONTROL);
        }
        if modifiers.alt {
            mask |= self.alt;
        }
        if modifiers.logo {
            mask |= self.logo;
        }
        mask
    }

    /// The lock masks a grab is repeated with, so a bind works with Num Lock or Caps Lock on.
    fn lock_variants(&self) -> Vec<u16> {
        let caps = u16::from(ModMask::LOCK);
        let mut variants = vec![0, caps];
        if self.num_lock != 0 {
            variants.push(self.num_lock);
            variants.push(self.num_lock | caps);
        }
        variants
    }
}

/// One managed client.
struct Client {
    id: WindowId,
    window: Window,
    frame: FrameWindow,
    /// The frame image last drawn, painted again after an effect.
    last_frame: Option<Frame>,
    extents: Extents,
    rect: Rect,
    states: States,
    mapped: bool,
    /// Unmaps of the client the manager caused, which are not withdrawals.
    ignore_unmaps: u32,
    protocols: Vec<xproto::Atom>,
    strut: Option<props::Reservation>,
    /// Whether the client is unmapped for an effect or a shade, its frame shown alone.
    client_hidden: bool,
    shaded: bool,
    net_states: Vec<xproto::Atom>,
}

/// A mapped override-redirect window, which the manager leaves alone and only describes.
struct Popup {
    window: Window,
    /// In the server's pixels.
    pixels: Rect,
    window_type: WindowType,
    parent: Option<WindowId>,
}

/// The handle the server keeps: stopping it ends the manager's thread.
pub struct ManagerHandle {
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    remote: Remote,
}

/// What another thread asks of the manager's thread.
enum Ask {
    /// The desktop as the engine holds it.
    View(mpsc::Sender<DesktopView>),
    /// A request about a window, answered with whether the window is managed.
    Request(WindowId, Request, mpsc::Sender<bool>),
    /// The server's ask for the desktop or the application alone, answered once the engine
    /// has run it.
    DesktopMode(bool, mpsc::Sender<bool>),
    /// Whether a client shows the windows apart, answered once the engine knows.
    ShownApart(bool, mpsc::Sender<bool>),
    /// In-process agent-screen pixel rectangle update from the hosting server.
    AgentScreen(Option<Rect>, Option<mpsc::Sender<bool>>),
}

/// How another thread reaches the manager's thread: what it asks goes on a channel and a byte
/// on a pipe the thread polls beside its X connection, so the answer does not wait for the next
/// X event or timer. Every call blocks until that thread answers, for two seconds at most.
#[derive(Clone)]
pub struct Remote {
    sender: mpsc::Sender<Ask>,
    wake: Arc<UnixStream>,
}

impl Remote {
    fn ask<T>(&self, ask: Ask, answer: mpsc::Receiver<T>) -> Option<T> {
        self.sender.send(ask).ok()?;
        (&*self.wake).write_all(&[0]).ok()?;
        answer.recv_timeout(Duration::from_secs(2)).ok()
    }

    /// The desktop as the engine holds it, in the engine's logical coordinates, which the
    /// session's scale ([`pixelflux::wm::OutputInfo::scale`]) multiplies into the server's
    /// pixels. `None` once the manager's thread has ended, or where it does not answer in time.
    pub fn view(&self) -> Option<DesktopView> {
        let (reply, answer) = mpsc::channel();
        self.ask(Ask::View(reply), answer)
    }

    /// Ask the engine to act on a window (activate, close, minimize, and the like), as a
    /// taskbar asks. False for a window the manager does not manage, and where it does not
    /// answer.
    pub fn request(&self, id: WindowId, request: Request) -> bool {
        let (reply, answer) = mpsc::channel();
        self.ask(Ask::Request(id, request, reply), answer)
            .unwrap_or(false)
    }

    /// Ask the engine for the session's desktop or its application alone
    /// ([`Event::DesktopMode`]), which it grants where the session allows the server's switch.
    /// False where the manager does not answer.
    pub fn desktop_mode(&self, on: bool) -> bool {
        let (reply, answer) = mpsc::channel();
        self.ask(Ask::DesktopMode(on, reply), answer).unwrap_or(false)
    }

    /// Tell the engine whether a client shows each window as one of its own
    /// ([`Event::ShownApart`]). False where the manager does not answer.
    pub fn shown_apart(&self, on: bool) -> bool {
        let (reply, answer) = mpsc::channel();
        self.ask(Ask::ShownApart(on, reply), answer).unwrap_or(false)
    }

    /// Set the active agent-screen pixel rectangle in-process (`None` disables it), blocking until
    /// the manager's thread applies the update.
    pub fn set_agent_screen(&self, rect: Option<Rect>) -> bool {
        let (reply, answer) = mpsc::channel();
        self.ask(Ask::AgentScreen(rect, Some(reply)), answer)
            .unwrap_or(false)
    }

    /// Push the active agent-screen pixel rectangle in-process without waiting for a reply, safe
    /// to call while the caller holds an X server grab.
    pub fn notify_agent_screen(&self, rect: Option<Rect>) -> bool {
        if self.sender.send(Ask::AgentScreen(rect, None)).is_err() {
            return false;
        }
        (&*self.wake).write_all(&[0]).is_ok()
    }
}

impl ManagerHandle {
    /// What reaches this manager from any thread.
    pub fn remote(&self) -> Remote {
        self.remote.clone()
    }

    /// Ask the manager to stop and wait for its thread.
    pub fn stop(mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ManagerHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

/// How often the server's time is read, a millisecond apart, for one later than the last focus:
/// it counts in milliseconds.
const FOCUS_READS: usize = 5;

/// The focus transfer still awaiting confirmation from the X server.
#[derive(Clone, Copy)]
enum FocusHandoff {
    /// The client offered focus may accept in one of its windows.
    Offered(WindowId),
    /// Once accepted, the client can give focus back to the previous active window.
    ReturnTo(WindowId),
}

/// A press replayed to a client, tracked until it climbs to the frame or another grab takes over.
#[derive(Clone, Copy)]
struct Replayed {
    button: u8,
    time: u32,
    climbed: bool,
}

/// The window manager on an X server.
pub struct Manager {
    conn: RustConnection,
    root: Window,
    screen: usize,
    atoms: Atoms,
    visual: Visual,
    engine: Engine,
    check_window: Window,
    clients: HashMap<Window, Client>,
    by_id: HashMap<WindowId, Window>,
    next_id: WindowId,
    overlays: BTreeMap<u32, OverlayWindow>,
    cursors: Option<x11rb::cursor::Handle>,
    cursor_cache: HashMap<&'static str, xproto::Cursor>,
    keymap: Keymap,
    grabbed_keys: Vec<(u8, u16)>,
    grabbed: bool,
    outputs: Vec<OutputInfo>,
    /// The name of every monitor seen, whose place here is its output's id ([`output_id`]).
    output_names: Vec<String>,
    wake_at: Option<Instant>,
    last_time: u32,
    /// The time the event being handled carries; `CurrentTime` while handling one that carries
    /// none, and outside events.
    event_time: u32,
    /// Events read while waiting for the server's time ([`Manager::server_time`]), handled
    /// ahead of any read after them.
    deferred: VecDeque<XEvent>,
    /// The stamp of the last focus the manager set, `CurrentTime` before the first.
    focus_time: u32,
    /// The stamp of the last Seat-1 (`Agent keyboard`) focus the manager set.
    agent_focus_time: u32,
    /// The press last replayed to a client, until its climbed release arrives.
    replayed: Option<Replayed>,
    focus: Option<WindowId>,
    focus_handoff: Option<FocusHandoff>,
    shell: Option<ShellSupervisor>,
    running: Arc<AtomicBool>,
    /// Frames shown plainly for an effect, with the client rectangle they return to.
    effects: HashMap<WindowId, Transform>,
    /// Button grabs on clients, so a client is not grabbed twice.
    client_grabs: Vec<(u8, u16)>,
    /// The session's integer scale: logical coordinates times this are the server's pixels.
    scale: i32,
    /// Whether the pointer is grabbed for a move or resize a client asked for through
    /// `_NET_WM_MOVERESIZE`, where no frame press holds it; released with the engine's grab.
    moveresize_grab: bool,
    /// The mapped override-redirect windows of other clients, in the order they were mapped,
    /// which is the order they lie in as long as none restacks itself.
    popups: Vec<Popup>,
    /// What other threads ask ([`Remote`]) and the pipe that wakes the loop for them; absent
    /// until [`spawn`] hands them over.
    queries: Option<(mpsc::Receiver<Ask>, UnixStream)>,
    /// Whether XInput2 (>= 2.0) is available on this X connection.
    has_xi2: bool,
    /// Authoritative in-process agent-screen pixel rectangle pushed by `selkies` (`None` when
    /// running standalone so root `_SELKIES_AGENT_SCREEN` acts as fallback).
    in_process_agent_screen: Option<Option<Rect>>,
    /// Live `_SELKIES_AGENT_SCREEN` bounding box on the root window in server pixels.
    agent_screen_px: Option<Rect>,
    /// XInput2 MPX master pointer and keyboard ids for `"Agent"`, plus Seat 0 core masters.
    agent_master_ptr: Option<u16>,
    agent_master_kbd: Option<u16>,
    core_master_ptr: u16,
    core_master_kbd: u16,
    /// Last published `_SELKIES_AGENT_WINDOWS` list on root, to avoid redundant writes.
    published_agent_windows: Vec<Window>,
    /// Press replayed to an agent-screen client, so its climbed frame press is skipped.
    agent_replayed: Option<Replayed>,
    /// Last published `on_agent_screen` state per managed X11 window.
    client_agent_flags: HashMap<Window, bool>,
    /// Last applied `XISetClientPointer` master device per X11 connection (`resource_id_base`), and
    /// whether the connection had a window on the agent screen then. Computer Use gives a program
    /// it clicks the agent's pointer too, so each is applied anew as the latter changes and after
    /// every click of the agent ([`Manager::recheck_client_pointer`]).
    client_ptr_by_conn: HashMap<u32, (u16, bool)>,
}

/// Start the manager on `display`, with the session environment programs are started in and
/// the session's mode, which decides when the shell it supervises runs. Fails where the display
/// cannot be reached or another window manager runs there.
pub fn spawn(
    display: &str,
    env: Arc<Mutex<SessionEnv>>,
    control: Arc<SessionControl>,
) -> Result<ManagerHandle, String> {
    spawn_inner(display, env, control, None, None)
}

/// [`spawn`] for a server that makes the agent screen itself: `agent_screen` is its pixel
/// rectangle, or none, and the root window's property, which any program can write and which
/// stands also while the agent's seat is turned off, is never read.
pub fn spawn_hosted(
    display: &str,
    env: Arc<Mutex<SessionEnv>>,
    control: Arc<SessionControl>,
    agent_screen: Option<Rect>,
) -> Result<ManagerHandle, String> {
    spawn_inner(display, env, control, None, Some(agent_screen))
}

/// Start the manager on `display` with an explicit configuration (isolated from host config files).
pub fn spawn_with_config(
    display: &str,
    env: Arc<Mutex<SessionEnv>>,
    control: Arc<SessionControl>,
    config: crate::config::Config,
) -> Result<ManagerHandle, String> {
    spawn_inner(display, env, control, Some(config), None)
}

fn spawn_inner(
    display: &str,
    env: Arc<Mutex<SessionEnv>>,
    control: Arc<SessionControl>,
    config: Option<crate::config::Config>,
    hosted: Option<Option<Rect>>,
) -> Result<ManagerHandle, String> {
    let running = Arc::new(AtomicBool::new(true));
    let mut manager =
        Manager::connect_with_config(display, env.clone(), control.clone(), running.clone(), config)?;
    manager.shell = Some(ShellSupervisor::new(env, control));
    if let Some(rect) = hosted {
        manager.in_process_agent_screen = Some(manager.within_root(rect));
    }
    let (sender, receiver) = mpsc::channel();
    let (wake, woken) = UnixStream::pair().map_err(|e| e.to_string())?;
    woken.set_nonblocking(true).map_err(|e| e.to_string())?;
    manager.queries = Some((receiver, woken));
    let remote = Remote {
        sender,
        wake: Arc::new(wake),
    };
    let flag = running.clone();
    let thread = std::thread::Builder::new()
        .name("selkies-wm-x11".to_string())
        .spawn(move || {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| manager.run())) {
                log::error!(
                    target: "wm",
                    "the window manager panicked ({}); windows are left unmanaged from here on",
                    panic_message(payload.as_ref())
                );
                let shell = manager.shell.take();
                let _ = catch_unwind(AssertUnwindSafe(|| manager.shutdown()));
                drop(manager);
                if let Some(shell) = shell {
                    supervise_shell(shell, &flag);
                }
            }
            flag.store(false, Ordering::Relaxed);
        })
        .map_err(|e| e.to_string())?;
    Ok(ManagerHandle {
        running,
        thread: Some(thread),
        remote,
    })
}

/// What a panic said, for its log line.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("no message")
}

/// Keep the shell running once the manager is gone, until the handle stops the thread.
fn supervise_shell(mut shell: ShellSupervisor, running: &AtomicBool) {
    while running.load(Ordering::Relaxed) {
        let next = shell.poll(Instant::now());
        let wait = next.saturating_duration_since(Instant::now());
        std::thread::sleep(wait.clamp(Duration::from_millis(200), Duration::from_secs(1)));
    }
}

/// Everything the manager publishes in `_NET_SUPPORTED`.
fn supported(a: &Atoms) -> Vec<xproto::Atom> {
    vec![
        a._NET_SUPPORTING_WM_CHECK,
        a._NET_WM_NAME,
        a._NET_CLIENT_LIST,
        a._NET_CLIENT_LIST_STACKING,
        a._NET_ACTIVE_WINDOW,
        a._NET_CLOSE_WINDOW,
        a._NET_WORKAREA,
        a._NET_DESKTOP_GEOMETRY,
        a._NET_DESKTOP_VIEWPORT,
        a._NET_NUMBER_OF_DESKTOPS,
        a._NET_CURRENT_DESKTOP,
        a._NET_DESKTOP_NAMES,
        a._NET_SHOWING_DESKTOP,
        a._NET_WM_DESKTOP,
        a._NET_WM_STATE,
        a._NET_WM_STATE_MODAL,
        a._NET_WM_STATE_MAXIMIZED_VERT,
        a._NET_WM_STATE_MAXIMIZED_HORZ,
        a._NET_WM_STATE_SHADED,
        a._NET_WM_STATE_SKIP_TASKBAR,
        a._NET_WM_STATE_SKIP_PAGER,
        a._NET_WM_STATE_HIDDEN,
        a._NET_WM_STATE_FULLSCREEN,
        a._NET_WM_STATE_ABOVE,
        a._NET_WM_STATE_BELOW,
        a._NET_WM_STATE_DEMANDS_ATTENTION,
        a._NET_WM_STATE_FOCUSED,
        a._NET_WM_WINDOW_TYPE,
        a._NET_WM_WINDOW_TYPE_DESKTOP,
        a._NET_WM_WINDOW_TYPE_DOCK,
        a._NET_WM_WINDOW_TYPE_TOOLBAR,
        a._NET_WM_WINDOW_TYPE_MENU,
        a._NET_WM_WINDOW_TYPE_UTILITY,
        a._NET_WM_WINDOW_TYPE_SPLASH,
        a._NET_WM_WINDOW_TYPE_DIALOG,
        a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
        a._NET_WM_WINDOW_TYPE_POPUP_MENU,
        a._NET_WM_WINDOW_TYPE_TOOLTIP,
        a._NET_WM_WINDOW_TYPE_NOTIFICATION,
        a._NET_WM_WINDOW_TYPE_COMBO,
        a._NET_WM_WINDOW_TYPE_DND,
        a._NET_WM_WINDOW_TYPE_NORMAL,
        a._NET_WM_ALLOWED_ACTIONS,
        a._NET_WM_ACTION_MOVE,
        a._NET_WM_ACTION_RESIZE,
        a._NET_WM_ACTION_MINIMIZE,
        a._NET_WM_ACTION_SHADE,
        a._NET_WM_ACTION_MAXIMIZE_HORZ,
        a._NET_WM_ACTION_MAXIMIZE_VERT,
        a._NET_WM_ACTION_FULLSCREEN,
        a._NET_WM_ACTION_CLOSE,
        a._NET_WM_ACTION_ABOVE,
        a._NET_WM_ACTION_BELOW,
        a._NET_WM_STRUT,
        a._NET_WM_STRUT_PARTIAL,
        a._NET_WM_MOVERESIZE,
        a._NET_MOVERESIZE_WINDOW,
        a._NET_REQUEST_FRAME_EXTENTS,
        a._NET_FRAME_EXTENTS,
        a._NET_WM_PING,
        a._NET_WM_PID,
        a._NET_WM_ICON,
        a._SELKIES_AGENT_SCREEN,
        a._SELKIES_AGENT_WINDOWS,
        a._SELKIES_AGENT_SEAT_STATE,
        a._SELKIES_AGENT_PINNED_WINDOW,
        a._SELKIES_MOVE_TO_AGENT,
    ]
}

impl Manager {
    fn connect_with_config(
        display: &str,
        env: Arc<Mutex<SessionEnv>>,
        control: Arc<SessionControl>,
        running: Arc<AtomicBool>,
        config: Option<crate::config::Config>,
    ) -> Result<Manager, String> {
        let (conn, screen) = RustConnection::connect(Some(display)).map_err(|e| format!("{display}: {e}"))?;
        let screen_info = conn.setup().roots.get(screen).ok_or("no screen")?.clone();
        let root = screen_info.root;
        let atoms = Atoms::new(&conn)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if let Some(owner) = conn
            .get_selection_owner(atoms.WM_S0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.owner)
            .filter(|o| *o != 0)
        {
            log::warn!(target: "wm", "{display}: another window manager owns WM_S0 (window {owner:#x}); taking the screen over");
        }
        let root_mask = EventMask::SUBSTRUCTURE_REDIRECT
            | EventMask::SUBSTRUCTURE_NOTIFY
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::FOCUS_CHANGE;
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(root_mask))
            .map_err(|e| e.to_string())?
            .check()
            .map_err(|e| format!("{display}: the root's substructure is redirected already ({e}); another window manager runs"))?;
        let check_window = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_window(
            0,
            check_window,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .map_err(|e| e.to_string())?;
        conn.set_selection_owner(check_window, atoms.WM_S0, x11rb::CURRENT_TIME)
            .map_err(|e| e.to_string())?;
        conn.change_window_attributes(
            check_window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| e.to_string())?;
        let props = Props {
            conn: &conn,
            atoms: &atoms,
        };
        props.set32(
            root,
            atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            &[check_window],
        );
        props.set32(
            check_window,
            atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            &[check_window],
        );
        props.set_text(check_window, atoms._NET_WM_NAME, NET_WM_NAME);
        props.set32(root, atoms._NET_SUPPORTED, AtomEnum::ATOM, &supported(&atoms));
        props.set32(root, atoms._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL, &[1]);
        props.set32(root, atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, &[0]);
        props.set32(root, atoms._NET_DESKTOP_VIEWPORT, AtomEnum::CARDINAL, &[0, 0]);
        props.set32(root, atoms._NET_SHOWING_DESKTOP, AtomEnum::CARDINAL, &[0]);
        props.set32(root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, &[0]);
        props.set32(root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, &[]);
        props.set32(root, atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW, &[]);
        props.set32(root, atoms._SELKIES_AGENT_WINDOWS, AtomEnum::WINDOW, &[]);
        props.set_text(root, atoms._NET_DESKTOP_NAMES, "Desktop");
        // Raw key presses tell the manager of every key the session presses, which its grabs
        // alone do not: a bind on a bare modifier runs on the modifier's release only when no
        // other key was pressed meanwhile, and that key goes to the client, never to a grab.
        let has_xi2 = conn
            .extension_information(xinput::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && conn
                .xinput_xi_query_version(2, 0)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
        if has_xi2 {
            let _ = conn.xinput_xi_select_events(
                root,
                &[
                    xinput::EventMask {
                        deviceid: xinput::Device::ALL_MASTER.into(),
                        mask: vec![xinput::XIEventMask::RAW_KEY_PRESS],
                    },
                    xinput::EventMask {
                        deviceid: xinput::Device::ALL.into(),
                        mask: vec![xinput::XIEventMask::HIERARCHY],
                    },
                ],
            );
        }
        let _ = conn.randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        );
        let _ = conn.shape_query_version();
        let keymap = Keymap::read(&conn)?;
        let cursors = load_cursor_handle(&conn, screen);
        conn.flush().map_err(|e| e.to_string())?;
        let launcher = Box::new(crate::session::ShellLauncher::new(env, control));
        let engine = match config {
            Some(config) => Engine::with_config(Backend::X11, launcher, config),
            None => Engine::new(Backend::X11, launcher),
        };
        let visual = Visual {
            depth: screen_info.root_depth,
            visual: screen_info.root_visual,
            root,
        };
        let scale = read_scale(&conn);
        log::info!(target: "wm", "managing the windows on {display}: {}x{} at scale {scale}", screen_info.width_in_pixels, screen_info.height_in_pixels);
        Ok(Manager {
            conn,
            root,
            screen,
            atoms,
            visual,
            engine,
            check_window,
            clients: HashMap::new(),
            by_id: HashMap::new(),
            next_id: 1,
            overlays: BTreeMap::new(),
            cursors,
            cursor_cache: HashMap::new(),
            keymap,
            grabbed_keys: Vec::new(),
            grabbed: false,
            outputs: Vec::new(),
            output_names: Vec::new(),
            wake_at: None,
            last_time: x11rb::CURRENT_TIME,
            event_time: x11rb::CURRENT_TIME,
            deferred: VecDeque::new(),
            popups: Vec::new(),
            focus_time: x11rb::CURRENT_TIME,
            agent_focus_time: x11rb::CURRENT_TIME,
            replayed: None,
            focus: None,
            focus_handoff: None,
            shell: None,
            running,
            effects: HashMap::new(),
            client_grabs: Vec::new(),
            scale,
            moveresize_grab: false,
            queries: None,
            has_xi2,
            in_process_agent_screen: None,
            agent_screen_px: None,
            agent_master_ptr: None,
            agent_master_kbd: None,
            core_master_ptr: 2,
            core_master_kbd: 3,
            published_agent_windows: Vec::new(),
            agent_replayed: None,
            client_agent_flags: HashMap::new(),
            client_ptr_by_conn: HashMap::new(),
        })
    }

    fn props(&self) -> Props<'_> {
        Props {
            conn: &self.conn,
            atoms: &self.atoms,
        }
    }

    // ---- scale ---------------------------------------------------------------------------------

    /// A pixel position in logical coordinates, rounded toward the origin.
    fn logical_pos(&self, v: i32) -> i32 {
        v.div_euclid(self.scale)
    }

    /// A pixel length in logical units, rounded up so a client is never given less than it
    /// asked for.
    fn logical_len(&self, v: i32) -> i32 {
        (v + self.scale - 1).div_euclid(self.scale)
    }

    /// A pixel rectangle in logical coordinates.
    fn to_logical(&self, r: Rect) -> Rect {
        Rect::new(
            self.logical_pos(r.x),
            self.logical_pos(r.y),
            self.logical_len(r.w),
            self.logical_len(r.h),
        )
    }

    /// A logical rectangle in pixels.
    fn to_pixels(&self, r: Rect) -> Rect {
        Rect::new(
            r.x * self.scale,
            r.y * self.scale,
            r.w * self.scale,
            r.h * self.scale,
        )
    }

    /// Logical extents in pixels.
    fn px_extents(&self, e: Extents) -> Extents {
        Extents {
            top: e.top * self.scale,
            left: e.left * self.scale,
            right: e.right * self.scale,
            bottom: e.bottom * self.scale,
        }
    }

    /// A client's size hints, read in pixels, in logical units; an increment rounds to the
    /// nearest step and never below one.
    fn logical_hints(&self, hints: SizeHints) -> SizeHints {
        let scale = self.scale;
        let len = |s: Size| Size {
            w: self.logical_len(s.w),
            h: self.logical_len(s.h),
        };
        let step = |s: Size| Size {
            w: ((s.w + scale / 2) / scale).max(1),
            h: ((s.h + scale / 2) / scale).max(1),
        };
        SizeHints {
            min: hints.min.map(len),
            max: hints.max.map(len),
            increment: hints.increment.map(step),
            base: hints.base.map(len),
        }
    }

    /// Update the policy's metadata and X11 focus model after a client property changes.
    fn update_client_info(&mut self, window: Window, id: WindowId, rect: Rect) {
        let output = if self.engine.is_agent_window(id) {
            crate::core::AGENT_OUTPUT_ID
        } else {
            self.output_at(rect.x, rect.y)
        };
        let props = self.props();
        let parent = props.transient_for(window).and_then(|p| self.id_of(p));
        let protocols = props.protocols(window);
        let take_focus = protocols.contains(&self.atoms.WM_TAKE_FOCUS);
        let (mut info, focus_via_protocol) = props.window_info(window, id, rect, parent, output, take_focus);
        let native_hints = info.hints;
        info.hints = self.logical_hints(native_hints);
        if let Some(client) = self.clients.get_mut(&window) {
            self.engine
                .x11_size_hints(id, native_hints, self.scale, client.frame.client);
            client.protocols = protocols;
        }
        self.engine.set_x11_focus_via_protocol(id, focus_via_protocol);
        self.dispatch(Event::Changed(info));
    }

    /// Reload the cursor handle from the root `RESOURCE_MANAGER` database and re-apply the
    /// engine's active cursor to the root window so theme or size changes take effect without a
    /// DPI scale change.
    fn reload_cursors(&mut self) {
        let Some(handle) = load_cursor_handle(&self.conn, self.screen) else {
            return;
        };
        let old: Vec<xproto::Cursor> = self
            .cursor_cache
            .drain()
            .map(|(_, c)| c)
            .filter(|&c| c != x11rb::NONE)
            .collect();
        self.cursors = Some(handle);
        self.apply(Command::Cursor(self.engine.cursor()));
        for cursor in old {
            let _ = self.conn.free_cursor(cursor);
        }
    }

    /// Reload cursors from the resource database and, when the integer scale from `Xft.dpi` moved,
    /// publish the outputs again in the new units. A fullscreen, maximized, or tiled client is
    /// fitted to them, and every other keeps its pixel rectangle under a frame drawn at the new
    /// scale.
    fn update_scale(&mut self) {
        self.reload_cursors();
        let scale = read_scale(&self.conn);
        if scale == self.scale {
            return;
        }
        let pixel_rects: Vec<(Window, Rect)> =
            self.clients.iter().map(|(w, c)| (*w, c.frame.client)).collect();
        log::info!(target: "wm", "scale {scale} from Xft.dpi; the frames follow");
        self.scale = scale;
        for (window, pixels) in &pixel_rects {
            if let Some(id) = self.id_of(*window) {
                self.engine.x11_rescale(id, scale, *pixels);
            }
        }
        let mut agent_cmds = Vec::new();
        self.engine
            .set_agent_screen(self.agent_screen_px.map(|r| self.to_logical(r)), &mut agent_cmds);
        self.apply_and_sync(agent_cmds);
        self.outputs.clear();
        self.publish_outputs();
        for (window, pixels) in pixel_rects {
            let Some(id) = self.id_of(window) else {
                continue;
            };
            if self.engine.fitted(id) {
                if let Some(rect) = self.clients.get(&window).map(|c| c.rect) {
                    self.update_client_info(window, id, rect);
                }
                continue;
            }
            let rect = self.to_logical(pixels);
            self.update_client_info(window, id, rect);
            self.dispatch(Event::Request {
                id,
                request: Request::Geometry(rect),
            });
        }
    }

    /// The thread body: adopt what is shown, then events, ticks, and the shell until stopped.
    fn run(&mut self) {
        // The root has no cursor of its own, so without this a session lands on the X cursor.
        self.apply(Command::Cursor("default"));
        self.refresh_agent_screen();
        self.publish_outputs();
        self.grab_keys();
        self.adopt_existing();
        self.refresh_agent_pinned_window();
        self.sync_agent_state();
        self.end_left_agent_seat();
        let fd = self.conn.stream().as_raw_fd();
        let mut next_shell = Instant::now();
        while self.running.load(Ordering::Relaxed) {
            let now = Instant::now();
            if let Some(shell) = self.shell.as_mut()
                && now >= next_shell
            {
                next_shell = shell.poll(now);
            }
            if self.wake_at.is_some_and(|at| at <= now) {
                self.wake_at = None;
                self.dispatch(Event::Tick(now));
            }
            let _ = self.conn.flush();
            self.answer_queries();
            let mut handled = false;
            loop {
                let next = match self.deferred.pop_front() {
                    Some(event) => Ok(Some(event)),
                    None => self.conn.poll_for_event(),
                };
                match next {
                    Ok(Some(event)) => {
                        handled = true;
                        self.handle(event);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        log::error!(target: "wm", "the X connection ended: {e}");
                        self.running.store(false, Ordering::Relaxed);
                        return;
                    }
                }
            }
            if handled {
                continue;
            }
            let _ = self.conn.flush();
            let mut deadline = next_shell.min(now + Duration::from_secs(1));
            if let Some(at) = self.wake_at {
                deadline = deadline.min(at);
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            let wake = self.queries.as_ref().map_or(-1, |(_, woken)| woken.as_raw_fd());
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let ms = timeout.as_millis().clamp(1, 1000) as i32;
            // SAFETY: pfds is a valid, initialized array of two entries for the call's duration;
            // poll skips an entry whose descriptor is negative.
            unsafe {
                libc::poll(pfds.as_mut_ptr(), 2, ms);
            }
        }
        self.shutdown();
    }

    /// Answer everything waiting on the channel, a view with the engine's and the rest by
    /// running it through the engine, and drain the bytes that woke the loop for them.
    fn answer_queries(&mut self) {
        let mut asked = Vec::new();
        if let Some((receiver, woken)) = self.queries.as_mut() {
            let mut drained = [0u8; 64];
            while matches!(woken.read(&mut drained), Ok(n) if n > 0) {}
            asked.extend(receiver.try_iter());
        }
        for ask in asked {
            match ask {
                Ask::View(reply) => {
                    let mut view = self.engine.view();
                    view.popups = self.popup_views();
                    for window in &mut view.windows {
                        window.shape = self.shape_of(window.info.id);
                    }
                    let _ = reply.send(view);
                }
                Ask::Request(id, request, reply) => {
                    let managed = self.by_id.contains_key(&id);
                    if managed {
                        self.dispatch(Event::Request { id, request });
                    }
                    let _ = reply.send(managed);
                }
                Ask::DesktopMode(on, reply) => {
                    self.dispatch(Event::DesktopMode(on));
                    let _ = reply.send(true);
                }
                Ask::ShownApart(on, reply) => {
                    self.dispatch(Event::ShownApart(on));
                    let _ = reply.send(true);
                }
                Ask::AgentScreen(rect, reply) => {
                    self.set_in_process_agent_screen(rect);
                    if let Some(reply) = reply {
                        let _ = reply.send(true);
                    }
                }
            }
        }
    }

    /// Hand the clients back to the root as they stand, so a manager that follows adopts them.
    fn shutdown(&mut self) {
        let windows: Vec<Window> = self.clients.keys().copied().collect();
        for window in windows {
            self.unmanage(window, true);
        }
        let _ = self.conn.destroy_window(self.check_window);
        let _ = self.conn.flush();
    }

    /// Run one engine event and carry its commands out.
    fn dispatch(&mut self, event: Event) -> Verdict {
        if let Event::Removed { id } = event
            && matches!(self.focus_handoff, Some(FocusHandoff::Offered(w) | FocusHandoff::ReturnTo(w)) if w == id)
        {
            self.focus_handoff = None;
        }
        let mut out = Vec::new();
        let verdict = self.engine.handle(event, &mut out);
        self.apply_and_sync(out);
        verdict
    }

    // ---- agent screen & MPX seat ---------------------------------------------------------------

    fn root_pixel_size(&self) -> (i32, i32) {
        if let Some(geom) = self
            .conn
            .get_geometry(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            return (i32::from(geom.width), i32::from(geom.height));
        }
        let screen = &self.conn.setup().roots[self.screen];
        (
            i32::from(screen.width_in_pixels),
            i32::from(screen.height_in_pixels),
        )
    }

    /// An agent screen's rectangle, none where the root window does not hold it.
    fn within_root(&self, rect: Option<Rect>) -> Option<Rect> {
        let (root_w, root_h) = self.root_pixel_size();
        rect.and_then(|r| validate_agent_screen_rect(r, root_w, root_h))
    }

    /// Accept an in-process agent-screen pixel rectangle update from `selkies` (`None` disables
    /// the agent screen and prevents untrusted root `_SELKIES_AGENT_SCREEN` spoofing).
    fn set_in_process_agent_screen(&mut self, rect: Option<Rect>) {
        self.in_process_agent_screen = Some(self.within_root(rect));
        let prev = self.agent_screen_px;
        self.refresh_agent_screen();
        if prev != self.agent_screen_px {
            self.outputs.clear();
            self.publish_outputs();
        }
        self.sync_agent_state();
        let _ = self.conn.flush();
    }

    /// Read `_SELKIES_AGENT_SCREEN` (`CARDINAL[4]` = `[x, y, w, h]` in server pixels) from root,
    /// strictly bounded to the live root framebuffer when not overridden in-process.
    fn read_agent_screen_px(&self) -> Option<Rect> {
        if let Some(in_process) = self.in_process_agent_screen {
            return in_process;
        }
        let vals = self
            .props()
            .cardinals(self.root, self.atoms._SELKIES_AGENT_SCREEN, AtomEnum::CARDINAL);
        let (root_w, root_h) = self.root_pixel_size();
        validate_agent_screen_prop(&vals, root_w, root_h)
    }

    /// Refresh `_SELKIES_AGENT_SCREEN`, sync any active `"Agent"` MPX master seat, and inform
    /// the engine.
    fn refresh_agent_screen(&mut self) {
        let next = self.read_agent_screen_px();
        if next.is_some() {
            self.sync_agent_mpx_devices(true);
        }
        if next == self.agent_screen_px {
            return;
        }
        self.agent_screen_px = next;
        let mut cmds = Vec::new();
        self.engine
            .set_agent_screen(next.map(|r| self.to_logical(r)), &mut cmds);
        self.apply_and_sync(cmds);
    }

    fn is_managed_agent_xid(&self, raw_win: Window) -> bool {
        self.client_of_window(raw_win)
            .and_then(|w| self.id_of(w))
            .is_some_and(|id| self.engine.is_agent_window(id))
    }

    /// Read root `_SELKIES_AGENT_PINNED_WINDOW` (`CARDINAL`: `[window_xid]` or
    /// `[window_xid, ttl_ms]`, clamped to `<= 15_000 ms`, verified as a managed agent-screen
    /// window) and update the engine's Seat-1 pin.
    fn refresh_agent_pinned_window(&mut self) {
        let vals = self.props().cardinals(
            self.root,
            self.atoms._SELKIES_AGENT_PINNED_WINDOW,
            AtomEnum::CARDINAL,
        );
        let validated = validate_agent_pinned_prop(&vals, |raw| self.is_managed_agent_xid(raw));
        let (target_id, ttl) = match validated {
            Some((raw_win, ttl)) => (self.client_of_window(raw_win).and_then(|w| self.id_of(w)), ttl),
            None => (None, Duration::ZERO),
        };
        let mut cmds = Vec::new();
        self.engine.set_agent_pinned_window(target_id, ttl, &mut cmds);
        self.apply_and_sync(cmds);
    }

    /// Validate and clamp untrusted writes to root `_SELKIES_AGENT_SEAT_STATE`.
    fn sanitize_agent_seat_state_prop(&self) {
        let raw = self.props().cardinals(
            self.root,
            self.atoms._SELKIES_AGENT_SEAT_STATE,
            AtomEnum::CARDINAL,
        );
        if raw.is_empty() {
            return;
        }
        let fallback_focus = self
            .engine
            .agent_focus()
            .and_then(|id| self.by_id.get(&id).copied())
            .filter(|&w| self.is_managed_agent_xid(w))
            .unwrap_or(x11rb::NONE);
        let (win, px, py) = validate_agent_seat_state(&raw, self.agent_screen_px, fallback_focus, |w| {
            self.is_managed_agent_xid(w)
        });
        if raw.len() != 3 || raw[0] != win || raw[1] != px || raw[2] != py {
            self.props().set32(
                self.root,
                self.atoms._SELKIES_AGENT_SEAT_STATE,
                AtomEnum::CARDINAL,
                &[win, px, py],
            );
        }
    }

    /// Keep a pinned `screen_2` window above any newly mapped foreign `override_redirect`
    /// splash/popup window intersecting `_SELKIES_AGENT_SCREEN`, while leaving the pinned
    /// client's own `override_redirect` menus/popups untouched on top.
    fn keep_pinned_agent_above_foreign_override(&mut self, popup: Window) {
        let Some(agent_px) = self.agent_screen_px else {
            return;
        };
        let Some(pin_id) = self.engine.active_agent_pin() else {
            return;
        };
        let Some(&pinned_client) = self.by_id.get(&pin_id) else {
            return;
        };
        let Some(pinned_frame) = self.clients.get(&pinned_client).map(|c| c.frame.window) else {
            return;
        };
        if popup == pinned_client
            || popup == pinned_frame
            || self.clients.values().any(|c| c.frame.window == popup)
            || self.overlays.values().any(|o| o.window == popup)
        {
            return;
        }
        let id_mask = self.conn.setup().resource_id_mask;
        if id_mask != 0 && (popup & !id_mask) == (pinned_client & !id_mask) {
            return;
        }
        let pinned_pid = self
            .props()
            .cardinals(pinned_client, self.atoms._NET_WM_PID, AtomEnum::CARDINAL)
            .first()
            .copied()
            .filter(|&p| p != 0);
        let popup_pid = self
            .props()
            .cardinals(popup, self.atoms._NET_WM_PID, AtomEnum::CARDINAL)
            .first()
            .copied()
            .filter(|&p| p != 0);
        if pinned_pid.is_some() && popup_pid == pinned_pid {
            return;
        }
        let Some(geom) = self.conn.get_geometry(popup).ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        let popup_rect = Rect::new(
            i32::from(geom.x),
            i32::from(geom.y),
            i32::from(geom.width),
            i32::from(geom.height),
        );
        if popup_rect.intersection(&agent_px).area() <= 0 {
            return;
        }
        let _ = self.conn.configure_window(
            popup,
            &ConfigureWindowAux::new()
                .sibling(pinned_frame)
                .stack_mode(StackMode::BELOW),
        );
        let _ = self.conn.flush();
    }

    /// Best-effort XI2 `XISetClientPointer` binding on a managed client window.
    ///
    /// GTK `3.24` (`gdkwindow-x11.c` / XLibre `dix/events.c`) resolves core `XSetInputFocus`,
    /// `XGrabPointer`/`XGrabKeyboard`, and `XQueryPointer` on `override_redirect` menus through
    /// `PickPointer(client)` / `PickKeyboard(client)` (`client->clientPtr`), so assigning
    /// `"Agent pointer"` on the agent screen and resetting to `Virtual core pointer` (`2`) on
    /// handover back keeps popup grabs isolated without patching GTK 3.
    fn set_client_pointer(&self, window: Window, device_id: u16) {
        if !self.has_xi2 {
            return;
        }
        let _ = self.conn.xinput_xi_set_client_pointer(window, device_id);
    }

    /// Query XInput2 master devices (creating `"Agent"` once when `allow_create` is true). When an
    /// `"Agent"` seat appears dynamically via `XI_HierarchyChanged`, immediately binds
    /// `XISetFocus` and `XISetClientPointer` for current agent-screen windows.
    fn sync_agent_mpx_devices(&mut self, allow_create: bool) {
        if !self.has_xi2 {
            return;
        }
        #[derive(Default)]
        struct MasterDevices {
            agent_ptr: Option<u16>,
            agent_kbd: Option<u16>,
            core_ptr: Option<u16>,
            core_kbd: Option<u16>,
        }
        let query_masters = |conn: &RustConnection| -> Option<MasterDevices> {
            let reply = conn
                .xinput_xi_query_device(xinput::Device::ALL_MASTER)
                .ok()?
                .reply()
                .ok()?;
            let mut found = MasterDevices::default();
            for info in &reply.infos {
                let name = std::str::from_utf8(&info.name)
                    .unwrap_or("")
                    .trim_end_matches('\0');
                if info.type_ == xinput::DeviceType::MASTER_POINTER {
                    if name == "Agent pointer" {
                        found.agent_ptr = Some(info.deviceid);
                    } else if name == "Virtual core pointer" {
                        found.core_ptr = Some(info.deviceid);
                    }
                } else if info.type_ == xinput::DeviceType::MASTER_KEYBOARD {
                    if name == "Agent keyboard" {
                        found.agent_kbd = Some(info.deviceid);
                    } else if name == "Virtual core keyboard" {
                        found.core_kbd = Some(info.deviceid);
                    }
                }
            }
            Some(found)
        };

        let prev_ptr = self.agent_master_ptr;
        let prev_kbd = self.agent_master_kbd;
        if allow_create {
            let _ = self.conn.grab_server();
        }
        if let Some(mut masters) = query_masters(&self.conn) {
            if let Some(core) = masters.core_ptr {
                self.core_master_ptr = core;
            }
            if let Some(core) = masters.core_kbd {
                self.core_master_kbd = core;
            }
            if allow_create && (masters.agent_ptr.is_none() || masters.agent_kbd.is_none()) {
                let name = b"Agent".to_vec();
                let len = 2 + (name.len().div_ceil(4) as u16);
                let change = xinput::HierarchyChange {
                    len,
                    data: xinput::HierarchyChangeData::AddMaster(xinput::HierarchyChangeDataAddMaster {
                        send_core: true,
                        enable: true,
                        name,
                    }),
                };
                if let Ok(cookie) = self.conn.xinput_xi_change_hierarchy(&[change]) {
                    let _ = cookie.check();
                }
                if let Some(updated) = query_masters(&self.conn) {
                    masters = updated;
                    if let Some(core) = masters.core_ptr {
                        self.core_master_ptr = core;
                    }
                    if let Some(core) = masters.core_kbd {
                        self.core_master_kbd = core;
                    }
                }
            }
            self.agent_master_ptr = masters.agent_ptr;
            self.agent_master_kbd = masters.agent_kbd;
            if prev_kbd != masters.agent_kbd
                && let (Some(p), Some(k)) = (masters.agent_ptr, masters.agent_kbd)
            {
                log::info!(
                    target: "wm",
                    "MPX Agent seat active (Agent pointer={p}, Agent keyboard={k}, core keyboard={})",
                    self.core_master_kbd
                );
            }
        }
        if allow_create {
            let _ = self.conn.ungrab_server();
            let _ = self.conn.flush();
        }
        if prev_ptr != self.agent_master_ptr {
            if let Some(old_ptr) = prev_ptr {
                self.client_ptr_by_conn.retain(|_, &mut (p, _)| p != old_ptr);
            }
            if self.agent_master_ptr.is_some() {
                self.sync_agent_state();
            }
        }
        if prev_kbd.is_none() && self.agent_master_kbd.is_some() {
            let current_agent_focus = self.engine.agent_focus();
            self.apply_agent_focus(current_agent_focus);
        }
    }

    /// Stable X11 client connection key (`resource_id_base`, or the window itself when
    /// `resource_id_mask` is zero) for per-connection `XISetClientPointer` tracking.
    fn client_conn_key(&self, window: Window) -> u32 {
        let id_mask = self.conn.setup().resource_id_mask;
        if id_mask != 0 { window & !id_mask } else { window }
    }

    fn is_client_x11_mapped(&self, id: WindowId) -> bool {
        self.by_id
            .get(&id)
            .and_then(|w| self.clients.get(w))
            .is_some_and(|c| c.mapped && !c.states.minimized && !c.states.hidden && !c.client_hidden)
    }

    /// Whether there is no agent screen and nothing left of one, so that a session without it
    /// does no work for it on an event.
    fn agent_idle(&self) -> bool {
        self.agent_screen_px.is_none() && self.published_agent_windows.is_empty()
    }

    fn agent_conn_presence(&self) -> HashMap<u32, (Window, bool, bool)> {
        let mut by_conn: HashMap<u32, (Window, bool, bool)> = HashMap::new();
        for (&window, client) in &self.clients {
            let on_agent = self.engine.is_agent_window(client.id);
            let key = self.client_conn_key(window);
            let entry = by_conn.entry(key).or_insert((window, false, false));
            if on_agent {
                entry.2 = true;
            } else {
                entry.1 = true;
            }
        }
        by_conn
    }

    fn sync_client_pointers(&mut self) {
        let by_conn = self.agent_conn_presence();
        self.client_ptr_by_conn.retain(|k, _| by_conn.contains_key(k));
        for (key, (sample_win, any_seat0, any_agent)) in by_conn {
            let prev = self.client_ptr_by_conn.get(&key).copied();
            if any_seat0 {
                // A connection without a window is forgotten, yet keeps the agent's pointer.
                let now = (self.core_master_ptr, any_agent);
                if prev.map_or(self.agent_master_ptr.is_some(), |p| p != now) {
                    self.set_client_pointer(sample_win, self.core_master_ptr);
                }
                self.client_ptr_by_conn.insert(key, now);
            } else if any_agent
                && let Some(agent_ptr) = self.agent_master_ptr
                && prev != Some((agent_ptr, true))
            {
                self.set_client_pointer(sample_win, agent_ptr);
                self.client_ptr_by_conn.insert(key, (agent_ptr, true));
            }
        }
    }

    /// Have the next sync apply the pointer of `window`'s connection again: the agent clicked
    /// there, and a program that has a window with the user too keeps the user's pointer.
    fn recheck_client_pointer(&mut self, window: Window) {
        let key = self.client_conn_key(window);
        self.client_ptr_by_conn.remove(&key);
    }

    /// Give every program the user's pointer where an `"Agent"` seat is left of a former server
    /// and this one has no agent screen.
    fn end_left_agent_seat(&mut self) {
        if self.agent_screen_px.is_some() {
            return;
        }
        self.sync_agent_mpx_devices(false);
        if self.agent_master_ptr.is_some() {
            self.sync_client_pointers();
            self.client_ptr_by_conn.clear();
        }
    }

    /// Release Seat-1 `XISetFocus` and update per-connection `XISetClientPointer` before applying
    /// WM commands so neither Seat-0 `FocusIn` nor Seat-1 `XI_FocusIn(Agent keyboard)` races
    /// ahead of the target seat's `ClientPointer`.
    fn pre_sync_agent_release(&mut self) -> Option<Option<WindowId>> {
        if self.agent_idle() {
            return None;
        }
        self.sync_client_pointers();
        let mut deferred_agent_focus = None;
        if let Some(target) = self.engine.take_agent_focus_change() {
            match target {
                Some(id) if !self.is_client_x11_mapped(id) => {
                    self.apply_agent_focus(None);
                    deferred_agent_focus = Some(Some(id));
                }
                other => self.apply_agent_focus(other),
            }
        }
        let _ = self.conn.flush();
        deferred_agent_focus
    }

    /// Execute `commands` between pre-apply Seat-1 release and post-apply `sync_agent_state`.
    fn apply_and_sync(&mut self, commands: Vec<Command>) {
        let deferred_agent_focus = self.pre_sync_agent_release();
        for command in commands {
            self.apply(command);
        }
        if let Some(target) = deferred_agent_focus {
            self.sync_client_pointers();
            self.apply_agent_focus(target);
        }
        self.sync_agent_state();
    }

    /// Synchronize `Seat 1` XInput2 focus (`XISetFocus`), per-connection XI2 `XISetClientPointer`
    /// binding, per-window `SKIP_TASKBAR`/`SKIP_PAGER` `_NET_WM_STATE`, and root
    /// `_SELKIES_AGENT_WINDOWS`.
    fn sync_agent_state(&mut self) {
        if self.agent_idle() {
            if self.agent_master_ptr.is_some()
                && self
                    .client_ptr_by_conn
                    .values()
                    .any(|&(p, _)| p != self.core_master_ptr)
            {
                self.sync_client_pointers();
            }
            self.client_ptr_by_conn.clear();
            return;
        }
        self.sync_client_pointers();
        if let Some(target) = self.engine.take_agent_focus_change() {
            self.apply_agent_focus(target);
        }
        let windows: Vec<(Window, bool)> = self
            .clients
            .iter()
            .map(|(&w, c)| (w, self.engine.is_agent_window(c.id)))
            .collect();
        for (window, on_agent) in windows {
            if self.client_agent_flags.insert(window, on_agent) != Some(on_agent) {
                self.publish_states(window);
            }
        }
        let agent_wins: Vec<Window> = self
            .engine
            .agent_windows()
            .into_iter()
            .filter_map(|id| self.by_id.get(&id).copied())
            .collect();
        if agent_wins != self.published_agent_windows {
            self.published_agent_windows.clone_from(&agent_wins);
            self.props().set32(
                self.root,
                self.atoms._SELKIES_AGENT_WINDOWS,
                AtomEnum::WINDOW,
                &agent_wins,
            );
        }
    }

    /// Focus `id` on `Seat 1` (`Agent keyboard`) via `XISetFocus` (when `"Agent"` is active)
    /// and record `[focus_win, ptr_x, ptr_y]` in root `_SELKIES_AGENT_SEAT_STATE`, never
    /// touching `Seat 0`'s `Virtual core keyboard` focus or `_NET_ACTIVE_WINDOW`.
    fn apply_agent_focus(&mut self, id: Option<WindowId>) {
        let target = id
            .and_then(|id| self.by_id.get(&id).copied())
            .filter(|&w| self.is_managed_agent_xid(w))
            .unwrap_or(x11rb::NONE);
        let existing = self.props().cardinals(
            self.root,
            self.atoms._SELKIES_AGENT_SEAT_STATE,
            AtomEnum::CARDINAL,
        );
        let (win, px, py) = validate_agent_seat_state(&existing, self.agent_screen_px, target, |_| true);
        let _ = win;
        self.props().set32(
            self.root,
            self.atoms._SELKIES_AGENT_SEAT_STATE,
            AtomEnum::CARDINAL,
            &[target, px, py],
        );

        if self.agent_master_kbd.is_none() && self.agent_screen_px.is_some() {
            self.sync_agent_mpx_devices(true);
        }
        let Some(kbd) = self.agent_master_kbd else {
            return;
        };
        self.agent_focus_time = self.next_monotonic_focus_time(self.agent_focus_time);
        let time = self.agent_focus_time;
        let _ = self.conn.xinput_xi_set_focus(target, time, kbd);
    }

    fn pointer_seat_for_event(
        &self,
        event: Window,
        child: Window,
        root_x: i16,
        root_y: i16,
    ) -> (crate::core::PointerSeat, Option<WindowId>, Under) {
        let under = self.under_at(event, child);
        let agent_win = under.window.filter(|id| self.engine.is_agent_window(*id));
        let pos_in_agent = self
            .agent_screen_px
            .is_some_and(|r| r.contains(i32::from(root_x), i32::from(root_y)));
        // The user's pointer gets there only with a grab: its events name the window it moves, or
        // none where the grab is the root's. Every other event there is the agent's.
        let users = match under.window {
            Some(window) => self.engine.user_grab_window() == Some(window),
            None => self.grabbed || self.moveresize_grab,
        };
        let is_agent = under.window.is_some() && under.window == self.engine.agent_grab_window()
            || (!users && (agent_win.is_some() || pos_in_agent));
        let seat = if is_agent {
            crate::core::PointerSeat::Agent
        } else {
            crate::core::PointerSeat::User
        };
        (seat, agent_win, under)
    }

    /// Whether a key event is from the agent's keyboard: one pressed with the pointer on its screen,
    /// or where the agent's pointer is and the user's is not, as after a drag of the agent that
    /// ended on the user's screen. Only the key binds come here, so the question is rare.
    fn is_agent_key(&self, e: &xproto::KeyPressEvent) -> bool {
        let (Some(screen), Some(agent_ptr), Some(_)) =
            (self.agent_screen_px, self.agent_master_ptr, self.agent_master_kbd)
        else {
            return false;
        };
        let at = (i32::from(e.root_x), i32::from(e.root_y));
        let is_there = |pointer: u16| {
            self.conn
                .xinput_xi_query_pointer(self.root, pointer)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|p| (p.root_x >> 16, p.root_y >> 16) == at)
        };
        screen.contains(at.0, at.1) || (is_there(agent_ptr) && !is_there(self.core_master_ptr))
    }

    fn dispatch_for_seat(
        &mut self,
        seat: crate::core::PointerSeat,
        event: PointerEvent,
        under: Under,
    ) -> Verdict {
        match seat {
            crate::core::PointerSeat::User => self.dispatch(Event::Pointer(event, under)),
            crate::core::PointerSeat::Agent => {
                let mut cmds = Vec::new();
                let verdict = self.engine.agent_pointer(event, under, &mut cmds);
                self.apply_and_sync(cmds);
                verdict
            }
        }
    }

    // ---- outputs -------------------------------------------------------------------------------

    /// The outputs from RandR's monitors in logical units, the workarea each shrunk by the
    /// docks' struts. An output keeps its id as others come and go ([`output_id`]).
    fn read_outputs(&mut self) -> Vec<OutputInfo> {
        let agent_logical = self.agent_screen_px.map(|r| self.to_logical(r));
        let mut raw_monitors: Vec<(Rect, bool, u32)> = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .map(|m| {
                        (
                            self.to_logical(Rect::new(
                                i32::from(m.x),
                                i32::from(m.y),
                                i32::from(m.width),
                                i32::from(m.height),
                            )),
                            m.primary,
                            m.name,
                        )
                    })
                    .filter(|(r, _, _)| !r.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if raw_monitors.is_empty() {
            let screen = &self.conn.setup().roots[self.screen];
            raw_monitors.push((
                self.to_logical(Rect::new(
                    0,
                    0,
                    i32::from(screen.width_in_pixels),
                    i32::from(screen.height_in_pixels),
                )),
                true,
                0,
            ));
        }
        let mut agent_rect: Option<Rect> = None;
        let mut rects: Vec<(Rect, bool, u32)> = Vec::new();
        for (rect, primary, name) in raw_monitors {
            let is_agent = agent_logical.is_some_and(|ar| rect == ar || name == self.atoms.screen_2);
            if is_agent && agent_rect.is_none() {
                agent_rect = Some(rect);
            } else {
                rects.push((rect, primary, name));
            }
        }
        if agent_rect.is_none() {
            agent_rect = agent_logical;
        }
        if rects.is_empty() {
            let screen = &self.conn.setup().roots[self.screen];
            rects.push((
                self.to_logical(Rect::new(
                    0,
                    0,
                    i32::from(screen.width_in_pixels),
                    i32::from(screen.height_in_pixels),
                )),
                true,
                0,
            ));
        }
        if !rects.iter().any(|(_, p, _)| *p) {
            rects[0].1 = true;
        }
        let screen_w = rects.iter().map(|(r, _, _)| r.right()).max().unwrap_or(0);
        let screen_h = rects.iter().map(|(r, _, _)| r.bottom()).max().unwrap_or(0);
        let ids: Vec<u32> = rects
            .iter()
            .map(|(_, _, atom)| {
                let name = self.conn.get_atom_name(*atom).ok();
                let name = name.and_then(|c| c.reply().ok()).map(|r| r.name);
                let name = String::from_utf8_lossy(name.as_deref().unwrap_or_default()).into_owned();
                output_id(&mut self.output_names, &name)
            })
            .collect();
        let struts: Vec<props::Reservation> = self
            .clients
            .values()
            .filter_map(|c| c.strut)
            .map(|r| props::Reservation {
                strut: Strut {
                    left: self.logical_len(r.strut.left as i32) as u32,
                    right: self.logical_len(r.strut.right as i32) as u32,
                    top: self.logical_len(r.strut.top as i32) as u32,
                    bottom: self.logical_len(r.strut.bottom as i32) as u32,
                },
                spans: r.spans.map(|spans| {
                    spans.map(|(start, end)| (self.logical_pos(start), self.logical_pos(end + 1) - 1))
                }),
            })
            .collect();
        let mut out: Vec<OutputInfo> = rects
            .into_iter()
            .zip(ids)
            .map(|((rect, primary, _), id)| {
                let mut area = rect;
                for reservation in &struts {
                    let strut = reservation.strut;
                    let covers = |edge: usize, from: i32, to: i32| {
                        reservation
                            .spans
                            .is_none_or(|spans| spans[edge].0 < to && spans[edge].1 >= from)
                    };
                    if strut.top > 0 && rect.y < strut.top as i32 && covers(2, rect.x, rect.right()) {
                        let cut = strut.top as i32 - area.y;
                        if cut > 0 && cut < area.h {
                            area.y += cut;
                            area.h -= cut;
                        }
                    }
                    if strut.bottom > 0
                        && rect.bottom() > screen_h - strut.bottom as i32
                        && covers(3, rect.x, rect.right())
                    {
                        let cut = area.bottom() - (screen_h - strut.bottom as i32);
                        if cut > 0 && cut < area.h {
                            area.h -= cut;
                        }
                    }
                    if strut.left > 0 && rect.x < strut.left as i32 && covers(0, rect.y, rect.bottom()) {
                        let cut = strut.left as i32 - area.x;
                        if cut > 0 && cut < area.w {
                            area.x += cut;
                            area.w -= cut;
                        }
                    }
                    if strut.right > 0
                        && rect.right() > screen_w - strut.right as i32
                        && covers(1, rect.y, rect.bottom())
                    {
                        let cut = area.right() - (screen_w - strut.right as i32);
                        if cut > 0 && cut < area.w {
                            area.w -= cut;
                        }
                    }
                }
                OutputInfo {
                    id,
                    rect,
                    workarea: area,
                    scale: f64::from(self.scale),
                    primary,
                    agent: false,
                }
            })
            .collect();
        if let Some(rect) = agent_rect {
            out.push(OutputInfo {
                id: crate::core::AGENT_OUTPUT_ID,
                rect,
                workarea: rect,
                scale: f64::from(self.scale),
                primary: false,
                agent: true,
            });
        }
        out
    }

    /// Read the outputs and tell the engine and the root when they changed.
    fn publish_outputs(&mut self) {
        self.refresh_agent_screen();
        let outputs = self.read_outputs();
        if outputs == self.outputs {
            return;
        }
        self.outputs.clone_from(&outputs);
        let primary = outputs
            .iter()
            .filter(|o| !o.agent && o.id != crate::core::AGENT_OUTPUT_ID)
            .find(|o| o.primary)
            .or_else(|| {
                outputs
                    .iter()
                    .find(|o| !o.agent && o.id != crate::core::AGENT_OUTPUT_ID)
            })
            .or(outputs.first())
            .copied();
        let props = self.props();
        if let Some(p) = primary {
            let w = self.to_pixels(p.workarea);
            props.set32(
                self.root,
                self.atoms._NET_WORKAREA,
                AtomEnum::CARDINAL,
                &[
                    w.x.max(0) as u32,
                    w.y.max(0) as u32,
                    w.w.max(0) as u32,
                    w.h.max(0) as u32,
                ],
            );
        }
        let screen_w = outputs.iter().map(|o| o.rect.right()).max().unwrap_or(0) * self.scale;
        let screen_h = outputs.iter().map(|o| o.rect.bottom()).max().unwrap_or(0) * self.scale;
        props.set32(
            self.root,
            self.atoms._NET_DESKTOP_GEOMETRY,
            AtomEnum::CARDINAL,
            &[screen_w as u32, screen_h as u32],
        );
        self.dispatch(Event::Outputs(outputs));
    }

    // ---- keys and grabs -------------------------------------------------------------------------

    fn grab_keys(&mut self) {
        for (keycode, mask) in self.grabbed_keys.drain(..) {
            let _ = self.conn.ungrab_key(keycode, self.root, ModMask::from(mask));
        }
        let binds: Vec<(u32, Modifiers)> = self
            .engine
            .keybinds()
            .iter()
            .map(|b| (b.keysym, b.modifiers))
            .collect();
        for (keysym, modifiers) in binds {
            let base = self.keymap.mask(modifiers);
            for keycode in self.keymap.keycodes_for(keysym) {
                for lock in self.keymap.lock_variants() {
                    let mask = base | lock;
                    if self.grabbed_keys.contains(&(keycode, mask)) {
                        continue;
                    }
                    let _ = self.conn.grab_key(
                        false,
                        self.root,
                        ModMask::from(mask),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    );
                    self.grabbed_keys.push((keycode, mask));
                }
            }
        }
        self.client_grabs = {
            let mut grabs = vec![(1u8, 0u16), (2, 0), (3, 0)];
            for bind in self.engine.mousebinds() {
                if matches!(
                    bind.context,
                    crate::config::Context::Client | crate::config::Context::Frame
                ) && bind.modifiers != Modifiers::default()
                    && (1..=5).contains(&bind.button)
                {
                    let mask = self.keymap.mask(bind.modifiers);
                    if mask != 0 && !grabs.contains(&(bind.button as u8, mask)) {
                        grabs.push((bind.button as u8, mask));
                    }
                }
            }
            grabs
        };
        let windows: Vec<Window> = self.clients.keys().copied().collect();
        for window in windows {
            self.grab_client_buttons(window);
        }
    }

    /// Grab on a client the buttons the engine wants to see first: every plain button, replayed
    /// where the engine passes it, and the chords of the bindings that act inside a client.
    fn grab_client_buttons(&self, window: Window) {
        let _ = self
            .conn
            .ungrab_button(xproto::ButtonIndex::ANY, window, ModMask::ANY);
        for (button, mask) in &self.client_grabs {
            for lock in self.keymap.lock_variants() {
                let index = match button {
                    1 => xproto::ButtonIndex::M1,
                    2 => xproto::ButtonIndex::M2,
                    3 => xproto::ButtonIndex::M3,
                    4 => xproto::ButtonIndex::M4,
                    _ => xproto::ButtonIndex::M5,
                };
                let _ = self.conn.grab_button(
                    false,
                    window,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                    GrabMode::SYNC,
                    GrabMode::ASYNC,
                    0u32,
                    0u32,
                    index,
                    ModMask::from(mask | lock),
                );
            }
        }
    }

    /// Take the pointer and the keyboard while an overlay is up, so the engine sees every event.
    fn set_grabbed(&mut self, on: bool) {
        if on == self.grabbed {
            return;
        }
        self.grabbed = on;
        if on {
            self.replayed = None;
            let _ = self.conn.grab_pointer(
                true,
                self.root,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                0u32,
                0u32,
                self.last_time,
            );
            let _ =
                self.conn
                    .grab_keyboard(true, self.root, self.last_time, GrabMode::ASYNC, GrabMode::ASYNC);
        } else {
            let _ = self.conn.ungrab_pointer(self.last_time);
            let _ = self.conn.ungrab_keyboard(self.last_time);
        }
    }

    // ---- clients -------------------------------------------------------------------------------

    /// Manage what is already on the screen: every viewable top-level window, and every
    /// unmapped one a previous manager left in `WM_STATE` normal or iconic, which is a client it
    /// had minimized or hidden for an effect and that no one else will show again.
    fn adopt_existing(&mut self) {
        let Ok(tree) = self.conn.query_tree(self.root).map(|c| c.reply()) else {
            return;
        };
        let Ok(tree) = tree else {
            return;
        };
        for window in tree.children {
            let Ok(attributes) = self.conn.get_window_attributes(window).map(|c| c.reply()) else {
                continue;
            };
            let Ok(attributes) = attributes else {
                continue;
            };
            if attributes.override_redirect || attributes.class == WindowClass::INPUT_ONLY {
                if attributes.override_redirect && attributes.map_state == xproto::MapState::VIEWABLE {
                    self.popup_mapped(window);
                }
                continue;
            }
            if attributes.map_state != xproto::MapState::VIEWABLE {
                let state = self
                    .props()
                    .cardinals(window, self.atoms.WM_STATE, self.atoms.WM_STATE)
                    .first()
                    .copied();
                if !matches!(state, Some(props::WM_STATE_NORMAL) | Some(props::WM_STATE_ICONIC)) {
                    continue;
                }
                log::info!(target: "wm", "window {window:#x} left behind by a previous manager; adopted");
            }
            self.manage(window);
        }
        let _ = self.conn.flush();
    }

    /// Remember an override-redirect window another client mapped, for the view. The manager's
    /// own frames and overlays carry the flag too and are left out, as is a window that only
    /// takes input. One that names no parent belongs to the focused window, whose click or key
    /// opened it.
    fn popup_mapped(&mut self, window: Window) {
        if self.popups.iter().any(|p| p.window == window)
            || window == self.check_window
            || self.client_of_window(window).is_some()
            || self.overlays.values().any(|o| o.window == window)
        {
            return;
        }
        let (Ok(geometry), Ok(attributes)) = (
            self.conn.get_geometry(window),
            self.conn.get_window_attributes(window),
        ) else {
            return;
        };
        let (Ok(geometry), Ok(attributes)) = (geometry.reply(), attributes.reply()) else {
            return;
        };
        if attributes.class == WindowClass::INPUT_ONLY {
            return;
        }
        let border = 2 * i32::from(geometry.border_width);
        let props = self.props();
        let transient = props.transient_for(window);
        let window_type = props.window_type(window, transient.is_some());
        self.popups.push(Popup {
            window,
            pixels: Rect::new(
                i32::from(geometry.x),
                i32::from(geometry.y),
                i32::from(geometry.width) + border,
                i32::from(geometry.height) + border,
            ),
            window_type,
            parent: transient
                .and_then(|p| self.client_of_window(p))
                .and_then(|p| self.id_of(p))
                .or(self.focus),
        });
    }

    /// The popups as the view describes them; a window's X id, which the protocol keeps below
    /// 2^29, tells one from another.
    fn popup_views(&self) -> Vec<PopupView> {
        self.popups
            .iter()
            .map(|popup| PopupView {
                id: POPUP_IDS | popup.window,
                window_type: popup.window_type,
                rect: self.to_logical(popup.pixels),
                parent: popup.parent,
            })
            .collect()
    }

    /// What shows of the window `id`, on the layout. One in more pieces than a mask takes of a
    /// program counts as whole.
    fn shape_of(&self, id: WindowId) -> Option<Vec<Rect>> {
        let frame = &self.clients.get(self.by_id.get(&id)?)?.frame;
        let shape = frame.shape()?;
        let part = |r: &xproto::Rectangle| {
            self.to_logical(Rect::new(
                frame.rect.x + i32::from(r.x),
                frame.rect.y + i32::from(r.y),
                i32::from(r.width),
                i32::from(r.height),
            ))
        };
        (shape.len() <= MAX_SHAPE_RECTS).then(|| shape.iter().map(part).collect())
    }

    fn id_of(&self, window: Window) -> Option<WindowId> {
        self.clients.get(&window).map(|c| c.id)
    }

    /// The client whose frame or client window is `window`.
    fn client_of_window(&self, window: Window) -> Option<Window> {
        if self.clients.contains_key(&window) {
            return Some(window);
        }
        self.clients
            .iter()
            .find(|(_, c)| c.frame.window == window)
            .map(|(w, _)| *w)
    }

    /// The output a point lies on.
    fn output_at(&self, x: i32, y: i32) -> u32 {
        self.outputs
            .iter()
            .filter(|o| !o.agent && o.id != crate::core::AGENT_OUTPUT_ID)
            .find(|o| o.rect.contains(x, y))
            .or_else(|| {
                self.outputs
                    .iter()
                    .filter(|o| !o.agent && o.id != crate::core::AGENT_OUTPUT_ID)
                    .find(|o| o.primary)
            })
            .map(|o| o.id)
            .unwrap_or(0)
    }

    /// Bring a client under management: a frame around it, the engine told, the client mapped.
    fn manage(&mut self, window: Window) {
        if self.clients.contains_key(&window) {
            return;
        }
        let Ok(geometry) = self.conn.get_geometry(window).map(|c| c.reply()) else {
            return;
        };
        let Ok(geometry) = geometry else {
            return;
        };
        let Ok(attributes) = self.conn.get_window_attributes(window).map(|c| c.reply()) else {
            return;
        };
        let Ok(attributes) = attributes else {
            return;
        };
        if attributes.override_redirect || attributes.class == WindowClass::INPUT_ONLY {
            return;
        }
        // Reparenting a viewable window (an adopted one) unmaps and maps it again, an unmap
        // that is not a withdrawal.
        let viewable = attributes.map_state == xproto::MapState::VIEWABLE;
        let id = self.next_id;
        self.next_id += 1;
        let pixels = Rect::new(
            i32::from(geometry.x),
            i32::from(geometry.y),
            i32::from(geometry.width),
            i32::from(geometry.height),
        );
        let rect = self.to_logical(pixels);
        let props = self.props();
        let parent = props.transient_for(window).and_then(|p| self.id_of(p));
        let pointer = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                (
                    self.logical_pos(i32::from(r.root_x)),
                    self.logical_pos(i32::from(r.root_y)),
                )
            })
            .unwrap_or((0, 0));
        let in_agent_px = self.agent_screen_px.is_some_and(|agent| {
            if pixels.w > 0 && pixels.h > 0 {
                agent.contains(pixels.x + pixels.w / 2, pixels.y + pixels.h / 2)
            } else {
                agent.contains(pixels.x, pixels.y)
            }
        });
        let output = if in_agent_px {
            crate::core::AGENT_OUTPUT_ID
        } else {
            self.output_at(pointer.0, pointer.1)
        };
        let protocols = props.protocols(window);
        let take_focus = protocols.contains(&self.atoms.WM_TAKE_FOCUS);
        let initial_net_states: Vec<xproto::Atom> = props
            .net_wm_state(window)
            .into_iter()
            .filter(|atom| {
                [
                    self.atoms._NET_WM_STATE_ABOVE,
                    self.atoms._NET_WM_STATE_BELOW,
                    self.atoms._NET_WM_STATE_SKIP_TASKBAR,
                    self.atoms._NET_WM_STATE_SKIP_PAGER,
                    self.atoms._NET_WM_STATE_MODAL,
                    self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                ]
                .contains(atom)
            })
            .collect();
        let (mut info, focus_via_protocol) = props.window_info(window, id, rect, parent, output, take_focus);
        if in_agent_px && !info.positioned {
            info.requested = Some(rect);
            info.positioned = true;
        }
        let native_hints = info.hints;
        info.hints = self.logical_hints(native_hints);
        let strut = props.strut(window);
        let background = self.conn.setup().roots[self.screen].black_pixel;
        // Shape detection compares against the client's current pixel size before its first resize.
        let Ok(frame) = FrameWindow::create(&self.conn, &self.visual, pixels, Extents::default(), background)
        else {
            return;
        };
        self.stack_new_frame(frame.window);
        let _ = self.conn.change_save_set(SetMode::INSERT, window);
        let _ = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY | EventMask::FOCUS_CHANGE,
            ),
        );
        let _ = self.conn.shape_select_input(window, true);
        let _ = self
            .conn
            .configure_window(window, &ConfigureWindowAux::new().border_width(0));
        let _ = self.conn.reparent_window(window, frame.window, 0, 0);
        let client = Client {
            id,
            window,
            frame,
            last_frame: None,
            extents: Extents::default(),
            rect,
            states: States::default(),
            mapped: false,
            ignore_unmaps: u32::from(viewable),
            protocols,
            strut,
            client_hidden: false,
            shaded: false,
            net_states: initial_net_states,
        };
        self.clients.insert(window, client);
        self.by_id.insert(id, window);
        self.sync_client_shape(window);
        self.grab_client_buttons(window);
        if strut.is_some() {
            self.publish_outputs();
        }
        log::debug!(target: "wm", "window {id} ({}) managed: {}x{} at {},{}", info.app_id, rect.w, rect.h, rect.x, rect.y);
        // The first configure must still see the exact pixel rectangle the client supplied.
        let mut commands = Vec::new();
        self.engine.handle(Event::Added(info), &mut commands);
        self.engine.x11_size_hints(id, native_hints, self.scale, pixels);
        for command in commands {
            self.apply(command);
        }
        self.engine.set_x11_focus_via_protocol(id, focus_via_protocol);
        self.publish_icon_geometry(window, id);
        let rect = self.clients.get(&window).map(|c| c.rect).unwrap_or(rect);
        let minimized = self.clients.get(&window).is_some_and(|c| c.states.minimized);
        if minimized {
            self.set_wm_state(window, props::WM_STATE_ICONIC);
        } else {
            self.set_wm_state(window, props::WM_STATE_NORMAL);
            let _ = self.conn.map_window(window);
            if let Some(client) = self.clients.get(&window) {
                let _ = self.conn.map_window(client.frame.window);
            }
        }
        if let Some(client) = self.clients.get_mut(&window) {
            client.mapped = true;
        }
        self.dispatch(Event::Mapped {
            id,
            size: Size { w: rect.w, h: rect.h },
        });
        // Write SKIP_TASKBAR / SKIP_PAGER (and XISetClientPointer) BEFORE _NET_CLIENT_LIST notifies
        // selkies-desktop, avoiding a taskbar flicker on newly mapped agent-screen windows.
        self.sync_agent_state();
        self.publish_client_list();
        let _ = self.conn.flush();
    }

    /// Read a client's bounding and input shapes and put them on its frame; a client shaped
    /// neither way gets the plain frame back.
    fn sync_client_shape(&mut self, window: Window) {
        if !self.clients.contains_key(&window) {
            return;
        }
        let Some(extents) = self
            .conn
            .shape_query_extents(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let rectangles = |kind: shape::SK| {
            self.conn
                .shape_get_rectangles(window, kind)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.rectangles)
        };
        let bounding = if extents.bounding_shaped {
            rectangles(shape::SK::BOUNDING)
        } else {
            None
        };
        // The server reports no flag for an input shape, so one is told from the rectangles:
        // an unshaped window's input is one rectangle covering it.
        let input = rectangles(shape::SK::INPUT).filter(|rects| {
            let client = self.clients[&window].frame.client;
            !(rects.len() == 1
                && rects[0].x == 0
                && rects[0].y == 0
                && i32::from(rects[0].width) >= client.w
                && i32::from(rects[0].height) >= client.h)
        });
        if let Some(client) = self.clients.get_mut(&window) {
            client.frame.set_client_shape(&self.conn, bounding, input);
        }
    }

    /// Stop managing a client: the frame destroyed, the client back on the root where its frame
    /// was, mapped where it is still shown, so a manager that follows adopts it.
    fn unmanage(&mut self, window: Window, keep_mapped: bool) {
        let Some(mut client) = self.clients.remove(&window) else {
            return;
        };
        let _ = self.conn.shape_select_input(window, false);
        self.by_id.remove(&client.id);
        self.effects.remove(&client.id);
        self.client_agent_flags.remove(&window);
        let at = client.frame.client;
        let _ = self
            .conn
            .ungrab_button(xproto::ButtonIndex::ANY, window, ModMask::ANY);
        let _ = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
        );
        let _ = self
            .conn
            .reparent_window(window, self.root, at.x as i16, at.y as i16);
        let _ = self.conn.change_save_set(SetMode::DELETE, window);
        if keep_mapped && client.mapped && !client.states.minimized {
            let _ = self.conn.map_window(window);
        } else {
            let _ = self.conn.delete_property(window, self.atoms.WM_STATE);
        }
        client.frame.destroy(&self.conn);
        if client.strut.is_some() {
            self.publish_outputs();
        }
        self.publish_client_list();
        self.sync_agent_state();
    }

    fn set_wm_state(&self, window: Window, state: u32) {
        self.props()
            .set32(window, self.atoms.WM_STATE, self.atoms.WM_STATE, &[state, 0]);
    }

    /// Tell a client where it is on the root, as the ICCCM asks of a reparenting manager.
    fn send_configure_notify(&self, client: &Client) {
        let event = xproto::ConfigureNotifyEvent {
            response_type: xproto::CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: client.window,
            window: client.window,
            above_sibling: 0,
            x: client.frame.client.x as i16,
            y: client.frame.client.y as i16,
            width: client.frame.client.w.max(1) as u16,
            height: client.frame.client.h.max(1) as u16,
            border_width: 0,
            override_redirect: false,
        };
        let _ = self
            .conn
            .send_event(false, client.window, EventMask::STRUCTURE_NOTIFY, event);
    }

    fn publish_client_list(&self) {
        let mut list: Vec<Window> = self
            .clients
            .values()
            .filter(|c| c.mapped)
            .map(|c| c.window)
            .collect();
        list.sort_by_key(|w| self.clients[w].id);
        self.props()
            .set32(self.root, self.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, &list);
    }

    fn publish_states(&mut self, window: Window) {
        let a = self.atoms;
        let Some(client) = self.clients.get(&window) else {
            return;
        };
        let client_id = client.id;
        let mut states = Vec::new();
        if client.states.maximized {
            states.push(a._NET_WM_STATE_MAXIMIZED_HORZ);
            states.push(a._NET_WM_STATE_MAXIMIZED_VERT);
        }
        if client.states.fullscreen {
            states.push(a._NET_WM_STATE_FULLSCREEN);
        }
        if client.states.minimized {
            states.push(a._NET_WM_STATE_HIDDEN);
        }
        if client.states.activated {
            states.push(a._NET_WM_STATE_FOCUSED);
        }
        if client.shaded {
            states.push(a._NET_WM_STATE_SHADED);
        }
        let on_agent = self.engine.is_agent_window(client_id);
        for keep in [
            a._NET_WM_STATE_ABOVE,
            a._NET_WM_STATE_BELOW,
            a._NET_WM_STATE_SKIP_TASKBAR,
            a._NET_WM_STATE_SKIP_PAGER,
            a._NET_WM_STATE_MODAL,
            a._NET_WM_STATE_DEMANDS_ATTENTION,
        ] {
            let forced_by_agent =
                on_agent && (keep == a._NET_WM_STATE_SKIP_TASKBAR || keep == a._NET_WM_STATE_SKIP_PAGER);
            if forced_by_agent || client.net_states.contains(&keep) {
                states.push(keep);
            }
        }
        let props = self.props();
        props.set32(window, a._NET_WM_STATE, AtomEnum::ATOM, &states);
        props.set32(
            window,
            a._NET_WM_ALLOWED_ACTIONS,
            AtomEnum::ATOM,
            &[
                a._NET_WM_ACTION_MOVE,
                a._NET_WM_ACTION_RESIZE,
                a._NET_WM_ACTION_MINIMIZE,
                a._NET_WM_ACTION_SHADE,
                a._NET_WM_ACTION_MAXIMIZE_HORZ,
                a._NET_WM_ACTION_MAXIMIZE_VERT,
                a._NET_WM_ACTION_FULLSCREEN,
                a._NET_WM_ACTION_CLOSE,
                a._NET_WM_ACTION_ABOVE,
                a._NET_WM_ACTION_BELOW,
            ],
        );
        let e = self.px_extents(client.extents);
        props.set32(
            window,
            a._NET_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
            &[e.left as u32, e.right as u32, e.top as u32, e.bottom as u32],
        );
        let desktop = self.engine.desktop_of(client_id).unwrap_or(ALL_DESKTOPS);
        props.set32(window, a._NET_WM_DESKTOP, AtomEnum::CARDINAL, &[desktop]);
    }

    // ---- commands -------------------------------------------------------------------------------

    fn apply(&mut self, command: Command) {
        match command {
            Command::Configure { id, rect, states } => self.configure(id, rect, states),
            Command::Stack(order) => self.restack(&order),
            Command::Focus(id) => self.set_focus(id),
            Command::Close(id) => {
                let Some(window) = self.by_id.get(&id).copied() else {
                    return;
                };
                let delete = self
                    .clients
                    .get(&window)
                    .is_some_and(|c| c.protocols.contains(&self.atoms.WM_DELETE_WINDOW));
                if delete {
                    self.props()
                        .send_protocol(window, self.atoms.WM_DELETE_WINDOW, self.last_time);
                } else {
                    let _ = self.conn.kill_client(window);
                }
            }
            Command::Frame { id, frame } => {
                let Some(window) = self.by_id.get(&id).copied() else {
                    return;
                };
                let Some(client) = self.clients.get_mut(&window) else {
                    return;
                };
                match frame {
                    Some(frame) => {
                        let extents_changed = client.extents != frame.extents;
                        client.extents = frame.extents;
                        if extents_changed {
                            let rect = client.rect;
                            self.place(window, rect);
                        }
                        let client = self.clients.get_mut(&window).unwrap();
                        if !self.effects.contains_key(&id) {
                            client.frame.draw(&self.conn, &self.visual, &frame, self.scale);
                        }
                        client.last_frame = Some(frame);
                    }
                    None => {
                        client.last_frame = None;
                        if client.extents != Extents::default() {
                            client.extents = Extents::default();
                            let rect = client.rect;
                            self.place(window, rect);
                        }
                        let client = self.clients.get_mut(&window).unwrap();
                        client
                            .frame
                            .draw(&self.conn, &self.visual, &Frame::default(), self.scale);
                    }
                }
                self.publish_states(window);
            }
            Command::Overlay { key, rect, image, .. } => {
                let rect = self.to_pixels(rect);
                match self.overlays.get_mut(&key) {
                    Some(overlay) => overlay.update(&self.conn, &self.visual, rect, &image),
                    None => {
                        if let Ok(overlay) = OverlayWindow::create(&self.conn, &self.visual, rect, &image) {
                            self.overlays.insert(key, overlay);
                        }
                    }
                }
                self.set_grabbed(true);
            }
            Command::PlaceOverlay { key, rect } => {
                let rect = self.to_pixels(rect);
                if let Some(overlay) = self.overlays.get_mut(&key) {
                    overlay.move_to(&self.conn, rect.x, rect.y);
                }
            }
            Command::ClearOverlay(key) => {
                if let Some(mut overlay) = self.overlays.remove(&key) {
                    overlay.destroy(&self.conn);
                }
                // A drag still under way keeps the pointer: letting it go would leave the
                // engine's move or resize the motion over its own frames alone.
                if self.overlays.is_empty() && !self.engine.grabbing() {
                    self.set_grabbed(false);
                }
            }
            Command::Cursor(name) => {
                let cursor = self.cursor(name);
                let _ = self
                    .conn
                    .change_window_attributes(self.root, &ChangeWindowAttributesAux::new().cursor(cursor));
            }
            Command::Effect { id, transform } => self.effect(id, transform),
            Command::WakeAt(at) => {
                self.wake_at = Some(self.wake_at.map_or(at, |w| w.min(at)));
            }
            Command::Desktops { count, current } => {
                let a = self.atoms;
                let props = self.props();
                props.set32(self.root, a._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL, &[count]);
                props.set32(self.root, a._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, &[current]);
                props.set32(
                    self.root,
                    a._NET_DESKTOP_VIEWPORT,
                    AtomEnum::CARDINAL,
                    &vec![0; 2 * count as usize],
                );
            }
            Command::Redraw => {
                let windows: Vec<Window> = self.clients.keys().copied().collect();
                for window in windows {
                    if let Some(client) = self.clients.get_mut(&window)
                        && let Some(frame) = client.last_frame.clone()
                        && !self.effects.contains_key(&client.id)
                    {
                        client.frame.draw(&self.conn, &self.visual, &frame, self.scale);
                    }
                }
            }
        }
    }

    fn cursor(&mut self, name: &'static str) -> xproto::Cursor {
        if let Some(cursor) = self.cursor_cache.get(name) {
            return *cursor;
        }
        let x_name = match name {
            "default" => "left_ptr",
            "grabbing" => "fleur",
            "n-resize" => "top_side",
            "s-resize" => "bottom_side",
            "w-resize" => "left_side",
            "e-resize" => "right_side",
            "nw-resize" => "top_left_corner",
            "ne-resize" => "top_right_corner",
            "sw-resize" => "bottom_left_corner",
            "se-resize" => "bottom_right_corner",
            other => other,
        };
        let cursor = [x_name, name]
            .into_iter()
            .find_map(|n| {
                self.cursors
                    .as_ref()
                    .and_then(|h| h.load_cursor(&self.conn, n).ok())
                    .filter(|&c| c != x11rb::NONE)
            })
            .unwrap_or(x11rb::NONE);
        self.cursor_cache.insert(name, cursor);
        cursor
    }

    /// Place a client's frame and the client in it for a client rectangle.
    fn place(&mut self, window: Window, rect: Rect) {
        let Some(client) = self.clients.get_mut(&window) else {
            return;
        };
        client.rect = rect;
        let scale = self.scale;
        let pixels = self
            .engine
            .x11_place_pixels(client.id, rect)
            .unwrap_or_else(|| Rect::new(rect.x * scale, rect.y * scale, rect.w * scale, rect.h * scale));
        let extents = Extents {
            top: client.extents.top * scale,
            left: client.extents.left * scale,
            right: client.extents.right * scale,
            bottom: client.extents.bottom * scale,
        };
        let rect = pixels;
        let mut frame_extents = extents;
        if client.shaded {
            frame_extents.bottom = 0;
        }
        if client.shaded || client.client_hidden {
            let frame_rect = Rect::new(
                rect.x - extents.left,
                rect.y - extents.top,
                rect.w + extents.left + extents.right,
                extents.top + frame_extents.bottom,
            );
            client.frame.rect = frame_rect;
            client.frame.client = rect;
            client.frame.extents = extents;
            let _ = self.conn.configure_window(
                client.frame.window,
                &ConfigureWindowAux::new()
                    .x(frame_rect.x)
                    .y(frame_rect.y)
                    .width(frame_rect.w.max(1) as u32)
                    .height(frame_rect.h.max(1) as u32),
            );
            let _ = self.conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(extents.left)
                    .y(extents.top)
                    .width(rect.w.max(1) as u32)
                    .height(rect.h.max(1) as u32),
            );
        } else {
            client.frame.place(&self.conn, window, rect, extents);
        }
        let client = &self.clients[&window];
        self.send_configure_notify(client);
    }

    fn configure(&mut self, id: WindowId, rect: Rect, states: States) {
        let Some(window) = self.by_id.get(&id).copied() else {
            return;
        };
        let Some(client) = self.clients.get_mut(&window) else {
            return;
        };
        let was_minimized = client.states.minimized || client.states.hidden;
        client.states = states;
        if rect.w > 0 && rect.h > 0 {
            self.place(window, rect);
        }
        let client = self.clients.get_mut(&window).unwrap();
        let minimized = states.minimized || states.hidden;
        if minimized && !was_minimized {
            if client.mapped && !client.client_hidden {
                client.ignore_unmaps += 1;
                let _ = self.conn.unmap_window(window);
            }
            let _ = self.conn.unmap_window(client.frame.window);
            self.set_wm_state(window, props::WM_STATE_ICONIC);
        } else if !minimized && was_minimized {
            if !client.client_hidden {
                let _ = self.conn.map_window(window);
            }
            let _ = self.conn.map_window(client.frame.window);
            self.set_wm_state(window, props::WM_STATE_NORMAL);
        }
        self.publish_states(window);
    }

    /// Stack a frame just created, which the server put at the top of the stack, just above the
    /// topmost frame, or at the bottom where there is none yet, so the override-redirect windows
    /// above the frames (a menu, a tray's strip) stay above it as [`Self::restack`] keeps them.
    fn stack_new_frame(&self, frame: Window) {
        let frames: std::collections::HashSet<Window> =
            self.clients.values().map(|c| c.frame.window).collect();
        let top = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|tree| tree.children.iter().rev().find(|w| frames.contains(w)).copied());
        let aux = match top {
            Some(top) => ConfigureWindowAux::new()
                .sibling(top)
                .stack_mode(StackMode::ABOVE),
            None => ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        };
        let _ = self.conn.configure_window(frame, &aux);
    }

    /// Order the frames as the policy says, among themselves: the top of the order goes just
    /// above the frame that is topmost now rather than to the top of the server's stack, so the
    /// override-redirect windows the server put above the frames (a menu, a browser's permission
    /// bubble, a tooltip) stay above them and keep taking their clicks.
    fn restack(&mut self, order: &[WindowId]) {
        let frames: std::collections::HashSet<Window> =
            self.clients.values().map(|c| c.frame.window).collect();
        let top_now = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|tree| tree.children.iter().rev().find(|w| frames.contains(w)).copied());
        let mut previous: Option<Window> = None;
        let mut stacking = Vec::new();
        for id in order.iter().rev() {
            let Some(window) = self.by_id.get(id).copied() else {
                continue;
            };
            let Some(client) = self.clients.get(&window) else {
                continue;
            };
            let frame = client.frame.window;
            let aux = match (previous, top_now) {
                (None, Some(top)) if top == frame => None,
                (None, Some(top)) => Some(
                    ConfigureWindowAux::new()
                        .sibling(top)
                        .stack_mode(StackMode::ABOVE),
                ),
                (None, None) => Some(ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)),
                (Some(above), _) => Some(
                    ConfigureWindowAux::new()
                        .sibling(above)
                        .stack_mode(StackMode::BELOW),
                ),
            };
            if let Some(aux) = aux {
                let _ = self.conn.configure_window(frame, &aux);
            }
            previous = Some(frame);
            stacking.push(window);
        }
        stacking.reverse();
        for overlay in self.overlays.values() {
            let _ = self.conn.configure_window(
                overlay.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
        }
        self.props().set32(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &stacking,
        );
    }

    /// The server's time now, from the `PropertyNotify` of a zero-length append to a property of
    /// the check window (ICCCM 2.1); the time of the last event seen where the connection fails.
    fn server_time(&mut self) -> u32 {
        let Ok(appended) = self.conn.change_property(
            PropMode::APPEND,
            self.check_window,
            self.atoms._SELKIES_WM_TIMESTAMP,
            AtomEnum::INTEGER,
            32,
            0,
            &[],
        ) else {
            return self.last_time;
        };
        // An error reaches the event queue with the request's sequence number's low half.
        let sequence = appended.sequence_number() as u16;
        drop(appended);
        if self.conn.flush().is_err() {
            return self.last_time;
        }
        loop {
            match self.conn.wait_for_event() {
                Ok(XEvent::PropertyNotify(e))
                    if e.window == self.check_window && e.atom == self.atoms._SELKIES_WM_TIMESTAMP =>
                {
                    return e.time;
                }
                Ok(XEvent::Error(e)) if e.sequence == sequence => return self.last_time,
                Ok(event) => self.deferred.push_back(event),
                Err(_) => return self.last_time,
            }
        }
    }

    fn next_monotonic_focus_time(&mut self, last: u32) -> u32 {
        let mut time = match self.event_time {
            x11rb::CURRENT_TIME => self.server_time(),
            time => time,
        };
        // X timestamps wrap; the later of two is the one less than half the range ahead.
        let later = |time: u32| last == x11rb::CURRENT_TIME || time.wrapping_sub(last).cast_signed() > 0;
        for _ in 0..FOCUS_READS {
            if later(time) {
                break;
            }
            time = self.server_time();
            if !later(time) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if later(time) { time } else { last }
    }

    /// Focus a window, or the pointer's root for none, stamped with the time of the input event
    /// that caused it or, where none did (a window mapping, an activation from elsewhere), the
    /// server's time, and always later than the manager's last focus, which an input event
    /// handled after a later read of the server's time is not. The server ignores a
    /// `SetInputFocus` stamped before its last focus change, which a client's own moves on (GTK
    /// answers `WM_TAKE_FOCUS` with one), so an older stamp leaves the input focus where it was
    /// while `_NET_ACTIVE_WINDOW` names the new window, and one as old lets the last window's
    /// client, answering late, take the focus back.
    fn set_focus(&mut self, id: Option<WindowId>) {
        if id.is_some_and(|i| self.engine.is_agent_window(i)) {
            self.apply_agent_focus(id);
            return;
        }
        self.focus_time = self.next_monotonic_focus_time(self.focus_time);
        let time = self.focus_time;
        self.focus_handoff = None;
        match id.and_then(|id| self.by_id.get(&id).copied()) {
            Some(window) => {
                let take_focus = self
                    .clients
                    .get(&window)
                    .is_some_and(|c| c.protocols.contains(&self.atoms.WM_TAKE_FOCUS));
                if id.is_some_and(|id| self.engine.x11_focus_via_protocol(id)) {
                    self.focus_handoff = id.map(FocusHandoff::Offered);
                    // ICCCM globally active clients choose their own focus window.
                    self.props().send_protocol(window, self.atoms.WM_TAKE_FOCUS, time);
                    return;
                }
                let _ = self.conn.set_input_focus(InputFocus::PARENT, window, time);
                if take_focus {
                    self.props().send_protocol(window, self.atoms.WM_TAKE_FOCUS, time);
                }
            }
            None => {
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::POINTER_ROOT, self.root, time);
            }
        }
        self.publish_focus(id);
    }

    /// Publish focus after a direct focus request or a client has taken the offered focus.
    fn publish_focus(&mut self, id: Option<WindowId>) {
        let previous = self.focus;
        self.focus = id;
        let window = id.and_then(|id| self.by_id.get(&id).copied()).unwrap_or(0);
        self.props().set32(
            self.root,
            self.atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW,
            &[window],
        );
        for changed in [previous, id].into_iter().flatten() {
            if let Some(window) = self.by_id.get(&changed).copied() {
                self.publish_states(window);
            }
        }
    }

    /// Read the current focus before accepting a queued FocusIn as a client handoff.
    fn confirm_client_focus(&mut self, window: Window) {
        let Some(id) = self.id_of(window) else { return };
        if self.focus == Some(id) {
            return;
        }
        let next = match self.focus_handoff {
            Some(FocusHandoff::Offered(_)) => self.focus.map(FocusHandoff::ReturnTo),
            Some(FocusHandoff::ReturnTo(owner)) if owner == id => None,
            _ => return,
        };
        let Some(reply) = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        let mut focused = reply.focus;
        while focused != window {
            if focused <= 1 || focused == self.root {
                return;
            }
            let Some(tree) = self.conn.query_tree(focused).ok().and_then(|c| c.reply().ok()) else {
                return;
            };
            focused = tree.parent;
        }
        let mut out = Vec::new();
        if self.engine.confirm_x11_focus(id, &mut out) {
            self.focus_handoff = next;
            self.publish_focus(Some(id));
            for command in out {
                self.apply(command);
            }
        }
    }

    /// An effect on X11: the frame alone moves, the client hidden while it runs; a shade keeps
    /// the client hidden under its title bar.
    fn effect(&mut self, id: WindowId, transform: Option<Transform>) {
        let Some(window) = self.by_id.get(&id).copied() else {
            return;
        };
        let Some((shaded, hidden, activated, extents, rect, minimized)) =
            self.clients.get(&window).map(|c| {
                (
                    c.shaded,
                    c.client_hidden,
                    c.states.activated,
                    c.extents,
                    c.rect,
                    c.states.minimized,
                )
            })
        else {
            return;
        };
        match transform {
            Some(t)
                if matches!(
                    t.kind,
                    pixelflux::wm::EffectKind::Map
                        | pixelflux::wm::EffectKind::Resize
                        | pixelflux::wm::EffectKind::Close
                        | pixelflux::wm::EffectKind::Slide
                ) => {}
            Some(t) if t.kind == pixelflux::wm::EffectKind::Shade => {
                if shaded {
                    return;
                }
                if let Some(client) = self.clients.get_mut(&window) {
                    client.shaded = true;
                    if !client.client_hidden {
                        client.client_hidden = true;
                        client.ignore_unmaps += 1;
                        let _ = self.conn.unmap_window(window);
                    }
                }
                self.place(window, rect);
                self.publish_states(window);
            }
            Some(t) => {
                let color = self.title_color(activated);
                let plain = self.to_pixels(t.rect.grown(extents));
                if let Some(client) = self.clients.get_mut(&window) {
                    if !hidden {
                        client.client_hidden = true;
                        client.ignore_unmaps += 1;
                        let _ = self.conn.unmap_window(window);
                    }
                    client.frame.show_plain(&self.conn, plain, color);
                }
                self.effects.insert(id, t);
            }
            None => {
                let was_effect = self.effects.remove(&id).is_some();
                if let Some(client) = self.clients.get_mut(&window) {
                    client.shaded = false;
                    if client.client_hidden && (was_effect || shaded) {
                        client.client_hidden = false;
                        if !minimized {
                            let _ = self.conn.map_window(window);
                        }
                    }
                }
                self.place(window, rect);
                if let Some(client) = self.clients.get_mut(&window)
                    && let Some(frame) = client.last_frame.clone()
                {
                    client.frame.draw(&self.conn, &self.visual, &frame, self.scale);
                }
                self.publish_states(window);
            }
        }
    }

    /// The title bar's color as an X pixel, for a frame shown plainly.
    fn title_color(&self, active: bool) -> u32 {
        let look = self.engine.look();
        let color = if active {
            look.palette.title_active
        } else {
            look.palette.title_inactive
        }
        .to_color_u8();
        (u32::from(color.red()) << 16) | (u32::from(color.green()) << 8) | u32::from(color.blue())
    }

    // ---- events ----------------------------------------------------------------------------------

    fn handle(&mut self, event: XEvent) {
        self.event_time = match &event {
            XEvent::ButtonPress(e) | XEvent::ButtonRelease(e) => e.time,
            XEvent::MotionNotify(e) => e.time,
            XEvent::EnterNotify(e) | XEvent::LeaveNotify(e) => e.time,
            XEvent::KeyPress(e) | XEvent::KeyRelease(e) => e.time,
            _ => x11rb::CURRENT_TIME,
        };
        self.handle_event(event);
        self.event_time = x11rb::CURRENT_TIME;
    }

    fn handle_event(&mut self, event: XEvent) {
        match event {
            XEvent::MapRequest(e) => {
                if self.clients.contains_key(&e.window) {
                    let id = self.clients[&e.window].id;
                    self.dispatch(Event::Request {
                        id,
                        request: Request::Unminimize,
                    });
                } else {
                    self.manage(e.window);
                }
            }
            XEvent::MapNotify(e) if e.override_redirect && e.event == self.root => {
                self.popup_mapped(e.window);
                self.keep_pinned_agent_above_foreign_override(e.window);
            }
            XEvent::ConfigureNotify(e) if e.event == self.root => {
                if let Some(popup) = self.popups.iter_mut().find(|p| p.window == e.window) {
                    popup.pixels = Rect::new(
                        i32::from(e.x),
                        i32::from(e.y),
                        i32::from(e.width) + 2 * i32::from(e.border_width),
                        i32::from(e.height) + 2 * i32::from(e.border_width),
                    );
                }
            }
            XEvent::UnmapNotify(e) => {
                self.popups.retain(|p| p.window != e.window);
                // One unmap reaches the manager twice, from the client's own StructureNotify and
                // from its parent's SubstructureNotify; only the client's copy, or the synthetic
                // one the ICCCM has a withdrawing client send to the root, is counted.
                let synthetic = e.response_type & 0x80 != 0;
                if e.event != e.window && !(synthetic && e.event == self.root) {
                    return;
                }
                let Some(client) = self.clients.get_mut(&e.window) else {
                    return;
                };
                if client.ignore_unmaps > 0 {
                    client.ignore_unmaps -= 1;
                    return;
                }
                let id = client.id;
                client.mapped = false;
                self.dispatch(Event::Unmapped { id });
                self.unmanage(e.window, false);
                self.dispatch(Event::Removed { id });
            }
            XEvent::DestroyNotify(e) => {
                self.popups.retain(|p| p.window != e.window);
                if let Some(id) = self.id_of(e.window) {
                    let mapped = self.clients[&e.window].mapped;
                    if mapped {
                        self.dispatch(Event::Unmapped { id });
                    }
                    if let Some(mut client) = self.clients.remove(&e.window) {
                        self.by_id.remove(&id);
                        self.effects.remove(&id);
                        self.client_agent_flags.remove(&e.window);
                        client.frame.destroy(&self.conn);
                        if client.strut.is_some() {
                            self.publish_outputs();
                        }
                    }
                    self.dispatch(Event::Removed { id });
                    self.publish_client_list();
                    self.sync_agent_state();
                }
            }
            XEvent::ConfigureRequest(e) => self.configure_request(e),
            XEvent::PropertyNotify(e) => self.property_notify(e),
            XEvent::ClientMessage(e) => self.client_message(e),
            XEvent::FocusIn(e)
                if e.response_type & 0x80 == 0
                    && matches!(
                        e.mode,
                        xproto::NotifyMode::NORMAL | xproto::NotifyMode::WHILE_GRABBED
                    )
                    && !matches!(
                        e.detail,
                        xproto::NotifyDetail::POINTER
                            | xproto::NotifyDetail::POINTER_ROOT
                            | xproto::NotifyDetail::NONE
                    ) =>
            {
                if let Some(id) = self.id_of(e.event)
                    && self.engine.is_agent_window(id)
                {
                    if let Some(reply) = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok()) {
                        let mut focused = reply.focus;
                        let mut stole_core = false;
                        while focused > 1 && focused != self.root {
                            if focused == e.event {
                                stole_core = true;
                                break;
                            }
                            let Some(tree) = self.conn.query_tree(focused).ok().and_then(|c| c.reply().ok())
                            else {
                                break;
                            };
                            focused = tree.parent;
                        }
                        if stole_core {
                            let restore = self.focus;
                            self.set_focus(restore);
                            self.apply_agent_focus(self.engine.agent_focus().or(Some(id)));
                        }
                    }
                } else {
                    self.confirm_client_focus(e.event);
                }
            }
            XEvent::ButtonPress(e) => {
                let (seat, agent_win, _) = self.pointer_seat_for_event(e.event, e.child, e.root_x, e.root_y);
                if seat == crate::core::PointerSeat::Agent
                    && let Some(id) = agent_win
                {
                    if let Some(&window) = self.by_id.get(&id) {
                        self.recheck_client_pointer(window);
                    }
                    let mut cmds = Vec::new();
                    self.engine.focus_agent_from_x11(id, true, &mut cmds);
                    self.apply_and_sync(cmds);
                }
                self.last_time = e.time;
                self.button_on_seat(
                    seat,
                    e.event,
                    e.child,
                    f64::from(e.root_x) / f64::from(self.scale),
                    f64::from(e.root_y) / f64::from(self.scale),
                    e.detail,
                    e.state.into(),
                    true,
                    e.time,
                );
            }
            XEvent::ButtonRelease(e) => {
                let (seat, _, _) = self.pointer_seat_for_event(e.event, e.child, e.root_x, e.root_y);
                self.last_time = e.time;
                self.button_on_seat(
                    seat,
                    e.event,
                    e.child,
                    f64::from(e.root_x) / f64::from(self.scale),
                    f64::from(e.root_y) / f64::from(self.scale),
                    e.detail,
                    e.state.into(),
                    false,
                    e.time,
                );
                if seat == crate::core::PointerSeat::Agent {
                    self.sync_agent_state();
                }
            }
            XEvent::MotionNotify(e) => {
                let (seat, _, under) = self.pointer_seat_for_event(e.event, e.child, e.root_x, e.root_y);
                self.last_time = e.time;
                self.dispatch_for_seat(
                    seat,
                    PointerEvent {
                        x: f64::from(e.root_x) / f64::from(self.scale),
                        y: f64::from(e.root_y) / f64::from(self.scale),
                        kind: PointerKind::Motion,
                        modifiers: self.keymap.modifiers(e.state.into()),
                        time: e.time,
                    },
                    under,
                );
            }
            XEvent::EnterNotify(e) => self.crossed(&e, true),
            XEvent::LeaveNotify(e) => self.crossed(&e, false),
            // A key's event carries the place of its own seat's pointer. The binds act on the user's
            // windows, so a key the agent presses on its screen runs none.
            XEvent::KeyPress(e) | XEvent::KeyRelease(e) if self.is_agent_key(&e) => {}
            XEvent::KeyPress(e) => {
                self.last_time = e.time;
                self.key(e.detail, e.state.into(), true);
            }
            XEvent::KeyRelease(e) => {
                self.last_time = e.time;
                self.key(e.detail, e.state.into(), false);
            }
            XEvent::XinputHierarchy(_) => {
                self.sync_agent_mpx_devices(false);
            }
            XEvent::XinputRawKeyPress(e) => {
                if self.agent_master_kbd == Some(e.deviceid)
                    || (self.agent_master_kbd.is_some() && e.deviceid != self.core_master_kbd)
                {
                    return;
                }
                if self.engine.release_bind_armed() {
                    let (keysym, _) = self.keymap.keysym(e.detail.min(255) as u8, false);
                    self.engine.note_key_pressed(keysym);
                }
            }
            XEvent::MappingNotify(_) => {
                if let Ok(keymap) = Keymap::read(&self.conn) {
                    self.keymap = keymap;
                    self.grab_keys();
                }
            }
            XEvent::RandrScreenChangeNotify(_) | XEvent::RandrNotify(_) => self.publish_outputs(),
            XEvent::ShapeNotify(e) => self.sync_client_shape(e.affected_window),
            XEvent::SelectionClear(e) => {
                if e.selection == self.atoms.WM_S0 {
                    log::warn!(target: "wm", "another window manager took WM_S0; leaving the screen to it");
                    self.running.store(false, Ordering::Relaxed);
                }
            }
            XEvent::Error(e) => {
                log::debug!(target: "wm", "X error: {e:?}");
            }
            _ => {}
        }
    }

    /// The pointer `entered` a window or left one, a motion to the engine. The focus follows it
    /// only into a window, by the user's own hand: a menu, a window switch, or a replayed click
    /// that ends makes crossings too, and a held button is a drag.
    fn crossed(&mut self, e: &xproto::EnterNotifyEvent, entered: bool) {
        self.last_time = e.time;
        let held = e.state.intersects(
            xproto::KeyButMask::BUTTON1
                | xproto::KeyButMask::BUTTON2
                | xproto::KeyButMask::BUTTON3
                | xproto::KeyButMask::BUTTON4
                | xproto::KeyButMask::BUTTON5,
        );
        let follows = entered && e.mode == xproto::NotifyMode::NORMAL && !held;
        let (seat, agent_win, under) = self.pointer_seat_for_event(e.event, e.child, e.root_x, e.root_y);
        if seat == crate::core::PointerSeat::Agent
            && follows
            && self.engine.follow_mouse()
            && let Some(id) = agent_win
        {
            let mut cmds = Vec::new();
            self.engine.focus_agent_from_x11(id, false, &mut cmds);
            self.apply_and_sync(cmds);
        }
        self.engine.pause_follow_mouse(!follows);
        self.dispatch_for_seat(
            seat,
            PointerEvent {
                x: f64::from(e.root_x) / f64::from(self.scale),
                y: f64::from(e.root_y) / f64::from(self.scale),
                kind: PointerKind::Motion,
                modifiers: self.keymap.modifiers(e.state.into()),
                time: e.time,
            },
            under,
        );
        self.engine.pause_follow_mouse(false);
    }

    /// What lies under an event: the managed window the event or its child belongs to.
    fn under_at(&self, event: Window, child: Window) -> Under {
        let window = self
            .client_of_window(event)
            .or_else(|| self.client_of_window(child))
            .and_then(|w| self.id_of(w));
        Under {
            window,
            top_layer: false,
            desktop: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn button_on_seat(
        &mut self,
        seat: crate::core::PointerSeat,
        event: Window,
        child: Window,
        x: f64,
        y: f64,
        detail: u8,
        state: u16,
        pressed: bool,
        time: u32,
    ) {
        let under = self.under_at(event, child);
        let on_client = self.clients.contains_key(&event);
        let seat_grabbed = match seat {
            crate::core::PointerSeat::User => self.moveresize_grab || self.grabbed,
            crate::core::PointerSeat::Agent => self.engine.agent_grabbing(),
        };
        let replayed_slot = match seat {
            crate::core::PointerSeat::User => &mut self.replayed,
            crate::core::PointerSeat::Agent => &mut self.agent_replayed,
        };
        // A press replayed to a client that takes none climbs to its frame, with its release. It
        // was handled already, and what came between would be undone by it: the window a click had
        // activated would lose the focus to the one clicked. A client that takes presses consumes
        // the replay itself, so `climbed` stays false and active WM grabs never lose a release.
        if !on_client && !seat_grabbed {
            if let Some(replayed) = replayed_slot {
                if pressed && replayed.button == detail && replayed.time == time {
                    replayed.climbed = true;
                    return;
                }
                if !pressed && replayed.button == detail && replayed.climbed {
                    *replayed_slot = None;
                    return;
                }
            }
            *replayed_slot = None;
        } else if pressed
            || (on_client
                && replayed_slot
                    .as_ref()
                    .is_some_and(|replayed| replayed.button == detail))
        {
            *replayed_slot = None;
        }
        let kind = match detail {
            1 => PointerKind::Button {
                button: BTN_LEFT,
                pressed,
            },
            2 => PointerKind::Button {
                button: BTN_MIDDLE,
                pressed,
            },
            3 => PointerKind::Button {
                button: BTN_RIGHT,
                pressed,
            },
            4 | 5 => {
                if !pressed {
                    if on_client {
                        if seat == crate::core::PointerSeat::Agent
                            && let Some(ptr) = self.agent_master_ptr
                        {
                            let _ = self.conn.xinput_xi_allow_events(
                                time,
                                ptr,
                                xinput::EventMode::REPLAY_DEVICE,
                                0,
                                x11rb::NONE,
                            );
                        }
                        let _ = self.conn.allow_events(xproto::Allow::REPLAY_POINTER, time);
                    }
                    return;
                }
                PointerKind::Axis {
                    horizontal: 0.0,
                    vertical: if detail == 4 { -1.0 } else { 1.0 },
                }
            }
            other => PointerKind::Button {
                button: 0x110 + u32::from(other) - 1,
                pressed,
            },
        };
        let verdict = self.dispatch_for_seat(
            seat,
            PointerEvent {
                x,
                y,
                kind,
                modifiers: self.keymap.modifiers(state),
                time,
            },
            under,
        );
        if seat == crate::core::PointerSeat::User {
            if self.moveresize_grab && !self.engine.grabbing() {
                self.moveresize_grab = false;
                let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            }
            if self.grabbed && self.overlays.is_empty() && !self.engine.grabbing() {
                self.set_grabbed(false);
            }
        }
        if on_client && pressed {
            let (mode, xi_mode) = match verdict {
                Verdict::Pass => (xproto::Allow::REPLAY_POINTER, xinput::EventMode::REPLAY_DEVICE),
                Verdict::Consumed => (xproto::Allow::ASYNC_POINTER, xinput::EventMode::ASYNC_DEVICE),
            };
            if seat == crate::core::PointerSeat::Agent
                && let Some(ptr) = self.agent_master_ptr
            {
                let _ = self
                    .conn
                    .xinput_xi_allow_events(time, ptr, xi_mode, 0, x11rb::NONE);
            }
            let _ = self.conn.allow_events(mode, time);
            if verdict == Verdict::Pass {
                let replayed_slot = match seat {
                    crate::core::PointerSeat::User => &mut self.replayed,
                    crate::core::PointerSeat::Agent => &mut self.agent_replayed,
                };
                *replayed_slot = Some(Replayed {
                    button: detail,
                    time,
                    climbed: false,
                });
            }
            if verdict == Verdict::Pass
                && let PointerKind::Button { button, .. } = kind
            {
                // The replayed press ends the grab, so its release goes to the client alone:
                // the engine's press ends here, else a later release would read as its click.
                self.dispatch_for_seat(
                    seat,
                    PointerEvent {
                        x,
                        y,
                        kind: PointerKind::Button {
                            button,
                            pressed: false,
                        },
                        modifiers: self.keymap.modifiers(state),
                        time,
                    },
                    under,
                );
            }
        }
    }

    fn key(&mut self, keycode: u8, state: u16, pressed: bool) {
        let modifiers = self.keymap.modifiers(state);
        let (keysym, base) = self.keymap.keysym(keycode, modifiers.shift);
        self.dispatch(Event::Key(KeyEvent {
            keysym,
            base_keysym: base,
            keycode: u32::from(keycode),
            pressed,
            modifiers,
        }));
    }

    fn configure_request(&mut self, e: xproto::ConfigureRequestEvent) {
        let mask = e.value_mask;
        let Some(client) = self.clients.get(&e.window) else {
            let mut aux = ConfigureWindowAux::new();
            if mask.contains(xproto::ConfigWindow::X) {
                aux = aux.x(i32::from(e.x));
            }
            if mask.contains(xproto::ConfigWindow::Y) {
                aux = aux.y(i32::from(e.y));
            }
            if mask.contains(xproto::ConfigWindow::WIDTH) {
                aux = aux.width(u32::from(e.width));
            }
            if mask.contains(xproto::ConfigWindow::HEIGHT) {
                aux = aux.height(u32::from(e.height));
            }
            if mask.contains(xproto::ConfigWindow::BORDER_WIDTH) {
                aux = aux.border_width(u32::from(e.border_width));
            }
            if mask.contains(xproto::ConfigWindow::SIBLING) {
                aux = aux.sibling(e.sibling);
            }
            if mask.contains(xproto::ConfigWindow::STACK_MODE) {
                aux = aux.stack_mode(e.stack_mode);
            }
            let _ = self.conn.configure_window(e.window, &aux);
            return;
        };
        let id = client.id;
        let mut rect = client.rect;
        if mask.contains(xproto::ConfigWindow::X) {
            rect.x = self.logical_pos(i32::from(e.x));
        }
        if mask.contains(xproto::ConfigWindow::Y) {
            rect.y = self.logical_pos(i32::from(e.y));
        }
        if mask.contains(xproto::ConfigWindow::WIDTH) {
            rect.w = self.logical_len(i32::from(e.width));
        }
        if mask.contains(xproto::ConfigWindow::HEIGHT) {
            rect.h = self.logical_len(i32::from(e.height));
        }
        self.dispatch(Event::Request {
            id,
            request: Request::Geometry(rect),
        });
        if mask.contains(xproto::ConfigWindow::STACK_MODE) {
            let request = match e.stack_mode {
                StackMode::ABOVE | StackMode::TOP_IF => Some(Request::Raise),
                StackMode::BELOW | StackMode::BOTTOM_IF => Some(Request::Lower),
                _ => None,
            };
            if let Some(request) = request {
                self.dispatch(Event::Request { id, request });
            }
        }
        if let Some(client) = self.clients.get(&e.window) {
            self.send_configure_notify(client);
        }
    }

    /// Tell the policy where a taskbar shows a window, from the window's
    /// `_NET_WM_ICON_GEOMETRY`, in logical coordinates.
    fn publish_icon_geometry(&mut self, window: Window, id: WindowId) {
        let rect = self
            .props()
            .icon_geometry(window)
            .map(|pixels| self.to_logical(pixels));
        self.dispatch(Event::TaskbarRect { id, rect });
    }

    fn property_notify(&mut self, e: xproto::PropertyNotifyEvent) {
        if e.window == self.root {
            if e.atom == u32::from(AtomEnum::RESOURCE_MANAGER) {
                self.update_scale();
            } else if e.atom == self.atoms._SELKIES_AGENT_SCREEN {
                if self.in_process_agent_screen.is_none() {
                    self.refresh_agent_screen();
                    self.outputs.clear();
                    self.publish_outputs();
                }
            } else if e.atom == self.atoms._SELKIES_AGENT_PINNED_WINDOW {
                self.refresh_agent_pinned_window();
            } else if e.atom == self.atoms._SELKIES_AGENT_SEAT_STATE {
                self.sanitize_agent_seat_state_prop();
            }
            return;
        }
        let Some(client) = self.clients.get(&e.window) else {
            return;
        };
        let a = self.atoms;
        let id = client.id;
        let rect = client.rect;
        if e.atom == a._NET_WM_STRUT || e.atom == a._NET_WM_STRUT_PARTIAL {
            let strut = self.props().strut(e.window);
            if let Some(client) = self.clients.get_mut(&e.window) {
                client.strut = strut;
            }
            self.publish_outputs();
            return;
        }
        if e.atom == a._NET_WM_ICON_GEOMETRY {
            self.publish_icon_geometry(e.window, id);
            return;
        }
        if [
            a.WM_NAME,
            a._NET_WM_NAME,
            a.WM_CLASS,
            a.WM_HINTS,
            a.WM_PROTOCOLS,
            a.WM_NORMAL_HINTS,
            a.WM_TRANSIENT_FOR,
            a._NET_WM_WINDOW_TYPE,
            a._MOTIF_WM_HINTS,
        ]
        .contains(&e.atom)
        {
            self.update_client_info(e.window, id, rect);
        }
    }

    fn client_message(&mut self, e: xproto::ClientMessageEvent) {
        let a = self.atoms;
        let data = e.data.as_data32();
        if e.type_ == a._SELKIES_MOVE_TO_AGENT {
            let Some(client_win) = self.client_of_window(e.window) else {
                return;
            };
            let Some(id) = self.id_of(client_win) else {
                return;
            };
            let mut out = Vec::new();
            if data[0] != 0 {
                if self.agent_screen_px.is_none() && self.in_process_agent_screen.is_none() {
                    self.refresh_agent_screen();
                    self.outputs.clear();
                    self.publish_outputs();
                }
                self.engine.send_window_to_agent_screen(id, &mut out);
            } else {
                self.engine.pull_window_from_agent_screen(id, &mut out);
            }
            self.apply_and_sync(out);
            return;
        }
        if e.type_ == a._NET_CURRENT_DESKTOP {
            // A program that activates a window goes to the window's desktop first, and sends this
            // for one that is on all of them, as those of the agent screen are.
            if data[0] != ALL_DESKTOPS {
                self.dispatch(Event::ActivateDesktop(data[0]));
            }
            return;
        }
        if e.type_ == a._NET_SHOWING_DESKTOP {
            let on = data[0] != 0;
            self.props().set32(
                self.root,
                a._NET_SHOWING_DESKTOP,
                AtomEnum::CARDINAL,
                &[u32::from(on)],
            );
            self.dispatch(Event::ShowDesktop(on));
            return;
        }
        if e.type_ == a._NET_REQUEST_FRAME_EXTENTS && !self.clients.contains_key(&e.window) {
            let extents = self.px_extents(crate::frame::extents(&self.engine.look().style, false, false));
            self.props().set32(
                e.window,
                a._NET_FRAME_EXTENTS,
                AtomEnum::CARDINAL,
                &[
                    extents.left as u32,
                    extents.right as u32,
                    extents.top as u32,
                    extents.bottom as u32,
                ],
            );
            return;
        }
        let Some((id, states, net_states, shaded)) = self
            .clients
            .get(&e.window)
            .map(|c| (c.id, c.states, c.net_states.clone(), c.shaded))
        else {
            return;
        };
        if e.type_ == a._NET_WM_STATE {
            let action = data[0];
            for atom in [data[1], data[2]] {
                if atom == 0 {
                    continue;
                }
                let want = |current: bool| match action {
                    props::NET_WM_STATE_ADD => true,
                    props::NET_WM_STATE_REMOVE => false,
                    _ => !current,
                };
                let request =
                    if atom == a._NET_WM_STATE_MAXIMIZED_HORZ || atom == a._NET_WM_STATE_MAXIMIZED_VERT {
                        if want(states.maximized) {
                            Request::Maximize
                        } else {
                            Request::Unmaximize
                        }
                    } else if atom == a._NET_WM_STATE_FULLSCREEN {
                        if want(states.fullscreen) {
                            Request::Fullscreen(None)
                        } else {
                            Request::Unfullscreen
                        }
                    } else if atom == a._NET_WM_STATE_HIDDEN {
                        if want(states.minimized) {
                            Request::Minimize
                        } else {
                            Request::Unminimize
                        }
                    } else if atom == a._NET_WM_STATE_ABOVE {
                        let on = want(net_states.contains(&atom));
                        self.toggle_net_state(e.window, atom, on);
                        Request::Above(on)
                    } else if atom == a._NET_WM_STATE_BELOW {
                        let on = want(net_states.contains(&atom));
                        self.toggle_net_state(e.window, atom, on);
                        Request::Below(on)
                    } else if atom == a._NET_WM_STATE_SHADED {
                        Request::Shade(want(shaded))
                    } else if atom == a._NET_WM_STATE_DEMANDS_ATTENTION {
                        let on = want(net_states.contains(&atom));
                        self.toggle_net_state(e.window, atom, on);
                        Request::Attention(on)
                    } else if atom == a._NET_WM_STATE_SKIP_TASKBAR
                        || atom == a._NET_WM_STATE_SKIP_PAGER
                        || atom == a._NET_WM_STATE_MODAL
                    {
                        let on = want(net_states.contains(&atom));
                        self.toggle_net_state(e.window, atom, on);
                        self.publish_states(e.window);
                        continue;
                    } else {
                        continue;
                    };
                self.dispatch(Event::Request { id, request });
            }
        } else if e.type_ == a._NET_WM_DESKTOP {
            let desktop = (data[0] != ALL_DESKTOPS).then_some(data[0]);
            let mut out = Vec::new();
            self.engine.send_window_to_desktop(id, desktop, &mut out);
            self.apply_and_sync(out);
        } else if e.type_ == a._NET_ACTIVE_WINDOW {
            self.dispatch(Event::Request {
                id,
                request: Request::Activate,
            });
        } else if e.type_ == a._NET_CLOSE_WINDOW {
            self.dispatch(Event::Request {
                id,
                request: Request::Close,
            });
        } else if e.type_ == a.WM_CHANGE_STATE {
            if data[0] == props::WM_STATE_ICONIC {
                self.dispatch(Event::Request {
                    id,
                    request: Request::Minimize,
                });
            }
        } else if e.type_ == a._NET_WM_MOVERESIZE {
            // The drag holds the user's pointer, which is not the one that pressed there.
            if self.engine.is_agent_window(id) && self.agent_master_ptr.is_some() {
                return;
            }
            let request = match data[2] {
                0 => Request::Resize(ResizeEdge::TopLeft),
                1 => Request::Resize(ResizeEdge::Top),
                2 => Request::Resize(ResizeEdge::TopRight),
                3 => Request::Resize(ResizeEdge::Right),
                4 => Request::Resize(ResizeEdge::BottomRight),
                5 => Request::Resize(ResizeEdge::Bottom),
                6 => Request::Resize(ResizeEdge::BottomLeft),
                7 => Request::Resize(ResizeEdge::Left),
                8 | 10 => Request::Move,
                9 => Request::Resize(ResizeEdge::None),
                _ => return,
            };
            self.replayed = None;
            // The press may have been on a window of the client's that the manager hears nothing
            // of, such as a popup. The server refuses a grab stamped before it, and the drag would
            // not see its release.
            let _ = self.conn.grab_pointer(
                true,
                self.root,
                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                0u32,
                0u32,
                x11rb::CURRENT_TIME,
            );
            self.moveresize_grab = true;
            self.dispatch(Event::Request { id, request });
            if !self.engine.grabbing() {
                self.moveresize_grab = false;
                let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            }
        } else if e.type_ == a._NET_MOVERESIZE_WINDOW {
            let flags = data[0];
            let mut rect = self.clients.get(&e.window).map(|c| c.rect).unwrap_or_default();
            if flags & (1 << 8) != 0 {
                rect.x = self.logical_pos(data[1] as i32);
            }
            if flags & (1 << 9) != 0 {
                rect.y = self.logical_pos(data[2] as i32);
            }
            if flags & (1 << 10) != 0 {
                rect.w = self.logical_len(data[3] as i32);
            }
            if flags & (1 << 11) != 0 {
                rect.h = self.logical_len(data[4] as i32);
            }
            self.dispatch(Event::Request {
                id,
                request: Request::Geometry(rect),
            });
        }
    }

    fn toggle_net_state(&mut self, window: Window, atom: xproto::Atom, on: bool) {
        if let Some(client) = self.clients.get_mut(&window) {
            client.net_states.retain(|s| *s != atom);
            if on {
                client.net_states.push(atom);
            }
        }
    }
}

/// Loads the cursor theme handle from the root `RESOURCE_MANAGER` database for `screen`.
fn load_cursor_handle(conn: &RustConnection, screen: usize) -> Option<x11rb::cursor::Handle> {
    x11rb::resource_manager::new_from_default(conn)
        .ok()
        .and_then(|db| {
            x11rb::cursor::Handle::new(conn, screen, &db)
                .ok()
                .and_then(|c| c.reply().ok())
        })
}

/// The id of the output a RandR monitor called `name` is: its place among the names seen so far,
/// `known`, which the name joins. An id by the monitor's place in the list RandR gives would pass
/// to the next monitor when one before it goes, and its windows with it. A name's part after an
/// `@` is the geometry the server gave a logical monitor, not the monitor's own.
fn output_id(known: &mut Vec<String>, name: &str) -> u32 {
    let name = name.split('@').next().unwrap_or_default();
    let at = known.iter().position(|seen| seen == name).unwrap_or_else(|| {
        known.push(name.to_string());
        known.len() - 1
    });
    u32::try_from(at).unwrap_or(u32::MAX)
}

/// Validate a raw agent-screen rectangle against the live root pixel dimensions.
fn validate_agent_screen_rect(rect: Rect, root_w: i32, root_h: i32) -> Option<Rect> {
    if root_w <= 0
        || root_h <= 0
        || rect.x < 0
        || rect.y < 0
        || rect.w <= 0
        || rect.h <= 0
        || rect.x.saturating_add(rect.w) > root_w
        || rect.y.saturating_add(rect.h) > root_h
    {
        return None;
    }
    Some(rect)
}

/// Validate an untrusted root `_SELKIES_AGENT_SCREEN` `CARDINAL[4]` `[x, y, w, h]` property.
fn validate_agent_screen_prop(vals: &[u32], root_w: i32, root_h: i32) -> Option<Rect> {
    if vals.len() < 4 {
        return None;
    }
    let x = i32::try_from(vals[0]).ok()?;
    let y = i32::try_from(vals[1]).ok()?;
    let w = i32::try_from(vals[2]).ok()?;
    let h = i32::try_from(vals[3]).ok()?;
    validate_agent_screen_rect(Rect::new(x, y, w, h), root_w, root_h)
}

/// Validate and clamp an untrusted root `_SELKIES_AGENT_SEAT_STATE` `[focus_win, ptr_x, ptr_y]`.
fn validate_agent_seat_state(
    vals: &[u32],
    agent_rect: Option<Rect>,
    fallback_focus: Window,
    is_managed_agent_win: impl FnOnce(Window) -> bool,
) -> (Window, u32, u32) {
    let focus_win = match vals.first().copied().unwrap_or(0) {
        0 => x11rb::NONE,
        w if is_managed_agent_win(w) => w,
        _ => fallback_focus,
    };
    let Some(r) = agent_rect.filter(|r| r.w > 0 && r.h > 0) else {
        return (focus_win, 0, 0);
    };
    let (min_x, max_x) = (r.x.max(0), (r.right() - 1).max(r.x.max(0)));
    let (min_y, max_y) = (r.y.max(0), (r.bottom() - 1).max(r.y.max(0)));
    let (px, py) = if vals.len() >= 3 {
        let rx = i32::try_from(vals[1]).unwrap_or(i32::MAX);
        let ry = i32::try_from(vals[2]).unwrap_or(i32::MAX);
        (rx.clamp(min_x, max_x) as u32, ry.clamp(min_y, max_y) as u32)
    } else {
        ((r.x + r.w / 2).max(0) as u32, (r.y + r.h / 2).max(0) as u32)
    };
    (focus_win, px, py)
}

/// Validate an untrusted root `_SELKIES_AGENT_PINNED_WINDOW` `[win_xid]` / `[win_xid, ttl_ms]`,
/// clamping TTL to `<= 15_000 ms` and requiring a managed agent-screen window.
fn validate_agent_pinned_prop(
    vals: &[u32],
    is_managed_agent_win: impl FnOnce(Window) -> bool,
) -> Option<(Window, Duration)> {
    let raw_win = vals.first().copied().unwrap_or(0);
    let ttl_ms = vals.get(1).copied().unwrap_or(5_000).min(15_000);
    if raw_win == 0 || ttl_ms == 0 || !is_managed_agent_win(raw_win) {
        return None;
    }
    Some((raw_win, Duration::from_millis(u64::from(ttl_ms))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The second of three monitors goes and comes back: the third is the same output throughout.
    #[test]
    fn a_monitor_keeps_its_id_as_another_goes() {
        let mut known = Vec::new();
        let mut ids =
            |names: &[&str]| -> Vec<u32> { names.iter().map(|name| output_id(&mut known, name)).collect() };
        assert_eq!(ids(&["screen", "screen_1", "screen_2"]), [0, 1, 2]);
        assert_eq!(ids(&["screen", "screen_2"]), [0, 2]);
        assert_eq!(ids(&["screen", "screen_1", "screen_2"]), [0, 1, 2]);
        assert_eq!(ids(&["selkies-display2", "selkies-display2@800x600+0+0"]), [3, 3]);
    }

    /// The keymap resolves modifier masks from the modifier map and matches binds' keysyms
    /// case aside.
    #[test]
    fn the_keymap_reads_modifiers_and_keycodes() {
        let keymap = Keymap {
            min_keycode: 8,
            per_keycode: 2,
            keysyms: vec![0x61, 0x41, XK_ALT_L, 0, XK_SUPER_L, 0, 0xff09, 0xfe20],
            alt: u16::from(ModMask::M1),
            logo: u16::from(ModMask::M4),
            num_lock: u16::from(ModMask::M2),
            scroll_lock: 0,
        };
        assert_eq!(keymap.keycodes_for(0x61), vec![8]);
        assert_eq!(keymap.keysym(8, true), (0x41, 0x61));
        assert_eq!(keymap.keycodes_for(0xff09), vec![11]);
        let mods = keymap.modifiers(u16::from(ModMask::M1) | u16::from(ModMask::SHIFT));
        assert!(mods.alt && mods.shift && !mods.logo);
        assert_eq!(
            keymap.mask(mods),
            u16::from(ModMask::M1) | u16::from(ModMask::SHIFT)
        );
        assert_eq!(keymap.lock_variants().len(), 4);
    }

    /// Standard XKB layouts map `Hyper_L` to `Mod3` and `Super_L` to `Mod4`; `logo` must resolve
    /// to `Mod4` alone rather than `Mod3|Mod4` (and likewise `Alt_L` beats a separate `Meta_L`).
    #[test]
    fn modifier_map_prefers_super_over_hyper_and_alt_over_meta() {
        let mut keymap = Keymap {
            min_keycode: 8,
            per_keycode: 1,
            keysyms: vec![XK_ALT_L, XK_META_L, XK_HYPER_L, XK_SUPER_L, XK_NUM_LOCK],
            alt: 0,
            logo: 0,
            num_lock: 0,
            scroll_lock: 0,
        };
        // 8 modifier rows (shift, lock, control, mod1..mod5), 1 keycode per row:
        // mod1 = Alt_L (8), mod2 = Num_Lock (12), mod3 = Hyper_L (10), mod4 = Super_L (11),
        // mod5 = Meta_L (9).
        let modmap = [0, 0, 0, 8, 12, 10, 11, 9];
        keymap.read_modifier_map(&modmap, 1);
        assert_eq!(keymap.alt, u16::from(ModMask::M1));
        assert_eq!(keymap.logo, u16::from(ModMask::M4));
        assert_eq!(keymap.num_lock, u16::from(ModMask::M2));

        // Falls back to Meta_L / Hyper_L when Alt_L / Super_L are absent.
        let mut fallback = Keymap {
            min_keycode: 8,
            per_keycode: 1,
            keysyms: vec![XK_ALT_L, XK_META_L, XK_HYPER_L, XK_SUPER_L],
            alt: 0,
            logo: 0,
            num_lock: 0,
            scroll_lock: 0,
        };
        fallback.read_modifier_map(&[0, 0, 0, 0, 0, 10, 0, 9], 1);
        assert_eq!(fallback.alt, u16::from(ModMask::M5));
        assert_eq!(fallback.logo, u16::from(ModMask::M3));

        // Falls back to Mod1 / Mod4 when none of those keysyms are mapped.
        let mut empty = Keymap {
            min_keycode: 8,
            per_keycode: 1,
            keysyms: vec![],
            alt: 0,
            logo: 0,
            num_lock: 0,
            scroll_lock: 0,
        };
        empty.read_modifier_map(&[0; 8], 1);
        assert_eq!(empty.alt, u16::from(ModMask::M1));
        assert_eq!(empty.logo, u16::from(ModMask::M4));
    }

    #[test]
    fn untrusted_root_agent_properties_are_bounds_checked() {
        // `_SELKIES_AGENT_SCREEN`: reject zero size, overflow, negative/out-of-root bounds.
        assert_eq!(validate_agent_screen_prop(&[10, 10, 0, 1080], 4096, 2400), None);
        assert_eq!(validate_agent_screen_prop(&[10, 10, 1920, 0], 4096, 2400), None);
        assert_eq!(
            validate_agent_screen_prop(&[u32::MAX, 10, 100, 100], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[3000, 1000, 1920, 1080], 4096, 2400),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[1928, 1088, 1920, 1080], 4096, 2400),
            Some(Rect::new(1928, 1088, 1920, 1080))
        );

        // `_SELKIES_AGENT_SEAT_STATE`: clamp pointer inside agent rect and reject foreign focus_win.
        let agent = Some(Rect::new(1928, 1088, 1920, 1080));
        assert_eq!(
            validate_agent_seat_state(&[0xdead_beef, 10, u32::MAX], agent, 0x42, |w| w == 0x42),
            (0x42, 1928, 1088 + 1080 - 1)
        );
        assert_eq!(
            validate_agent_seat_state(&[0x42, 2000, 1200], agent, 0, |w| w == 0x42),
            (0x42, 2000, 1200)
        );
        assert_eq!(
            validate_agent_seat_state(&[0x42, 2000, 1200], None, 0, |_| true),
            (0x42, 0, 0)
        );

        // `_SELKIES_AGENT_PINNED_WINDOW`: clamp TTL <= 15s and require managed agent window.
        assert_eq!(validate_agent_pinned_prop(&[0x123, 999_999], |_| false), None);
        assert_eq!(validate_agent_pinned_prop(&[0x123, 0], |_| true), None);
        assert_eq!(
            validate_agent_pinned_prop(&[0x123, 999_999], |w| w == 0x123),
            Some((0x123, Duration::from_millis(15_000)))
        );
    }
}
