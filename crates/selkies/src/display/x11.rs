/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The retained X connection and every blocking RandR operation on it.
//!
//! RandR user modes are owned by the connection that created them and die with it (the
//! screen falls back to a built-in mode), so the connection stays open for the process
//! lifetime and retains its resources past disconnect (`RetainTemporary`). Retention is
//! temporary: a retained client record holds one of the server's client slots until
//! something issues `KillClient(AllTemporary)`, and a server whose Selkies is restarted
//! many times would otherwise run out of slots. So the first connection of a process reaps
//! the records its predecessors left, and when that takes the live mode with it (the
//! screen reverts), it recreates that mode at once: a brief revert on a restart, no slot
//! ever held by a finished process. No other connection retains anything: one opened for a
//! single task (`seat_desktop_windows_blocking`) would cost a slot each time.
//!
//! The connection carries a blocking timeout (`TimedStream`): an alive-but-unresponsive X
//! server (driver hang, a foreign client's server grab) would otherwise block these
//! helpers forever -- in the handshake, then in any reply wait -- while they hold the
//! lock, and every retry would park another worker behind it. The bound makes both fail
//! with a connection error, so the helpers drop this connection and fall back to their
//! subprocess paths.
//!
//! Every helper runs under `with_x11`, which connects on demand, hands the closure the
//! connection, and drops the connection on any failure other than an X protocol error
//! (`DisplayError::is_protocol`). Blocking work runs through `on_x11`, on a blocking
//! thread of the runtime, never on its workers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, IoSlice};
use std::os::fd::AsFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::{self, ConnectionExt as _, ModeInfo, SetConfig};
use x11rb::protocol::res::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, CloseDown, ConnectionExt as _, EventMask, Gravity, Kill,
    PropMode, Window,
};
use x11rb::reexports::x11rb_protocol::{parse_display, xauth};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use super::geometry::{
    AGENT_DISPLAY_ID, compute_agent_screen_placement, parse_agent_screen_dims, select_agent_output,
    validate_agent_screen_prop, window_moves,
};
use super::modes::{self, ModePool, ModeServer, ModeTimings, mode_at, target_refresh};
use super::{DisplayError, Layouts, Rect};
use crate::core::PRIMARY_DISPLAY;

/// How long a reply or the handshake may take before the connection counts as dead.
const BLOCKING_TIMEOUT: Duration = Duration::from_secs(15);

/// The root window property keeping the configured refresh, in millihertz, for every later
/// process on the same server: by then the display may run at a rate an earlier stream
/// raised it to, which is no configuration.
const CONFIGURED_REFRESH_PROP: &str = "_SELKIES_CONFIGURED_REFRESH";

/// Root window property (`CARDINAL[4]` `[x, y, w, h]`) advertising the active headless agent
/// RandR monitor across display, WM, Computer Use, and external processes.
pub const AGENT_SCREEN_PROP: &str = "_SELKIES_AGENT_SCREEN";

/// Set once by the server's X11 startup hook (`setup_agent_screen`), so `settings().agent_screen()`
/// alone governs within the server process while standalone CLI helpers like `selkies resize` can
/// still honor an active `_SELKIES_AGENT_SCREEN` already stamped on the root window.
static SERVER_AGENT_SCREEN_AUTHORITATIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn mark_server_agent_screen_authoritative() {
    SERVER_AGENT_SCREEN_AUTHORITATIVE.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn is_server_agent_screen_authoritative() -> bool {
    SERVER_AGENT_SCREEN_AUTHORITATIVE.load(std::sync::atomic::Ordering::SeqCst)
}

/// The output property a server offers on an output a client may plug in and out; its
/// presence is how the capability is detected.
const CONNECTED_PROP: &str = "Connected";

/// Window types a layout leaves where they are: the desktop window covers the root whatever
/// the layout, and a panel places itself on its monitor's edge.
const SELF_PLACING_WINDOW_TYPES: [&str; 2] =
    ["_NET_WM_WINDOW_TYPE_DESKTOP", "_NET_WM_WINDOW_TYPE_DOCK"];

/// How long a window manager is given to put the windows where they were asked to go, read
/// back and asked again meanwhile.
const MANAGER_SETTLE: Duration = Duration::from_millis(1500);

/// How far a client may sit from where it was asked to go and count as there.
const MOVE_SLACK: i32 = 2;

/// How long a desktop is given to size its background window to a new arrangement, watched
/// for one left away from the origin.
const DESKTOP_SETTLE: Duration = Duration::from_secs(3);

/// The pause between two reads of what the manager did with a request.
const MANAGER_POLL: Duration = Duration::from_millis(150);

/// `_NET_MOVERESIZE_WINDOW` flags: static gravity, x and y present, from a pager.
fn move_flags() -> u32 {
    u32::from(Gravity::STATIC) | (1 << 8) | (1 << 9) | (2 << 12)
}

/// The DPI the last `set_dpi` applied; resizes size the pane in millimeters from it.
static APPLIED_DPI: Mutex<Option<i32>> = Mutex::new(None);

/// The density the last `set_dpi` gave the desktop, or the one startup found a client-driven
/// desktop keeping where it could not be written again; `None` before either.
pub fn applied_dpi() -> Option<i32> {
    *APPLIED_DPI.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record the density the desktop was given, or keeps.
pub(crate) fn set_applied_dpi(dpi: i32) {
    *APPLIED_DPI.lock().unwrap_or_else(|e| e.into_inner()) = Some(dpi);
}

/// The current size's physical size in an `RRGetScreenInfo` reply, read off its bytes: the reply's
/// `nInfo` counts the words of its rate lists where x11rb's parser takes it for a count of lists,
/// so a server listing more than one rate per size fails that parse with the connection.
fn current_screen_mm(reply: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| Some(u16::from_ne_bytes([*reply.get(at)?, *reply.get(at + 1)?]));
    let (count, current) = (word(20)?, word(22)?);
    if current >= count {
        return None;
    }
    let size = 32 + usize::from(current) * 8;
    Some((u32::from(word(size + 4)?), u32::from(word(size + 6)?)))
}

/// The physical size RandR is told for `pixels` at the applied density (96 when none).
fn millimeters(pixels: i32) -> u32 {
    let dpi = f64::from(applied_dpi().unwrap_or(96));
    ((f64::from(pixels) * 25.4 / dpi).round() as u32).max(1)
}

/// The pluggable output each secondary display holds, so a display that stays from one
/// layout to the next keeps its output.
static OUTPUT_OF: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());

fn output_of() -> std::sync::MutexGuard<'static, BTreeMap<String, u32>> {
    OUTPUT_OF.lock().unwrap_or_else(|e| e.into_inner())
}

/// A `DefaultStream` whose waits give up after `BLOCKING_TIMEOUT`, so a hung server fails
/// the request instead of parking the caller forever.
struct TimedStream {
    inner: DefaultStream,
    timeout: Duration,
}

impl Stream for TimedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::POLLIN;
        }
        if mode.writable() {
            flags |= PollFlags::POLLOUT;
        }
        let timeout = PollTimeout::try_from(self.timeout).unwrap_or(PollTimeout::NONE);
        loop {
            let fd = self.inner.as_fd();
            let mut fds = [PollFd::new(fd, flags)];
            match poll(&mut fds, timeout) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("X server did not answer within {}s", self.timeout.as_secs()),
                    ));
                }
                Ok(_) => return Ok(()),
                Err(nix::errno::Errno::EINTR) => {}
                Err(e) => return Err(io::Error::from(e)),
            }
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.inner.write_vectored(bufs, fds)
    }
}

/// A manager's client window with its rectangle in root coordinates: `(window, x, y, w, h)`.
pub type WindowRect = (Window, i32, i32, i32, i32);

/// Live X11 root size and validated `_SELKIES_AGENT_SCREEN` rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X11ScreenshotBounds {
    pub root: (i32, i32),
    pub agent_rect: Option<Rect>,
}

/// Read the live root window size and `_SELKIES_AGENT_SCREEN` property directly from the X server.
/// Fails closed if `_SELKIES_AGENT_SCREEN` is present on the root window but invalid against `root`.
pub fn live_screenshot_bounds() -> Result<X11ScreenshotBounds> {
    with_x11(|x| x.screenshot_bounds())
}

/// One connection to the X server named by `DISPLAY`, with the atoms it interned.
pub struct X11 {
    conn: RustConnection<TimedStream>,
    /// Dedicated non-retained (`CloseDown::DESTROY_ALL`) connection that owns XFixes pointer
    /// barriers so the X server destroys them automatically when the process exits.
    barrier_conn: Option<RustConnection<TimedStream>>,
    /// The default screen's root window.
    pub root: Window,
    atoms: HashMap<String, Atom>,
    /// How many [`X11::grabbed`] calls are open, so a nested one leaves the server grabbed.
    grab_depth: u32,
    /// XFixes pointer barriers installed to confine the pointer to user displays.
    pointer_barriers: Vec<u32>,
    /// Cached outcome of probing XFixes pointer barrier support.
    xfixes_barriers_ready: Option<bool>,
}

impl Drop for X11 {
    fn drop(&mut self) {
        if let Some(bconn) = self.barrier_conn.take() {
            for barrier in self.pointer_barriers.drain(..) {
                let _ = bconn.xfixes_delete_pointer_barrier(barrier);
            }
            let _ = bconn.flush();
        }
    }
}

/// Parameters for realizing an output CRTC at a rectangle via [`X11::realize_output_at`].
struct OutputTarget<'a> {
    out_id: u32,
    ts: u32,
    rect: Rect,
    refresh: Option<f64>,
    used_crtcs: &'a [u32],
    plug_if_needed: bool,
}

/// What `connected_output_state` reads of the first connected output.
pub struct OutputState {
    pub res: randr::GetScreenResourcesReply,
    pub out_id: u32,
    pub oi: randr::GetOutputInfoReply,
    /// Every mode of the screen by id and name, and the output's own.
    pub pool: ModePool,
}

/// What `query_randr` answers: the root's size, the output's `WxH` mode names sorted, the
/// output's name (`None` on a server with no connected output), and the size its CRTC shows
/// (`None` where it drives none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RandrQuery {
    pub current: (i32, i32),
    pub resolutions: Vec<String>,
    pub output_name: Option<String>,
    pub shown: Option<(i32, i32)>,
}

/// Planned placement for the reserved agent screen.
#[derive(Clone, Copy)]
struct AgentPlan {
    output: u32,
    rect: Rect,
    root: (i32, i32),
}

/// Reserved agent monitor update bundled into a single-display [`ModeSet`].
struct AgentModeSet {
    output: u32,
    crtc: u32,
    mode_id: u32,
    rect: Rect,
    old_rect: Option<Rect>,
}

/// A mode set made ready under the grab that applies it (`X11::prepare_mode_set`): the mode
/// is made and on the output, and the CRTC it goes on is read.
pub struct ModeSet {
    /// The connected output the mode was made for.
    output: u32,
    request: (i32, i32),
    screen: (u32, u32),
    target_root: (u32, u32),
    root: (i32, i32),
    crtc: u32,
    timestamp: u32,
    current: randr::GetCrtcInfoReply,
    at: (i16, i16),
    mode_id: u32,
    rotation: randr::Rotation,
    outputs: Vec<u32>,
    rate: f64,
    agent: Option<AgentModeSet>,
}

impl ModeSet {
    /// The connected output the mode was made for, read with the resources whose
    /// configuration timestamp the mode set carries.
    pub fn output(&self) -> u32 {
        self.output
    }

    /// Whether this mode set includes a reserved `--agent-screen` output.
    pub(super) fn has_agent(&self) -> bool {
        self.agent.is_some()
    }
}

type Result<T> = std::result::Result<T, DisplayError>;

impl X11 {
    /// Open a raw X11 connection to `DISPLAY` with the blocking timeout (default `DestroyAll`).
    fn connect_raw(timeout: Duration) -> Result<(RustConnection<TimedStream>, Window)> {
        let parsed = parse_display::parse_display(None)
            .map_err(|e| DisplayError::Connection(format!("DISPLAY: {e}")))?;
        let screen_index = parsed.screen as usize;
        let mut last = None;
        for addr in parsed.connect_instruction() {
            match DefaultStream::connect(&addr) {
                Ok((stream, (family, address))) => {
                    let (auth_name, auth_data) = xauth::get_auth(family, &address, parsed.display)
                        .unwrap_or(None)
                        .unwrap_or_default();
                    let stream = TimedStream {
                        inner: stream,
                        timeout,
                    };
                    let conn = RustConnection::connect_to_stream_with_auth_info(
                        stream,
                        screen_index,
                        auth_name,
                        auth_data,
                    )?;
                    let root = conn
                        .setup()
                        .roots
                        .get(screen_index)
                        .ok_or_else(|| DisplayError::Connection("no such screen".into()))?
                        .root;
                    return Ok((conn, root));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(DisplayError::Connection(
            last.map(|e| e.to_string())
                .unwrap_or_else(|| "no address to connect to".into()),
        ))
    }

    /// Connect to the display `DISPLAY` names, with the blocking timeout. The server drops
    /// what the connection made as it closes, and its client slot with it.
    fn connect(timeout: Duration) -> Result<X11> {
        let (conn, root) = Self::connect_raw(timeout)?;
        Ok(X11 {
            conn,
            barrier_conn: None,
            root,
            atoms: HashMap::new(),
            grab_depth: 0,
            pointer_barriers: Vec::new(),
            xfixes_barriers_ready: None,
        })
    }

    /// Keep what this connection makes past its close, at the price of a client slot until
    /// the next [`X11::reap_retained_predecessors`]: for the one that owns the modes alone.
    fn retain(&self) -> Result<()> {
        self.conn
            .set_close_down_mode(CloseDown::RETAIN_TEMPORARY)?
            .check()?;
        Ok(())
    }

    /// Intern `name`, cached.
    pub fn atom(&mut self, name: &str) -> Result<Atom> {
        if let Some(a) = self.atoms.get(name) {
            return Ok(*a);
        }
        let atom = self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
        self.atoms.insert(name.to_string(), atom);
        Ok(atom)
    }

    /// The name of `atom`.
    fn atom_name(&self, atom: Atom) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.conn.get_atom_name(atom)?.reply()?.name).into_owned())
    }

    /// Round-trip to the server, so every queued request has been carried out.
    pub fn sync(&self) -> Result<()> {
        self.conn.get_input_focus()?.reply()?;
        Ok(())
    }

    /// Flush queued requests to the server.
    pub fn flush(&self) -> Result<()> {
        self.conn.flush()?;
        Ok(())
    }

    /// The root window's size.
    pub fn root_size(&self) -> Result<(i32, i32)> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        Ok((i32::from(g.width), i32::from(g.height)))
    }

    /// A 32-bit property of `win`, empty where it is unset.
    fn prop32(&self, win: Window, property: Atom, kind: impl Into<Atom>) -> Result<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, win, property, kind, 0, u32::MAX)?
            .reply()?;
        Ok(reply.value32().map(|v| v.collect()).unwrap_or_default())
    }

    /// Where `win`'s origin sits in root coordinates, and its size.
    fn window_rect(&self, win: Window) -> Result<Rect> {
        let geom = self.conn.get_geometry(win)?.reply()?;
        let at = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)?
            .reply()?;
        Ok((
            i32::from(at.dst_x),
            i32::from(at.dst_y),
            i32::from(geom.width),
            i32::from(geom.height),
        ))
    }

    /// Send a client message to the window manager about `win`.
    fn send_to_manager(&mut self, win: Window, kind: &str, data: [u32; 5]) -> Result<()> {
        let atom = self.atom(kind)?;
        let event = ClientMessageEvent::new(32, win, atom, data);
        self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )?;
        Ok(())
    }

    /// Run `f` under a server grab, so the window manager acts on the finished arrangement
    /// only. The ungrab is flushed, not just queued: an X error aborting the sequence would
    /// leave an unsent ungrab and every other X client wedged until this process exits.
    /// Calls nest: the server is grabbed by the outermost and released when it returns, or
    /// unwinds, since one `UngrabServer` ends the grab however many `GrabServer` preceded it.
    pub(crate) fn grabbed<T>(&mut self, f: impl FnOnce(&mut X11) -> Result<T>) -> Result<T> {
        let outer = self.grab_depth == 0;
        if outer {
            self.conn.grab_server()?.check()?;
        }
        self.grab_depth += 1;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));
        self.grab_depth -= 1;
        if outer {
            if let Ok(cookie) = self.conn.ungrab_server() {
                let _ = cookie.check();
            }
            let _ = self.conn.flush();
        }
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    /// The names of `res`'s modes by id.
    fn mode_names(res: &randr::GetScreenResourcesReply) -> Vec<(u32, String)> {
        let mut pos = 0usize;
        res.modes
            .iter()
            .map(|m| {
                let end = (pos + m.name_len as usize).min(res.names.len());
                let name = String::from_utf8_lossy(&res.names[pos.min(end)..end]).into_owned();
                pos = end;
                (m.id, name)
            })
            .collect()
    }

    /// The screen's modes as the selection reads them.
    fn mode_pool(res: &randr::GetScreenResourcesReply, oi: &randr::GetOutputInfoReply) -> ModePool {
        ModePool {
            modes: res
                .modes
                .iter()
                .map(|m| modes::Mode {
                    id: m.id,
                    width: u32::from(m.width),
                    height: u32::from(m.height),
                    dot_clock: u64::from(m.dot_clock),
                    h_total: u32::from(m.htotal),
                    v_total: u32::from(m.vtotal),
                    flags: u32::from(m.mode_flags),
                })
                .collect(),
            names: Self::mode_names(res),
            on_output: oi.modes.clone(),
        }
    }

    fn output_info(&self, out: u32, ts: u32) -> Result<randr::GetOutputInfoReply> {
        Ok(self.conn.randr_get_output_info(out, ts)?.reply()?)
    }

    fn crtc_info(&self, crtc: u32, ts: u32) -> Result<randr::GetCrtcInfoReply> {
        Ok(self.conn.randr_get_crtc_info(crtc, ts)?.reply()?)
    }

    /// Locate the first connected RandR output; `DisplayError::NoOutput` where none is.
    pub fn connected_output_state(&self) -> Result<OutputState> {
        let res = self.conn.randr_get_screen_resources(self.root)?.reply()?;
        for &out_id in &res.outputs {
            let oi = self.output_info(out_id, res.config_timestamp)?;
            if oi.connection == randr::Connection::CONNECTED {
                let pool = Self::mode_pool(&res, &oi);
                return Ok(OutputState {
                    res,
                    out_id,
                    oi,
                    pool,
                });
            }
        }
        Err(DisplayError::NoOutput)
    }

    /// The first connected RandR output, or `None` where the server has none.
    ///
    /// Modes belong to an output, so the mode paths need one and fail without it. Logical
    /// monitors do not: a server whose driver reports no display device -- a GPU with no
    /// display engine -- still carries a framebuffer to define them over, and they are the
    /// only screens the toolkits will find there.
    pub fn first_connected_output(&self) -> Result<Option<u32>> {
        match self.connected_output_state() {
            Ok(state) => Ok(Some(state.out_id)),
            Err(DisplayError::NoOutput) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Learn the configured refresh once per process: from the root window where an earlier
    /// process on this server recorded it, else from the mode the display shows before
    /// anything has changed it, then recorded there.
    fn note_configured_refresh(&mut self) {
        if modes::configured_refresh().is_some() {
            return;
        }
        let mut read = || -> Result<()> {
            let atom = self.atom(CONFIGURED_REFRESH_PROP)?;
            let recorded = self.prop32(self.root, atom, AtomEnum::CARDINAL)?;
            if let Some(&mhz) = recorded.first()
                && mhz > 0
            {
                modes::note_configured_refresh(f64::from(mhz) / 1000.0);
                return Ok(());
            }
            let state = self.connected_output_state()?;
            if state.oi.crtc == 0 {
                return Ok(());
            }
            let mode = self
                .crtc_info(state.oi.crtc, state.res.config_timestamp)?
                .mode;
            let rate = state.pool.mode(mode).map(|m| m.refresh()).unwrap_or(0.0);
            if rate > 0.0 {
                modes::note_configured_refresh(rate);
                let value = ((rate * 1000.0).round() as u32).to_ne_bytes();
                self.conn
                    .change_property(
                        PropMode::REPLACE,
                        self.root,
                        atom,
                        AtomEnum::CARDINAL,
                        32,
                        1,
                        &value,
                    )?
                    .check()?;
            }
            Ok(())
        };
        if let Err(e) = read() {
            debug!(target: "display", "Configured refresh not read: {e}");
        }
    }

    /// Release the temporarily retained resources of earlier processes and restore the
    /// screen size if the reap reverted it.
    fn reap_retained_predecessors(&mut self) {
        let primary_before = self.primary_crtc_size().ok().flatten();
        let reap = || -> Result<((i32, i32), (i32, i32))> {
            let before = self.root_size()?;
            self.conn.kill_client(Kill::ALL_TEMPORARY)?.check()?;
            let after = self.root_size()?;
            Ok((before, after))
        };
        let (before, after) = match reap() {
            Ok(sizes) => sizes,
            Err(e) => {
                debug!(target: "display", "Retained X client reap skipped: {e}");
                return;
            }
        };
        if after == before {
            return;
        }
        let target = primary_before.unwrap_or(before);
        match self.resize_on_display(target.0, target.1, None, None) {
            Ok((w, h, _)) => info!(
                target: "display",
                "Restored the {}x{} screen mode a finished process had left retained (realized {w}x{h}).",
                target.0, target.1
            ),
            Err(e) => warn!(
                target: "display",
                "Screen reverted to {}x{} while reaping retained X clients and could not be restored: {e}",
                after.0, after.1
            ),
        }
    }

    /// Primary connected output's active CRTC size `(w, h)`, `None` when it drives no active mode.
    pub fn primary_crtc_size(&self) -> Result<Option<(i32, i32)>> {
        let state = match self.connected_output_state() {
            Ok(state) => state,
            Err(DisplayError::NoOutput) => return Ok(None),
            Err(e) => return Err(e),
        };
        if state.oi.crtc == 0 {
            return Ok(None);
        }
        let ci = self.crtc_info(state.oi.crtc, state.res.config_timestamp)?;
        if ci.mode == 0 || ci.width == 0 || ci.height == 0 {
            return Ok(None);
        }
        Ok(Some((i32::from(ci.width), i32::from(ci.height))))
    }

    /// Active CRTC rectangle `(x, y, w, h)` of `out_id`, if any.
    fn output_crtc_rect(&self, out_id: u32, ts: u32) -> Result<Option<Rect>> {
        let oi = self.output_info(out_id, ts)?;
        if oi.crtc == 0 {
            return Ok(None);
        }
        let ci = self.crtc_info(oi.crtc, ts)?;
        if ci.mode == 0 || ci.width == 0 || ci.height == 0 {
            return Ok(None);
        }
        Ok(Some((
            i32::from(ci.x),
            i32::from(ci.y),
            i32::from(ci.width),
            i32::from(ci.height),
        )))
    }

    /// Pick a usable CRTC for `oi`, preferring its already-assigned CRTC if not in `used`, else
    /// one not in `used`.
    fn pick_crtc_for_output(&self, oi: &randr::GetOutputInfoReply, used: &[u32]) -> u32 {
        if oi.crtc != 0 && !used.contains(&oi.crtc) {
            return oi.crtc;
        }
        oi.crtcs
            .iter()
            .copied()
            .find(|c| *c != 0 && !used.contains(c))
            .unwrap_or(0)
    }

    /// Stamp `_SELKIES_AGENT_SCREEN` (`CARDINAL[4]` `[x, y, w, h]`) on the root window and update
    /// the in-process [`crate::display::agent_screen_rect`] cache.
    pub fn stamp_agent_screen_prop(&mut self, rect: Rect) -> Result<()> {
        let atom = self.atom(AGENT_SCREEN_PROP)?;
        let to_cardinal = |v: i32| {
            u32::try_from(v).map_err(|_| {
                DisplayError::Invalid(format!("negative _SELKIES_AGENT_SCREEN coordinate {v}"))
            })
        };
        let words = [
            to_cardinal(rect.0)?,
            to_cardinal(rect.1)?,
            to_cardinal(rect.2)?,
            to_cardinal(rect.3)?,
        ];
        let mut bytes = [0u8; 16];
        for (i, word) in words.iter().enumerate() {
            bytes[i * 4..(i + 1) * 4].copy_from_slice(&word.to_ne_bytes());
        }
        self.conn
            .change_property(
                PropMode::REPLACE,
                self.root,
                atom,
                AtomEnum::CARDINAL,
                32,
                4,
                &bytes,
            )?
            .check()?;
        super::set_agent_screen_rect(Some(rect));
        Ok(())
    }

    /// Delete `_SELKIES_AGENT_SCREEN` from the root window and clear the in-process cache.
    pub fn delete_agent_screen_prop(&mut self) -> Result<()> {
        let atom = self.atom(AGENT_SCREEN_PROP)?;
        self.conn.delete_property(self.root, atom)?.check()?;
        super::set_agent_screen_rect(None);
        Ok(())
    }

    /// Current rectangle of `agent_out`, read from its active CRTC.
    fn current_agent_rect(&mut self, agent_out: u32, ts: u32) -> Result<Option<Rect>> {
        self.output_crtc_rect(agent_out, ts)
    }

    /// If the virtual core pointer lies outside every active user output (e.g. stranded in dead
    /// space or clamped onto `--agent-screen` after a page shrink), warp it back to the nearest
    /// point inside `user_rects`.
    fn confine_pointer_to_user_outputs(&self, user_rects: &[Rect]) -> Result<()> {
        let ptr = self.conn.query_pointer(self.root)?.reply()?;
        let (px, py) = (i32::from(ptr.root_x), i32::from(ptr.root_y));
        let inside = user_rects.iter().any(|&(rx, ry, rw, rh)| {
            rw > 0 && rh > 0 && px >= rx && px < rx + rw && py >= ry && py < ry + rh
        });
        if inside {
            return Ok(());
        }
        let target = user_rects
            .iter()
            .filter(|&&(_, _, rw, rh)| rw > 0 && rh > 0)
            .map(|&(rx, ry, rw, rh)| {
                let cx = px.clamp(rx, rx + rw - 1);
                let cy = py.clamp(ry, ry + rh - 1);
                let dx = i64::from(cx - px);
                let dy = i64::from(cy - py);
                (dx * dx + dy * dy, cx, cy)
            })
            .min_by_key(|&(d2, _, _)| d2);
        if let Some((_, cx, cy)) = target {
            self.conn
                .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, cx as i16, cy as i16)?
                .check()?;
            let _ = self.conn.flush();
        }
        Ok(())
    }

    /// Replace any active XFixes pointer barriers with barriers along the outer edges of
    /// `user_rects` when the agent screen is active (or clear them when inactive).
    ///
    /// Barriers are owned by a dedicated non-retained (`CloseDown::DESTROY_ALL`) connection so
    /// they never outlive the server process, and the pointer is warped back inside `user_rects`
    /// if a shrink left it outside.
    pub(super) fn update_pointer_barriers(
        &mut self,
        user_rects: &[Rect],
        agent_active: bool,
    ) -> Result<()> {
        if let Some(bconn) = self.barrier_conn.as_ref() {
            for barrier in self.pointer_barriers.drain(..) {
                let _ = bconn.xfixes_delete_pointer_barrier(barrier);
            }
            let _ = bconn.flush();
        } else {
            self.pointer_barriers.clear();
        }
        if !agent_active || user_rects.is_empty() {
            self.barrier_conn = None;
            return Ok(());
        }
        self.confine_pointer_to_user_outputs(user_rects)?;
        if self.xfixes_barriers_ready == Some(false) {
            return Ok(());
        }
        if self.barrier_conn.is_none() {
            let (bconn, _) = Self::connect_raw(BLOCKING_TIMEOUT)?;
            let _ = bconn
                .xfixes_query_version(5, 0)
                .ok()
                .and_then(|c| c.reply().ok());
            self.barrier_conn = Some(bconn);
        }
        let root = self.root;
        for (x1, y1, x2, y2, dir) in super::geometry::outer_edge_barriers(user_rects) {
            let Some(bconn) = self.barrier_conn.as_ref() else {
                break;
            };
            let id = match bconn.generate_id() {
                Ok(id) => id,
                Err(e) => {
                    self.barrier_conn = None;
                    self.pointer_barriers.clear();
                    return Err(DisplayError::Connection(e.to_string()));
                }
            };
            let check_res = match bconn.xfixes_create_pointer_barrier(
                id,
                root,
                x1.clamp(0, i32::from(u16::MAX)) as u16,
                y1.clamp(0, i32::from(u16::MAX)) as u16,
                x2.clamp(0, i32::from(u16::MAX)) as u16,
                y2.clamp(0, i32::from(u16::MAX)) as u16,
                u32::from(dir).into(),
                &[],
            ) {
                Ok(cookie) => Ok(cookie.check()),
                Err(e) => Err(e),
            };
            let reply_res = match check_res {
                Ok(r) => r,
                Err(x11rb::errors::ConnectionError::UnsupportedExtension) => {
                    if self.xfixes_barriers_ready.is_none() {
                        self.xfixes_barriers_ready = Some(false);
                    }
                    warn!(target: "display", "XFixes extension is unavailable; skipping pointer barriers");
                    break;
                }
                Err(e) => {
                    let err: DisplayError = e.into();
                    self.barrier_conn = None;
                    self.pointer_barriers.clear();
                    return Err(err);
                }
            };
            match reply_res {
                Ok(()) => {
                    self.xfixes_barriers_ready = Some(true);
                    self.pointer_barriers.push(id);
                }
                Err(e) => {
                    if self.xfixes_barriers_ready.is_none() {
                        self.xfixes_barriers_ready = Some(false);
                    }
                    warn!(target: "display", "Could not create pointer barrier: {e}");
                    break;
                }
            }
        }
        if let Some(bconn) = self.barrier_conn.as_ref() {
            let _ = bconn.flush();
        }
        Ok(())
    }

    /// Collect the live user display rectangles on this X server for pointer-barrier updates.
    pub(super) fn live_user_rects_for_barriers(
        &mut self,
        fallback: Option<(i32, i32)>,
    ) -> Vec<Rect> {
        if let Ok(rects) = super::monitors::selkies_monitor_rects(self)
            && !rects.is_empty()
        {
            return rects;
        }
        let mut rects = Vec::new();
        if let Ok(state) = self.connected_output_state() {
            let ts = state.res.config_timestamp;
            if let Ok(Some(prect)) = self.output_crtc_rect(state.out_id, ts) {
                rects.push(prect);
            } else if let Some((pw, ph)) = fallback.or_else(|| self.root_size().ok()) {
                rects.push((0, 0, pw, ph));
            }
            let tracked = output_of().clone();
            if !tracked.is_empty()
                && let Ok(extra) = self.output_rects(ts, &tracked)
            {
                rects.extend(extra.values().copied());
            }
        } else if let Some((pw, ph)) = fallback.or_else(|| self.root_size().ok()) {
            rects.push((0, 0, pw, ph));
        }
        rects
    }

    /// Best-effort renewal (or clearing) of XFixes pointer barriers from live `_SELKIES_AGENT_SCREEN`
    /// state so post-apply error paths and `xrandr` fallbacks never leave barriers stale or absent.
    ///
    /// Skips while `self.conn` holds an X server grab (`grab_depth > 0`): `update_pointer_barriers`
    /// talks to the server over the separate `barrier_conn` client, which would deadlock until the
    /// outer `grabbed` block unwinds (and the outer caller refreshes on `Err` after ungrabbing).
    pub(super) fn refresh_pointer_barriers(&mut self, user_rects: &[Rect]) {
        if self.grab_depth > 0 {
            return;
        }
        let active = self.read_agent_screen_prop().ok().flatten().is_some();
        let _ = self.update_pointer_barriers(user_rects, active);
    }

    /// Plug `target.out_id` if requested, pick an unused CRTC, create/find an exact mode for
    /// `target.rect`, and set the CRTC to `(target.rect.0, target.rect.1)`.
    fn realize_output_at(&mut self, pool: &mut ModePool, target: &OutputTarget<'_>) -> Result<u32> {
        let oi = self.output_info(target.out_id, target.ts)?;
        if target.plug_if_needed && oi.connection != randr::Connection::CONNECTED {
            self.plug(target.out_id, true)?;
        }
        let crtc = self.pick_crtc_for_output(&oi, target.used_crtcs);
        if crtc == 0 {
            return Err(DisplayError::Refused(format!(
                "output {} has no usable CRTC",
                String::from_utf8_lossy(&oi.name)
            )));
        }
        let mode_id = self.exact_mode(
            pool,
            target.out_id,
            target.ts,
            target.rect.2 as u32,
            target.rect.3 as u32,
            target_refresh(target.refresh),
        )?;
        self.set_crtc(
            crtc,
            target.ts,
            target.rect.0,
            target.rect.1,
            mode_id,
            &[target.out_id],
        )?;
        Ok(crtc)
    }

    /// Turn off `out_id`'s CRTC (if any) and unplug it (if connected).
    fn unplug_output(&mut self, out_id: u32, ts: u32) -> Result<()> {
        let oi = self.output_info(out_id, ts)?;
        if oi.crtc != 0 {
            self.set_crtc(oi.crtc, ts, 0, 0, 0, &[])?;
        }
        if oi.connection == randr::Connection::CONNECTED {
            self.plug(out_id, false)?;
        }
        Ok(())
    }

    /// Plan the reserved agent output and its rectangle for `(user_w, user_h)`, returning `None`
    /// (with a warning if configured) when no output is available or it does not fit.
    fn plan_agent_screen(
        &mut self,
        all_pluggable: &[(u32, String)],
        user_w: i32,
        user_h: i32,
    ) -> Result<Option<AgentPlan>> {
        let Some((aw, ah)) = self.effective_agent_screen_dims()? else {
            return Ok(None);
        };
        let Some(agent_out) = select_agent_output(all_pluggable) else {
            warn!(
                target: "display",
                "Cannot realize --agent-screen={aw}x{ah}: X server offers no pluggable RandR outputs."
            );
            return Ok(None);
        };
        let Some((agent_rect, (aroot_w, aroot_h))) =
            compute_agent_screen_placement(user_w, user_h, aw, ah)
        else {
            warn!(
                target: "display",
                "Dropping --agent-screen={aw}x{ah}: does not fit past {user_w}x{user_h}."
            );
            return Ok(None);
        };
        Ok(Some(AgentPlan {
            output: agent_out,
            rect: agent_rect,
            root: (user_w.max(aroot_w), user_h.max(aroot_h)),
        }))
    }

    /// Shift any windows on the agent screen when its rectangle changes from `old_rect` to
    /// `new_rect`.
    fn follow_agent_window_moves(
        &mut self,
        windows: &[WindowRect],
        old_rect: Option<Rect>,
        new_rect: Rect,
    ) {
        if let Some(old_rect) = old_rect
            && old_rect != new_rect
            && !windows.is_empty()
        {
            let before = [(AGENT_DISPLAY_ID.to_string(), old_rect)]
                .into_iter()
                .collect();
            let after = [(AGENT_DISPLAY_ID.to_string(), new_rect)]
                .into_iter()
                .collect();
            let _ = self.follow_display_moves(windows, &before, &after);
        }
    }

    /// Read `_SELKIES_AGENT_SCREEN` (`[x, y, w, h]`) from the root window, held strictly within the
    /// current root screen bounds.
    pub fn read_agent_screen_prop(&mut self) -> Result<Option<Rect>> {
        let atom = self.atom(AGENT_SCREEN_PROP)?;
        let vals = self.prop32(self.root, atom, AtomEnum::CARDINAL)?;
        let (root_w, root_h) = self.root_size()?;
        Ok(validate_agent_screen_prop(&vals, root_w, root_h))
    }

    /// Live root size and `_SELKIES_AGENT_SCREEN` rectangle read directly from the X server,
    /// failing closed if `_SELKIES_AGENT_SCREEN` is present yet invalid for the current root.
    pub fn screenshot_bounds(&mut self) -> Result<X11ScreenshotBounds> {
        let root = self.root_size()?;
        let atom = self.atom(AGENT_SCREEN_PROP)?;
        let vals = self.prop32(self.root, atom, AtomEnum::CARDINAL)?;
        if vals.is_empty() {
            return Ok(X11ScreenshotBounds {
                root,
                agent_rect: None,
            });
        }
        let Some(rect) = validate_agent_screen_prop(&vals, root.0, root.1) else {
            return Err(DisplayError::Refused(format!(
                "invalid _SELKIES_AGENT_SCREEN property {vals:?} for root {root:?}"
            )));
        };
        Ok(X11ScreenshotBounds {
            root,
            agent_rect: Some(rect),
        })
    }

    /// Effective `(aw, ah)` of the reserved agent screen: configured `settings().agent_screen()`
    /// first, or when running outside the server's startup authority (such as `selkies resize`
    /// invoked against a running session) the dimensions already stamped in `_SELKIES_AGENT_SCREEN`.
    fn effective_agent_screen_dims(&mut self) -> Result<Option<(i32, i32)>> {
        if let Some(s) = crate::settings::try_settings() {
            if let Some(dims) = parse_agent_screen_dims(s.agent_screen()) {
                return Ok(Some(dims));
            }
            if is_server_agent_screen_authoritative() || s.was_provided("agent_screen") {
                return Ok(None);
            }
        }
        Ok(self
            .read_agent_screen_prop()?
            .and_then(|(_, _, w, h)| parse_agent_screen_dims(&format!("{w}x{h}"))))
    }

    /// Realize (when `dims` is `Some((aw, ah))`) or tear down (when `None`) the dedicated
    /// headless agent output on X11, updating `_SELKIES_AGENT_SCREEN`, the in-process rect cache,
    /// and carrying any parked windows along if the output shifted.
    pub fn configure_agent_screen(&mut self, dims: Option<(i32, i32)>) -> Result<Option<Rect>> {
        let mut state = match self.connected_output_state() {
            Ok(state) => state,
            Err(DisplayError::NoOutput) => {
                let _ = self.delete_agent_screen_prop();
                let _ = self.update_pointer_barriers(&[], false);
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let primary_out = state.out_id;
        let ts = state.res.config_timestamp;
        let all_pluggable = self.all_pluggable_outputs(&state.res, primary_out)?;
        let Some((aw, ah)) = dims else {
            let had_prop = self.read_agent_screen_prop()?.is_some();
            let _ = self.delete_agent_screen_prop();
            let _ = self.update_pointer_barriers(&[], false);
            if !had_prop {
                return Ok(None);
            }
            if let Some(agent_out) = select_agent_output(&all_pluggable)
                && !output_of().values().any(|&o| o == agent_out)
            {
                let shrink_to = if output_of().is_empty() {
                    self.output_crtc_rect(primary_out, ts)?
                        .filter(|&(x, y, _, _)| (x, y) == (0, 0))
                        .map(|(_, _, w, h)| (((w as u32).div_ceil(8) * 8) as i32, h))
                } else {
                    None
                };
                self.grabbed(|x| {
                    x.unplug_output(agent_out, ts)?;
                    if let Some((sw, sh)) = shrink_to {
                        x.size_screen_if_changed(sw, sh)?;
                    }
                    Ok(())
                })?;
                self.sync()?;
            }
            return Ok(None);
        };
        let Some(agent_out) = select_agent_output(&all_pluggable) else {
            warn!(
                target: "display",
                "Cannot realize --agent-screen={aw}x{ah}: X server offers no pluggable RandR outputs."
            );
            let _ = self.delete_agent_screen_prop();
            let _ = self.update_pointer_barriers(&[], false);
            return Ok(None);
        };
        output_of().retain(|_, &mut o| o != agent_out);
        let mut tracked = output_of().clone();
        tracked.insert(PRIMARY_DISPLAY.into(), primary_out);
        let user_rects = self.output_rects(ts, &tracked)?;
        let user_rect_list: Vec<Rect> = if user_rects.is_empty() {
            let (rw, rh) = self.root_size()?;
            vec![(0, 0, rw, rh)]
        } else {
            user_rects.values().copied().collect()
        };
        let (user_w, user_h) = user_rect_list
            .iter()
            .fold((0, 0), |(mw, mh), &(x, y, w, h)| {
                (mw.max(x + w), mh.max(y + h))
            });
        let Some((agent_rect, (aroot_w, aroot_h))) =
            compute_agent_screen_placement(user_w, user_h, aw, ah)
        else {
            warn!(
                target: "display",
                "Dropping --agent-screen={aw}x{ah}: does not fit past {user_w}x{user_h}."
            );
            let had_prop = self.read_agent_screen_prop()?.is_some();
            let _ = self.delete_agent_screen_prop();
            let _ = self.update_pointer_barriers(&[], false);
            if had_prop {
                self.grabbed(|x| x.unplug_output(agent_out, ts))?;
                self.sync()?;
            }
            return Ok(None);
        };
        let (target_root_w, target_root_h) = (user_w.max(aroot_w), user_h.max(aroot_h));
        let old_agent_rect = self.current_agent_rect(agent_out, ts)?;
        let windows = self.client_windows().unwrap_or_default();
        let used_crtcs: Vec<u32> = tracked
            .values()
            .filter_map(|&o| self.output_info(o, ts).ok().map(|oi| oi.crtc))
            .filter(|&c| c != 0)
            .collect();
        let root = self.root;
        let clear_monitors = output_of().is_empty();
        if let Err(e) = self.grabbed(|x| {
            if clear_monitors {
                super::monitors::drop_selkies_monitors(x)?;
            }
            let (cur_w, cur_h) = x.root_size()?;
            x.size_screen_if_changed(cur_w.max(target_root_w), cur_h.max(target_root_h))?;
            x.realize_output_at(
                &mut state.pool,
                &OutputTarget {
                    out_id: agent_out,
                    ts,
                    rect: agent_rect,
                    refresh: None,
                    used_crtcs: &used_crtcs,
                    plug_if_needed: true,
                },
            )?;
            x.size_screen_if_changed(target_root_w, target_root_h)?;
            x.conn
                .randr_set_output_primary(root, primary_out)?
                .check()?;
            x.stamp_agent_screen_prop(agent_rect)?;
            Ok(())
        }) {
            self.refresh_pointer_barriers(&user_rect_list);
            return Err(e);
        }
        if let Err(e) = self.sync() {
            self.refresh_pointer_barriers(&user_rect_list);
            return Err(e);
        }
        let got = match self.output_crtc_rect(agent_out, ts) {
            Ok(got) => got,
            Err(e) => {
                self.refresh_pointer_barriers(&user_rect_list);
                return Err(e);
            }
        };
        if got != Some(agent_rect) {
            self.refresh_pointer_barriers(&user_rect_list);
            return Err(DisplayError::Refused(format!(
                "agent screen realized as {got:?}, wanted {agent_rect:?}"
            )));
        }
        self.update_pointer_barriers(&user_rect_list, true)?;
        self.follow_agent_window_moves(&windows, old_agent_rect, agent_rect);
        Ok(Some(agent_rect))
    }

    /// Blocking RandR query: the root's size, the first connected output's `WxH` mode names
    /// sorted, its name, and the size its CRTC shows; a server with no connected output (a GPU
    /// without a display engine, a driver told to use none) answers the root alone.
    pub fn query_randr(&self) -> Result<RandrQuery> {
        let current = self.root_size()?;
        let state = match self.connected_output_state() {
            Ok(state) => state,
            Err(DisplayError::NoOutput) => {
                return Ok(RandrQuery {
                    current,
                    resolutions: Vec::new(),
                    output_name: None,
                    shown: None,
                });
            }
            Err(e) => return Err(e),
        };
        let is_wh = |name: &str| {
            name.split_once('x').is_some_and(|(w, h)| {
                !w.is_empty()
                    && !h.is_empty()
                    && w.bytes().all(|b| b.is_ascii_digit())
                    && h.bytes().all(|b| b.is_ascii_digit())
            })
        };
        let mut resolutions: Vec<String> = state
            .oi
            .modes
            .iter()
            .map(|id| state.pool.name_of(*id).to_string())
            .filter(|n| is_wh(n))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        resolutions.sort();
        let shown = if state.oi.crtc == 0 {
            None
        } else {
            self.crtc_info(state.oi.crtc, state.res.config_timestamp)
                .ok()
                .map(|ci| (i32::from(ci.width), i32::from(ci.height)))
        };
        Ok(RandrQuery {
            current,
            resolutions,
            output_name: Some(String::from_utf8_lossy(&state.oi.name).into_owned()),
            shown,
        })
    }

    /// Keep every connected output at the refresh `target_refresh` makes of `refresh`,
    /// each keeping its geometry and position and taking a mode of the same size at the
    /// new refresh, so the screen, the monitors, and every capture stay as they are.
    ///
    /// Returns the refresh of each mode set; empty where every output's mode already runs
    /// at the target or carries no timings to change.
    ///
    /// The modes are made under the grab that sets them, for the reason [`X11::prepare_mode_set`]
    /// gives.
    pub fn refresh_output_mode(&mut self, refresh: Option<f64>) -> Result<Vec<f64>> {
        let rates = self.grabbed(|x| x.refresh_output_mode_grabbed(refresh))?;
        self.sync()?;
        Ok(rates)
    }

    fn refresh_output_mode_grabbed(&mut self, refresh: Option<f64>) -> Result<Vec<f64>> {
        let mut state = self.connected_output_state()?;
        let target = target_refresh(refresh);
        let ts = state.res.config_timestamp;
        let mut rates = Vec::new();
        for &out_id in &state.res.outputs.clone() {
            let oi = self.output_info(out_id, ts)?;
            if oi.connection != randr::Connection::CONNECTED || oi.crtc == 0 {
                continue;
            }
            let ci = self.crtc_info(oi.crtc, ts)?;
            let Some(mode) = state.pool.mode(ci.mode).copied() else {
                continue;
            };
            let rate = mode.refresh();
            if rate == 0.0 || (rate - target).abs() <= target * modes::REFRESH_SLACK {
                continue;
            }
            let prefix = if state.pool.name_of(mode.id).starts_with("selkies-") {
                "selkies-"
            } else {
                ""
            };
            state.pool.on_output.clone_from(&oi.modes);
            let (mode_id, rate) = mode_at(
                self,
                &mut state.pool,
                out_id,
                mode.width,
                mode.height,
                target,
                &format!("{prefix}{}x{}", mode.width, mode.height),
            )?;
            let status = self
                .conn
                .randr_set_crtc_config(
                    oi.crtc,
                    x11rb::CURRENT_TIME,
                    ts,
                    ci.x,
                    ci.y,
                    mode_id,
                    ci.rotation,
                    &ci.outputs,
                )?
                .reply()?
                .status;
            if status != SetConfig::SUCCESS {
                return Err(DisplayError::Refused(format!(
                    "SetCrtcConfig returned status {status:?}"
                )));
            }
            rates.push(rate);
        }
        Ok(rates)
    }

    /// The RandR mode-create/activate/screen-size sequence.
    ///
    /// The screen takes the width rounded up to the 8-pixel CVT cell, which is what the
    /// modes created for it carry; they are named for that geometry because a name that
    /// disagrees with the pixel size breaks later xrandr calls that derive framebuffer
    /// dimensions from it. The mode is chosen or made at the refresh `target_refresh` makes
    /// of `refresh`, the stream's frame rate (`mode_at`). `output_size`, the one display of
    /// a logical-monitor layout, has the output show exactly that rectangle from the origin
    /// instead of the whole screen: Qt takes a monitor's geometry from its CRTC and
    /// announces a change only where the two agree, so a monitor narrower than its CRTC
    /// leaves a Qt desktop at the size it had. The physical size follows the DPI the last
    /// `set_dpi` stamped (96 when never retargeted): xdpyinfo and the toolkit paths reading
    /// RandR's physical size would otherwise un-scale after every resize. The screen may not
    /// shrink under an active CRTC, so a CRTC that would poke out of the new screen is
    /// disabled first, as xrandr does.
    ///
    /// Returns the screen's size and the refresh of the mode set.
    pub fn resize_on_display(
        &mut self,
        w_req: i32,
        h_req: i32,
        refresh: Option<f64>,
        output_size: Option<(i32, i32)>,
    ) -> Result<(i32, i32, f64)> {
        let windows = self.client_windows().unwrap_or_default();
        let set = match self.grabbed(|x| {
            let set = x.prepare_mode_set(w_req, h_req, refresh, output_size)?;
            x.apply_mode_set(&set)?;
            Ok(set)
        }) {
            Ok(set) => set,
            Err(e) => {
                let rects = self.live_user_rects_for_barriers(output_size);
                self.refresh_pointer_barriers(&rects);
                return Err(e);
            }
        };
        let realized = match self.mode_set_realized(&set) {
            Ok(realized) => realized,
            Err(e) => {
                let rects = self.live_user_rects_for_barriers(output_size);
                self.refresh_pointer_barriers(&rects);
                return Err(e);
            }
        };
        let mut user_rects = vec![(0, 0, realized.0, realized.1)];
        let tracked = output_of().clone();
        if !tracked.is_empty()
            && let Ok(rects) = self.output_rects(set.timestamp, &tracked)
        {
            user_rects.extend(rects.values().copied());
        }
        self.update_pointer_barriers(&user_rects, set.agent.is_some())?;
        if let Some(agent) = &set.agent {
            self.follow_agent_window_moves(&windows, agent.old_rect, agent.rect);
        }
        Ok(realized)
    }

    /// The mode made and attached, and the CRTC it goes on read, for [`X11::apply_mode_set`]
    /// to set under the same grab.
    ///
    /// Attaching a mode moves the server's configuration timestamp past the time of the last
    /// set, and a client that reads the screen resources before the set takes that for an
    /// output plugged in: Mutter's X11 backend then applies its stored configuration over this
    /// one. Under one grab, no read falls between the two.
    pub fn prepare_mode_set(
        &mut self,
        w_req: i32,
        h_req: i32,
        refresh: Option<f64>,
        output_size: Option<(i32, i32)>,
    ) -> Result<ModeSet> {
        if w_req <= 0 || h_req <= 0 {
            return Err(DisplayError::Invalid(format!(
                "invalid resolution '{w_req}x{h_req}'"
            )));
        }
        let mut state = self.connected_output_state()?;
        let (screen_w, screen_h) = ((w_req as u32).div_ceil(8) * 8, h_req as u32);
        let target = target_refresh(refresh);
        let (mut out_w, mut out_h) = output_size
            .map(|(w, h)| (w.max(0) as u32, h.max(0) as u32))
            .unwrap_or((screen_w, screen_h));
        if out_w > screen_w || out_h > screen_h {
            (out_w, out_h) = (screen_w, screen_h);
        }
        let (mode_id, rate) = if (out_w, out_h) == (screen_w, screen_h) {
            mode_at(
                self,
                &mut state.pool,
                state.out_id,
                screen_w,
                screen_h,
                target,
                &format!("{screen_w}x{screen_h}"),
            )?
        } else {
            mode_at(
                self,
                &mut state.pool,
                state.out_id,
                out_w,
                out_h,
                target,
                &format!("selkies-{out_w}x{out_h}"),
            )?
        };
        let crtc = if state.oi.crtc != 0 {
            state.oi.crtc
        } else {
            state.oi.crtcs.first().copied().unwrap_or(0)
        };
        if crtc == 0 {
            return Err(DisplayError::Refused("output has no usable CRTC".into()));
        }
        let ts = state.res.config_timestamp;
        let ci = self.crtc_info(crtc, ts)?;
        let outputs = if ci.outputs.is_empty() {
            vec![state.out_id]
        } else {
            ci.outputs.clone()
        };
        let rotation = if u16::from(ci.rotation) == 0 {
            randr::Rotation::ROTATE0
        } else {
            ci.rotation
        };
        let at = if output_size.is_none() {
            (ci.x, ci.y)
        } else {
            (0, 0)
        };
        let mut target_root = (screen_w, screen_h);
        let mut agent = None;
        let all_pluggable = self.all_pluggable_outputs(&state.res, state.out_id)?;
        let tracked_outputs = output_of().clone();
        let available_pluggable: Vec<(u32, String)> = all_pluggable
            .iter()
            .filter(|(out_id, _)| !tracked_outputs.values().any(|o| o == out_id))
            .cloned()
            .collect();
        let mut user_w = screen_w as i32;
        let mut user_h = screen_h as i32;
        let mut used_crtcs = vec![crtc];
        if !tracked_outputs.is_empty() {
            for &out_id in tracked_outputs.values() {
                if let Ok(oi) = self.output_info(out_id, ts)
                    && oi.crtc != 0
                    && !used_crtcs.contains(&oi.crtc)
                {
                    used_crtcs.push(oi.crtc);
                }
            }
            for (rx, ry, rw, rh) in self.output_rects(ts, &tracked_outputs)?.values().copied() {
                user_w = user_w.max(rx + rw);
                user_h = user_h.max(ry + rh);
            }
        }
        if let Some(plan) = self.plan_agent_screen(&available_pluggable, user_w, user_h)? {
            let old_rect = self.current_agent_rect(plan.output, ts)?;
            let aoi = self.output_info(plan.output, ts)?;
            let agent_crtc = self.pick_crtc_for_output(&aoi, &used_crtcs);
            if agent_crtc == 0 {
                warn!(target: "display", "Dropping --agent-screen: agent output has no usable CRTC.");
            } else {
                let agent_mode_id = self.exact_mode(
                    &mut state.pool,
                    plan.output,
                    ts,
                    plan.rect.2 as u32,
                    plan.rect.3 as u32,
                    target,
                )?;
                target_root = (
                    screen_w.max(plan.root.0 as u32),
                    screen_h.max(plan.root.1 as u32),
                );
                agent = Some(AgentModeSet {
                    output: plan.output,
                    crtc: agent_crtc,
                    mode_id: agent_mode_id,
                    rect: plan.rect,
                    old_rect,
                });
            }
        }
        Ok(ModeSet {
            output: state.out_id,
            request: (w_req, h_req),
            screen: (screen_w, screen_h),
            target_root,
            root: self.root_size()?,
            crtc,
            timestamp: ts,
            current: ci,
            at,
            mode_id,
            rotation,
            outputs,
            rate,
            agent,
        })
    }

    /// Delete `_SELKIES_AGENT_SCREEN` and unplug any untracked agent output when a mode set
    /// leaves no active agent screen.
    fn cleanup_stale_agent_output(&mut self) -> Result<()> {
        if self.read_agent_screen_prop()?.is_none() {
            return Ok(());
        }
        let _ = self.delete_agent_screen_prop();
        if let Ok(st) = self.connected_output_state()
            && let Ok(all) = self.all_pluggable_outputs(&st.res, st.out_id)
        {
            let tracked = output_of();
            let available: Vec<(u32, String)> = all
                .into_iter()
                .filter(|(out_id, _)| !tracked.values().any(|o| o == out_id))
                .collect();
            if let Some(agent_out) = select_agent_output(&available) {
                let _ = self.unplug_output(agent_out, st.res.config_timestamp);
            }
        }
        Ok(())
    }

    /// The requests that set a prepared mode, for the caller to make under its grab.
    pub fn apply_mode_set(&mut self, set: &ModeSet) -> Result<()> {
        if let Some(agent) = &set.agent {
            let (target_w, target_h) = (set.target_root.0 as i32, set.target_root.1 as i32);
            self.size_screen_if_changed(set.root.0.max(target_w), set.root.1.max(target_h))?;
            let status = self
                .conn
                .randr_set_crtc_config(
                    set.crtc,
                    x11rb::CURRENT_TIME,
                    set.timestamp,
                    set.at.0,
                    set.at.1,
                    set.mode_id,
                    set.rotation,
                    &set.outputs,
                )?
                .reply()?
                .status;
            if status != SetConfig::SUCCESS {
                return Err(DisplayError::Refused(format!(
                    "SetCrtcConfig returned status {status:?}"
                )));
            }
            let aoi = self.output_info(agent.output, set.timestamp)?;
            if aoi.connection != randr::Connection::CONNECTED {
                self.plug(agent.output, true)?;
            }
            self.set_crtc(
                agent.crtc,
                set.timestamp,
                agent.rect.0,
                agent.rect.1,
                agent.mode_id,
                &[agent.output],
            )?;
            self.size_screen_if_changed(target_w, target_h)?;
            self.stamp_agent_screen_prop(agent.rect)?;
            return Ok(());
        }
        if set.agent.is_none() {
            self.cleanup_stale_agent_output()?;
        }
        let (screen_w, screen_h) = set.screen;
        let ci = &set.current;
        let crtc_fits = i32::from(ci.x) + i32::from(ci.width) <= screen_w as i32
            && i32::from(ci.y) + i32::from(ci.height) <= screen_h as i32;
        if ci.mode != 0 && !crtc_fits {
            let status = self
                .conn
                .randr_set_crtc_config(
                    set.crtc,
                    x11rb::CURRENT_TIME,
                    set.timestamp,
                    ci.x,
                    ci.y,
                    0,
                    set.rotation,
                    &[],
                )?
                .reply()?
                .status;
            if status != SetConfig::SUCCESS {
                return Err(DisplayError::Refused(format!(
                    "CRTC disable returned status {status:?}"
                )));
            }
        }
        if (set.root.0 as u32, set.root.1 as u32) != (screen_w, screen_h) {
            let (mm_w, mm_h) = (millimeters(screen_w as i32), millimeters(screen_h as i32));
            self.conn
                .randr_set_screen_size(self.root, screen_w as u16, screen_h as u16, mm_w, mm_h)?
                .check()?;
        }
        let status = self
            .conn
            .randr_set_crtc_config(
                set.crtc,
                x11rb::CURRENT_TIME,
                set.timestamp,
                set.at.0,
                set.at.1,
                set.mode_id,
                set.rotation,
                &set.outputs,
            )?
            .reply()?
            .status;
        if status != SetConfig::SUCCESS {
            return Err(DisplayError::Refused(format!(
                "SetCrtcConfig returned status {status:?}"
            )));
        }
        Ok(())
    }

    /// The screen's size and the refresh of an applied mode set, once the server has it;
    /// `Refused` where the root did not take the size.
    pub fn mode_set_realized(&mut self, set: &ModeSet) -> Result<(i32, i32, f64)> {
        self.sync()?;
        let (got_w, got_h) = self.root_size()?;
        let (want_root_w, want_root_h) = set.target_root;
        if (got_w as u32, got_h as u32) != (want_root_w, want_root_h) {
            let (w_req, h_req) = set.request;
            return Err(DisplayError::Refused(format!(
                "screen is {got_w}x{got_h} after applying '{w_req}x{h_req}' (expected {want_root_w}x{want_root_h})"
            )));
        }
        if let Some(agent) = &set.agent {
            let got = self.output_crtc_rect(agent.output, set.timestamp)?;
            if got != Some(agent.rect) {
                return Err(DisplayError::Refused(format!(
                    "agent screen realized as {got:?}, expected {:?}",
                    agent.rect
                )));
            }
        }
        if set.agent.is_none() {
            self.cleanup_stale_agent_output()?;
        }
        let (screen_w, screen_h) = set.screen;
        Ok((screen_w as i32, screen_h as i32, set.rate))
    }

    /// `RRSetScreenSize` to exactly `w` by `h`, with no CRTC change: what sizes the root of
    /// a server with no connected output, where there is no mode to set and the server
    /// sizes the framebuffer freely in both directions. Returns the root's size afterwards.
    pub fn set_screen_size(&mut self, w: i32, h: i32) -> Result<(i32, i32)> {
        self.conn
            .randr_set_screen_size(
                self.root,
                w as u16,
                h as u16,
                millimeters(w),
                millimeters(h),
            )?
            .check()?;
        self.sync()?;
        self.root_size()
    }

    /// Grow-only screen resize (never shrinks; no CRTC change).
    pub fn grow_screen(&mut self, w: i32, h: i32) -> Result<()> {
        let (cur_w, cur_h) = self.root_size()?;
        if cur_w >= w && cur_h >= h {
            return Ok(());
        }
        self.conn
            .randr_set_screen_size(
                self.root,
                w as u16,
                h as u16,
                millimeters(w),
                millimeters(h),
            )?
            .check()?;
        self.sync()?;
        let (got_w, got_h) = self.root_size()?;
        if got_w < w || got_h < h {
            // A short root is the server's answer, not a broken connection: `Refused`
            // keeps the connection cached.
            return Err(DisplayError::Refused(format!(
                "screen is {got_w}x{got_h} after grow to {w}x{h}"
            )));
        }
        Ok(())
    }

    /// Resize the root pane's reported physical size to match `dpi`, keeping the DPI the X
    /// server itself reports (xdpyinfo/RandR consumers) in step with the DPI the desktops
    /// were told to render at. Idempotent: a matching mm size posts no `RRSetScreenSize` at
    /// all, so the idleness of repeated SETTINGS payloads stays ConfigureNotify-free.
    pub fn stamp_root_dpi(&mut self, dpi: i32) -> Result<()> {
        let (w, h) = self.root_size()?;
        let mm_w = ((f64::from(w) * 25.4 / f64::from(dpi)).round() as u32).max(1);
        let mm_h = ((f64::from(h) * 25.4 / f64::from(dpi)).round() as u32).max(1);
        let info = self.conn.randr_get_screen_info(self.root)?.raw_reply()?;
        if current_screen_mm(info.as_ref()) == Some((mm_w, mm_h)) {
            set_applied_dpi(dpi);
            return Ok(());
        }
        self.conn
            .randr_set_screen_size(self.root, w as u16, h as u16, mm_w, mm_h)?
            .check()?;
        self.sync()?;
        set_applied_dpi(dpi);
        Ok(())
    }

    /// The `RESOURCE_MANAGER` property of the root: the server's resource database.
    pub fn resource_manager_text(&self) -> Result<Option<String>> {
        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                u32::MAX,
            )?
            .reply()?;
        if reply.value.is_empty() {
            return Ok(None);
        }
        Ok(Some(reply.value.iter().map(|&b| b as char).collect()))
    }

    /// Every output other than `primary_out` carrying the `Connected` property, with its name.
    fn all_pluggable_outputs(
        &mut self,
        res: &randr::GetScreenResourcesReply,
        primary_out: u32,
    ) -> Result<Vec<(u32, String)>> {
        let connected = self.atom(CONNECTED_PROP)?;
        let mut all = Vec::new();
        for &out_id in &res.outputs {
            if out_id == primary_out {
                continue;
            }
            if self
                .conn
                .randr_list_output_properties(out_id)?
                .reply()?
                .atoms
                .contains(&connected)
            {
                let oi = self.output_info(out_id, res.config_timestamp)?;
                all.push((out_id, String::from_utf8_lossy(&oi.name).into_owned()));
            }
        }
        Ok(all)
    }

    /// The user-available outputs other than `primary_out` carrying the `Connected` property,
    /// excluding the reserved `--agent-screen` output whenever the agent screen is active.
    fn pluggable_outputs(
        &mut self,
        res: &randr::GetScreenResourcesReply,
        primary_out: u32,
    ) -> Result<Vec<u32>> {
        let all = self.all_pluggable_outputs(res, primary_out)?;
        let reserved = if self.effective_agent_screen_dims()?.is_some() {
            select_agent_output(&all)
        } else {
            None
        };
        Ok(all
            .into_iter()
            .filter_map(|(out_id, _)| (Some(out_id) != reserved).then_some(out_id))
            .collect())
    }

    /// Whether this X server lets a display be added as an output of its own; false on a
    /// server without a connected output.
    pub fn has_pluggable_outputs(&mut self) -> Result<bool> {
        match self.connected_output_state() {
            Ok(state) => Ok(!self.pluggable_outputs(&state.res, state.out_id)?.is_empty()),
            Err(DisplayError::NoOutput) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Resolve or create a mode of exactly `w` by `h` at `refresh` on `out_id`.
    ///
    /// A display's output is the rectangle its client streams, so the width is not rounded
    /// up to the CVT cell as `resize_on_display` does for a mode covering the whole
    /// framebuffer: two outputs side by side would overlap by the difference. The name says
    /// which kind it is, because a `WxH` name is looked up by both.
    fn exact_mode(
        &mut self,
        pool: &mut ModePool,
        out_id: u32,
        ts: u32,
        w: u32,
        h: u32,
        refresh: f64,
    ) -> Result<u32> {
        let oi = self.output_info(out_id, ts)?;
        pool.on_output = oi.modes;
        Ok(mode_at(
            self,
            pool,
            out_id,
            w,
            h,
            refresh,
            &format!("selkies-{w}x{h}"),
        )?
        .0)
    }

    /// Configure a CRTC, unless it is configured so already.
    fn set_crtc(
        &mut self,
        crtc: u32,
        ts: u32,
        x: i32,
        y: i32,
        mode_id: u32,
        outputs: &[u32],
    ) -> Result<()> {
        let ci = self.crtc_info(crtc, ts)?;
        if (
            i32::from(ci.x),
            i32::from(ci.y),
            ci.mode,
            ci.outputs.as_slice(),
        ) == (x, y, mode_id, outputs)
        {
            return Ok(());
        }
        let status = self
            .conn
            .randr_set_crtc_config(
                crtc,
                x11rb::CURRENT_TIME,
                ts,
                x as i16,
                y as i16,
                mode_id,
                randr::Rotation::ROTATE0,
                outputs,
            )?
            .reply()?
            .status;
        if status != SetConfig::SUCCESS {
            return Err(DisplayError::Refused(format!(
                "SetCrtcConfig returned status {status:?}"
            )));
        }
        Ok(())
    }

    /// Plug output `out_id` in or out through its `Connected` property.
    fn plug(&mut self, out_id: u32, plugged: bool) -> Result<()> {
        let prop = self.atom(CONNECTED_PROP)?;
        let value = u32::from(plugged).to_ne_bytes();
        self.conn
            .randr_change_output_property(
                out_id,
                prop,
                AtomEnum::INTEGER.into(),
                32,
                PropMode::REPLACE,
                1,
                &value,
            )?
            .check()?;
        Ok(())
    }

    /// The window manager's clients with their rectangles in root coordinates, less the
    /// self-placing kinds; empty where no manager publishes `_NET_CLIENT_LIST`.
    pub fn client_windows(&mut self) -> Result<Vec<WindowRect>> {
        let list_atom = self.atom("_NET_CLIENT_LIST")?;
        let listed = self.prop32(self.root, list_atom, AtomEnum::ANY)?;
        let kind_atom = self.atom("_NET_WM_WINDOW_TYPE")?;
        let mut self_placing = Vec::new();
        for name in SELF_PLACING_WINDOW_TYPES {
            self_placing.push(self.atom(name)?);
        }
        let mut windows = Vec::new();
        for wid in listed {
            let Ok(kind) = self.prop32(wid, kind_atom, AtomEnum::ANY) else {
                continue;
            };
            if kind.iter().any(|a| self_placing.contains(a)) {
                continue;
            }
            let Ok((x, y, w, h)) = self.window_rect(wid) else {
                continue;
            };
            windows.push((wid, x, y, w, h));
        }
        Ok(windows)
    }

    /// Each display's rectangle from its output's CRTC, for the outputs driving one.
    fn output_rects(
        &self,
        ts: u32,
        outputs: &BTreeMap<String, u32>,
    ) -> Result<BTreeMap<String, Rect>> {
        let mut rects = BTreeMap::new();
        for (did, &out_id) in outputs {
            let oi = self.output_info(out_id, ts)?;
            if oi.crtc != 0 {
                let ci = self.crtc_info(oi.crtc, ts)?;
                if ci.mode != 0 {
                    rects.insert(
                        did.clone(),
                        (
                            i32::from(ci.x),
                            i32::from(ci.y),
                            i32::from(ci.width),
                            i32::from(ci.height),
                        ),
                    );
                }
            }
        }
        Ok(rects)
    }

    /// Ask the manager to maximize `win` both ways, or to restore it.
    fn set_maximized(&mut self, win: Window, on: bool) -> Result<()> {
        let horz = self.atom("_NET_WM_STATE_MAXIMIZED_HORZ")?;
        let vert = self.atom("_NET_WM_STATE_MAXIMIZED_VERT")?;
        self.send_to_manager(win, "_NET_WM_STATE", [u32::from(on), horz, vert, 2, 0])
    }

    fn is_maximized(&mut self, win: Window) -> Result<bool> {
        let state_atom = self.atom("_NET_WM_STATE")?;
        let horz = self.atom("_NET_WM_STATE_MAXIMIZED_HORZ")?;
        let vert = self.atom("_NET_WM_STATE_MAXIMIZED_VERT")?;
        let state = self.prop32(win, state_atom, AtomEnum::ANY)?;
        Ok(state.iter().any(|&a| a == horz || a == vert))
    }

    /// Ask the window manager for every move `window_moves` wants, each an
    /// `_NET_MOVERESIZE_WINDOW` with static gravity, so the request names the client
    /// window's own corner and the frame around it stays the manager's business, from a
    /// pager's source indication so it is honored as a user's own move would be.
    ///
    /// The result is read back and a window not where it was asked to go is asked again,
    /// for a bounded moment: a manager still taking in the new screen re-places the window
    /// by its own rule after the request (KWin does, for a display added above), and the
    /// later ask is the one that stands. A maximized window is measured by the screen its
    /// center is on, since its corner is the manager's; one the manager kept on the screen
    /// it was maximized on (xfwm4 maximizes a window again on the monitor its restored
    /// geometry falls on) is restored for the move and maximized again once it has landed.
    ///
    /// Returns how many windows were asked to move.
    pub fn follow_display_moves(
        &mut self,
        windows: &[WindowRect],
        before: &BTreeMap<String, Rect>,
        after: &BTreeMap<String, Rect>,
    ) -> Result<usize> {
        let moves = window_moves(windows, before, after);
        if moves.is_empty() {
            return Ok(0);
        }
        let flags = move_flags();
        let sizes: HashMap<Window, (i32, i32)> = windows
            .iter()
            .map(|&(w, _, _, ww, hh)| (w, (ww, hh)))
            .collect();
        let screen_of = |x: i32, y: i32, w: i32, h: i32| -> Option<Rect> {
            let (cx, cy) = (x + w / 2, y + h / 2);
            after
                .values()
                .find(|r| r.0 <= cx && cx < r.0 + r.2 && r.1 <= cy && cy < r.1 + r.3)
                .copied()
        };
        let mut pending: BTreeMap<Window, (i32, i32)> =
            moves.iter().map(|&(w, x, y)| (w, (x, y))).collect();
        let mut restored: HashSet<Window> = HashSet::new();
        let deadline = Instant::now() + MANAGER_SETTLE;
        let mut rounds = 0;
        while !pending.is_empty() {
            for (&win, &(x, y)) in &pending.clone() {
                self.send_to_manager(
                    win,
                    "_NET_MOVERESIZE_WINDOW",
                    [flags, x as u32, y as u32, 0, 0],
                )?;
            }
            self.flush()?;
            std::thread::sleep(MANAGER_POLL);
            rounds += 1;
            for (win, (x, y)) in pending.clone() {
                let (Ok((at_x, at_y, _, _)), Ok(maximized)) =
                    (self.window_rect(win), self.is_maximized(win))
                else {
                    pending.remove(&win);
                    continue;
                };
                let (w, h) = sizes.get(&win).copied().unwrap_or((0, 0));
                let landed = ((at_x - x).abs() <= MOVE_SLACK && (at_y - y).abs() <= MOVE_SLACK)
                    || (maximized && screen_of(at_x, at_y, w, h) == screen_of(x, y, w, h));
                if landed {
                    pending.remove(&win);
                    if restored.contains(&win) {
                        self.set_maximized(win, true)?;
                    }
                } else if maximized && rounds > 1 && !restored.contains(&win) {
                    restored.insert(win);
                    self.set_maximized(win, false)?;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        for &win in &restored {
            if pending.contains_key(&win) {
                self.set_maximized(win, true)?;
            }
        }
        self.flush()?;
        debug!(
            target: "display",
            "Asked the window manager to move {} window(s) with their displays; {} not there after {rounds} round(s).",
            moves.len(), pending.len()
        );
        Ok(moves.len())
    }

    /// Blocking layout of every display as an output of its own.
    ///
    /// The primary is the output the server started with; each other display keeps the
    /// pluggable output it holds or takes a free one, since to the desktop a display that
    /// stays is one monitor, not one unplugged and another added. Under one server grab, so
    /// a window manager acts on the finished arrangement only: outputs no display uses are
    /// switched off and unplugged, the screen grows to hold the old and the new arrangement
    /// at once (a CRTC may never poke out of the screen), each display's output is plugged
    /// in and its CRTC given the display's exact mode, at the refresh `target_refresh` makes
    /// of `refresh` (the stream's frame rate), at the display's position, and the screen
    /// shrinks to the total. Logical monitors a previous layout defined are deleted, since
    /// the server derives a monitor from every active CRTC once none is defined.
    ///
    /// Fails if there are more displays than outputs, or the server refused a step; the
    /// caller falls back to the logical monitors.
    pub fn apply_output_layout(
        &mut self,
        layouts: &Layouts,
        total_w: i32,
        total_h: i32,
        refresh: Option<f64>,
    ) -> Result<()> {
        let mut state = self.connected_output_state()?;
        let primary_out = state.out_id;
        let all_pluggable = self.all_pluggable_outputs(&state.res, primary_out)?;
        let (ext_w, ext_h) = super::geometry::layout_extent(layouts);
        let (user_w, user_h) = (total_w.max(ext_w), total_h.max(ext_h));
        let agent_plan = self.plan_agent_screen(&all_pluggable, user_w, user_h)?;
        let reserved_agent_out = agent_plan.map(|p| p.output);
        let spare: Vec<u32> = all_pluggable
            .iter()
            .filter_map(|&(out_id, _)| (Some(out_id) != reserved_agent_out).then_some(out_id))
            .collect();
        if layouts.len() > 1 + spare.len() {
            return Err(DisplayError::Refused(format!(
                "{} displays but {} outputs",
                layouts.len(),
                1 + spare.len()
            )));
        }
        let ts = state.res.config_timestamp;
        let windows = self.client_windows()?;
        if let Some(agent_out) = reserved_agent_out {
            output_of().retain(|_, &mut o| o != agent_out);
        }
        let mut tracked: BTreeMap<String, u32> = output_of().clone();
        tracked.insert(PRIMARY_DISPLAY.into(), primary_out);
        let mut before = self.output_rects(ts, &tracked)?;
        if let Some(plan) = agent_plan
            && let Some(old_rect) = self.current_agent_rect(plan.output, ts)?
        {
            before.insert(AGENT_DISPLAY_ID.to_string(), old_rect);
        }
        let (final_w, final_h) = match agent_plan {
            Some(plan) => (total_w.max(plan.root.0), total_h.max(plan.root.1)),
            None => (total_w, total_h),
        };
        let held: BTreeMap<String, u32> = output_of()
            .iter()
            .filter(|(did, out)| layouts.contains_key(*did) && spare.contains(out))
            .map(|(d, o)| (d.clone(), *o))
            .collect();
        let mut free: Vec<u32> = spare
            .iter()
            .copied()
            .filter(|o| !held.values().any(|h| h == o))
            .collect();
        let mut assigned: Vec<(u32, String, super::Layout)> = Vec::new();
        for (did, l) in layouts {
            let out = if did == PRIMARY_DISPLAY {
                primary_out
            } else if let Some(&o) = held.get(did) {
                o
            } else {
                free.remove(0)
            };
            assigned.push((out, did.clone(), *l));
        }
        {
            let mut map = output_of();
            map.clear();
            for (out, did, _) in &assigned {
                if did != PRIMARY_DISPLAY {
                    map.insert(did.clone(), *out);
                }
            }
        }
        let had_agent_prop = self.read_agent_screen_prop()?.is_some();
        let root = self.root;
        if let Err(e) = self.grabbed(|x| {
            super::monitors::drop_selkies_monitors(x)?;
            let (geom_w, geom_h) = x.root_size()?;
            x.size_screen_if_changed(geom_w.max(final_w), geom_h.max(final_h))?;
            for out_id in std::iter::once(primary_out).chain(spare.iter().copied()) {
                if assigned.iter().any(|(o, _, _)| *o == out_id) {
                    continue;
                }
                x.unplug_output(out_id, ts)?;
            }
            if agent_plan.is_none() && had_agent_prop {
                if let Some(agent_out) = select_agent_output(&all_pluggable)
                    && !assigned.iter().any(|(o, _, _)| *o == agent_out)
                {
                    x.unplug_output(agent_out, ts)?;
                }
                let _ = x.delete_agent_screen_prop();
            }
            let mut used_crtcs = Vec::new();
            if let Some(plan) = agent_plan
                && let Ok(aoi) = x.output_info(plan.output, ts)
                && aoi.crtc != 0
            {
                used_crtcs.push(aoi.crtc);
            }
            for (out_id, _, l) in &assigned {
                let crtc = x.realize_output_at(
                    &mut state.pool,
                    &OutputTarget {
                        out_id: *out_id,
                        ts,
                        rect: l.rect(),
                        refresh,
                        used_crtcs: &used_crtcs,
                        plug_if_needed: *out_id != primary_out,
                    },
                )?;
                used_crtcs.push(crtc);
            }
            if let Some(plan) = agent_plan {
                let agent_used: Vec<u32> = x
                    .output_info(plan.output, ts)
                    .ok()
                    .map(|aoi| {
                        used_crtcs
                            .iter()
                            .copied()
                            .filter(|&c| c != aoi.crtc)
                            .collect()
                    })
                    .unwrap_or_else(|| used_crtcs.clone());
                x.realize_output_at(
                    &mut state.pool,
                    &OutputTarget {
                        out_id: plan.output,
                        ts,
                        rect: plan.rect,
                        refresh,
                        used_crtcs: &agent_used,
                        plug_if_needed: true,
                    },
                )?;
                x.stamp_agent_screen_prop(plan.rect)?;
            }
            x.size_screen_if_changed(final_w, final_h)?;
            x.conn
                .randr_set_output_primary(root, primary_out)?
                .check()?;
            Ok(())
        }) {
            let rects = self.live_user_rects_for_barriers(None);
            self.refresh_pointer_barriers(&rects);
            return Err(e);
        }
        if let Err(e) = self.sync() {
            let rects = self.live_user_rects_for_barriers(None);
            self.refresh_pointer_barriers(&rects);
            return Err(e);
        }
        for (out_id, did, l) in &assigned {
            let got = match self.output_crtc_rect(*out_id, ts) {
                Ok(got) => got,
                Err(e) => {
                    let rects = self.live_user_rects_for_barriers(None);
                    self.refresh_pointer_barriers(&rects);
                    return Err(e);
                }
            };
            if got != Some(l.rect()) {
                let rects = self.live_user_rects_for_barriers(None);
                self.refresh_pointer_barriers(&rects);
                return Err(DisplayError::Refused(format!(
                    "display '{did}' realized as {got:?}"
                )));
            }
        }
        if let Some(plan) = agent_plan {
            let got = match self.output_crtc_rect(plan.output, ts) {
                Ok(got) => got,
                Err(e) => {
                    let rects = self.live_user_rects_for_barriers(None);
                    self.refresh_pointer_barriers(&rects);
                    return Err(e);
                }
            };
            if got != Some(plan.rect) {
                let rects = self.live_user_rects_for_barriers(None);
                self.refresh_pointer_barriers(&rects);
                return Err(DisplayError::Refused(format!(
                    "agent screen realized as {got:?}"
                )));
            }
        }
        let user_rect_list: Vec<Rect> = layouts.values().map(|l| l.rect()).collect();
        self.update_pointer_barriers(&user_rect_list, agent_plan.is_some())?;
        let mut after: BTreeMap<String, Rect> =
            layouts.iter().map(|(d, l)| (d.clone(), l.rect())).collect();
        if let Some(plan) = agent_plan {
            after.insert(AGENT_DISPLAY_ID.to_string(), plan.rect);
        }
        self.follow_display_moves(&windows, &before, &after)?;
        seat_desktop_windows();
        Ok(())
    }

    /// Set the screen size only when it changes: Xvfb rebuilds its framebuffer on every
    /// screen size set, the same size included, and the desktop is blank until every
    /// window repaints.
    fn size_screen_if_changed(&mut self, w: i32, h: i32) -> Result<()> {
        if self.root_size()? != (w, h) {
            self.conn
                .randr_set_screen_size(
                    self.root,
                    w as u16,
                    h as u16,
                    millimeters(w),
                    millimeters(h),
                )?
                .check()?;
        }
        Ok(())
    }

    /// `output_layout_stage` against the outputs as they are now.
    pub fn output_stage(&mut self, layouts: &Layouts) -> Result<Option<Layouts>> {
        let state = self.connected_output_state()?;
        let ts = state.res.config_timestamp;
        let mut plugged = HashSet::new();
        for out_id in self.pluggable_outputs(&state.res, state.out_id)? {
            if self.output_info(out_id, ts)?.connection == randr::Connection::CONNECTED {
                plugged.insert(out_id);
            }
        }
        let live: Vec<String> = output_of()
            .iter()
            .filter(|(_, o)| plugged.contains(o))
            .map(|(d, _)| d.clone())
            .collect();
        let primary_at = if state.oi.crtc != 0 {
            let ci = self.crtc_info(state.oi.crtc, ts)?;
            (ci.mode != 0).then_some((i32::from(ci.x), i32::from(ci.y)))
        } else {
            None
        };
        Ok(super::geometry::output_layout_stage(
            primary_at, &live, layouts,
        ))
    }

    /// Return to the one output the server started with: every pluggable output switched
    /// off and unplugged, the primary's CRTC back at the origin. The screen keeps its size,
    /// which the resize that follows a teardown sets. A no-op on a server without pluggable
    /// outputs.
    pub fn retire_outputs(&mut self) -> Result<()> {
        let mut state = match self.connected_output_state() {
            Ok(state) => state,
            Err(DisplayError::NoOutput) => return Ok(()),
            Err(e) => return Err(e),
        };
        let primary_out = state.out_id;
        let all_pluggable = self.all_pluggable_outputs(&state.res, primary_out)?;
        let ts = state.res.config_timestamp;
        let windows = self.client_windows()?;
        let mut tracked: BTreeMap<String, u32> = output_of().clone();
        tracked.insert(PRIMARY_DISPLAY.into(), primary_out);
        let mut before = self.output_rects(ts, &tracked)?;
        let primary_dims = before.get(PRIMARY_DISPLAY).map(|&(_, _, w, h)| (w, h));
        let agent_plan = match primary_dims {
            Some((pw, ph)) => {
                let user_w = ((pw as u32).div_ceil(8) * 8) as i32;
                let plan = self.plan_agent_screen(&all_pluggable, user_w, ph)?;
                if let Some(plan) = plan
                    && let Some(old_rect) = self.current_agent_rect(plan.output, ts)?
                {
                    before.insert(AGENT_DISPLAY_ID.to_string(), old_rect);
                }
                plan
            }
            None => None,
        };
        let reserved_agent_out = agent_plan.map(|p| p.output);
        let spare: Vec<u32> = all_pluggable
            .iter()
            .filter_map(|&(out_id, _)| (Some(out_id) != reserved_agent_out).then_some(out_id))
            .collect();
        let had_agent_prop = self.read_agent_screen_prop()?.is_some();
        if spare.is_empty() && reserved_agent_out.is_none() && !had_agent_prop {
            return Ok(());
        }
        output_of().clear();
        let poi = state.oi;
        let mut realized_agent: Option<Rect> = None;
        if let Err(e) = self.grabbed(|x| {
            if let Some(plan) = agent_plan {
                let (cur_w, cur_h) = x.root_size()?;
                x.size_screen_if_changed(cur_w.max(plan.root.0), cur_h.max(plan.root.1))?;
            }
            for &out_id in &spare {
                x.unplug_output(out_id, ts)?;
            }
            if agent_plan.is_none() && had_agent_prop {
                if let Some(agent_out) = select_agent_output(&all_pluggable) {
                    x.unplug_output(agent_out, ts)?;
                }
                let _ = x.delete_agent_screen_prop();
                if let Some((pw, ph)) = primary_dims {
                    let user_w = ((pw as u32).div_ceil(8) * 8) as i32;
                    let _ = x.size_screen_if_changed(user_w, ph);
                }
            }
            if poi.crtc != 0 {
                let ci = x.crtc_info(poi.crtc, ts)?;
                if ci.mode != 0 && (ci.x, ci.y) != (0, 0) {
                    x.set_crtc(poi.crtc, ts, 0, 0, ci.mode, &ci.outputs)?;
                }
            }
            if let Some(plan) = agent_plan {
                match x.realize_output_at(
                    &mut state.pool,
                    &OutputTarget {
                        out_id: plan.output,
                        ts,
                        rect: plan.rect,
                        refresh: None,
                        used_crtcs: &[poi.crtc],
                        plug_if_needed: true,
                    },
                ) {
                    Ok(_) => {
                        x.size_screen_if_changed(plan.root.0, plan.root.1)?;
                        x.stamp_agent_screen_prop(plan.rect)?;
                        realized_agent = Some(plan.rect);
                    }
                    Err(e) => {
                        warn!(
                            target: "display",
                            "Could not re-realize --agent-screen during output retirement: {e}"
                        );
                        let _ = x.unplug_output(plan.output, ts);
                        let _ = x.delete_agent_screen_prop();
                        if let Some((pw, ph)) = primary_dims {
                            let user_w = ((pw as u32).div_ceil(8) * 8) as i32;
                            let _ = x.size_screen_if_changed(user_w, ph);
                        }
                    }
                }
            }
            Ok(())
        }) {
            let rects = self.live_user_rects_for_barriers(primary_dims);
            self.refresh_pointer_barriers(&rects);
            return Err(e);
        }
        if let Err(e) = self.sync() {
            let rects = self.live_user_rects_for_barriers(primary_dims);
            self.refresh_pointer_barriers(&rects);
            return Err(e);
        }
        let user_rects: Vec<Rect> = primary_dims
            .map(|(w, h)| (0, 0, w, h))
            .into_iter()
            .collect();
        self.update_pointer_barriers(&user_rects, realized_agent.is_some())?;
        if let Some((w, h)) = primary_dims {
            let mut after: BTreeMap<String, Rect> = [(PRIMARY_DISPLAY.to_string(), (0, 0, w, h))]
                .into_iter()
                .collect();
            if let Some(rect) = realized_agent {
                after.insert(AGENT_DISPLAY_ID.to_string(), rect);
            }
            self.follow_display_moves(&windows, &before, &after)?;
        }
        seat_desktop_windows();
        Ok(())
    }

    /// The running EWMH window manager's check window (root `_NET_SUPPORTING_WM_CHECK`),
    /// `None` when no manager advertises one.
    fn wm_check_window(&mut self) -> Result<Option<Window>> {
        let check = self.atom("_NET_SUPPORTING_WM_CHECK")?;
        Ok(self
            .prop32(self.root, check, AtomEnum::WINDOW)?
            .first()
            .copied())
    }

    /// Name of the running EWMH window manager, empty when none: the check window's
    /// `_NET_WM_NAME`.
    pub fn wm_name(&mut self) -> Result<String> {
        let Some(win) = self.wm_check_window()? else {
            return Ok(String::new());
        };
        let name = self.atom("_NET_WM_NAME")?;
        let utf8 = self.atom("UTF8_STRING")?;
        let reply = self
            .conn
            .get_property(false, win, name, utf8, 0, u32::MAX)?
            .reply()?;
        Ok(String::from_utf8_lossy(&reply.value).into_owned())
    }

    /// Process id of the running EWMH window manager, 0 when none: the check window's
    /// `_NET_WM_PID`, or, for a manager that sets none (Openbox), what the X-Resource
    /// extension knows of the client owning that window.
    pub fn wm_pid(&mut self) -> Result<i32> {
        let Some(win) = self.wm_check_window()? else {
            return Ok(0);
        };
        let pid_atom = self.atom("_NET_WM_PID")?;
        if let Some(&pid) = self.prop32(win, pid_atom, AtomEnum::CARDINAL)?.first() {
            return Ok(pid as i32);
        }
        if self
            .conn
            .extension_information(res::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Ok(0);
        }
        let spec = res::ClientIdSpec {
            client: win,
            mask: res::ClientIdMask::LOCAL_CLIENT_PID,
        };
        let reply = self.conn.res_query_client_ids(&[spec])?.reply()?;
        for entry in reply.ids {
            if u32::from(entry.spec.mask) & u32::from(res::ClientIdMask::LOCAL_CLIENT_PID) != 0
                && let Some(&pid) = entry.value.first()
            {
                return Ok(pid as i32);
            }
        }
        Ok(0)
    }

    /// The RandR 1.5 monitors defined on the root, active or not.
    pub fn monitors(&self) -> Result<Vec<randr::MonitorInfo>> {
        Ok(self
            .conn
            .randr_get_monitors(self.root, false)?
            .reply()?
            .monitors)
    }

    /// A monitor's name.
    pub fn monitor_name(&self, m: &randr::MonitorInfo) -> Result<String> {
        self.atom_name(m.name)
    }

    /// Define logical monitor `info`.
    pub fn set_monitor(&self, info: randr::MonitorInfo) -> Result<()> {
        self.conn.randr_set_monitor(self.root, info)?.check()?;
        Ok(())
    }

    /// Delete the logical monitor named `name`.
    pub fn delete_monitor(&mut self, name: &str) -> Result<()> {
        let atom = self.atom(name)?;
        self.conn.randr_delete_monitor(self.root, atom)?.check()?;
        Ok(())
    }

    /// The primary RandR output id, or 0 when none is flagged primary.
    pub fn output_primary(&self) -> Result<u32> {
        Ok(self
            .conn
            .randr_get_output_primary(self.root)?
            .reply()?
            .output)
    }

    /// Flag `output` as the primary; 0 clears the flag.
    pub fn set_output_primary(&self, output: u32) -> Result<()> {
        self.conn
            .randr_set_output_primary(self.root, output)?
            .check()?;
        Ok(())
    }

    /// Set a 32-bit integer output property.
    pub fn set_output_property_u32(&mut self, output: u32, name: &str, value: u32) -> Result<()> {
        let prop = self.atom(name)?;
        self.conn
            .randr_change_output_property(
                output,
                prop,
                AtomEnum::INTEGER.into(),
                32,
                PropMode::REPLACE,
                1,
                &value.to_ne_bytes(),
            )?
            .check()?;
        Ok(())
    }
}

impl ModeServer for X11 {
    fn create_mode(&mut self, timings: &ModeTimings, name: &str) -> Result<u32> {
        let info = ModeInfo {
            id: 0,
            width: timings.width as u16,
            height: timings.height as u16,
            dot_clock: timings.dot_clock as u32,
            hsync_start: timings.h_sync_start as u16,
            hsync_end: timings.h_sync_end as u16,
            htotal: timings.h_total as u16,
            hskew: timings.h_skew as u16,
            vsync_start: timings.v_sync_start as u16,
            vsync_end: timings.v_sync_end as u16,
            vtotal: timings.v_total as u16,
            name_len: name.len() as u16,
            mode_flags: randr::ModeFlag::from(timings.flags),
        };
        Ok(self
            .conn
            .randr_create_mode(self.root, info, name.as_bytes())?
            .reply()?
            .mode)
    }

    fn add_output_mode(&mut self, output: u32, mode: u32) -> Result<()> {
        self.conn.randr_add_output_mode(output, mode)?.check()?;
        Ok(())
    }
}

/// The module's retained connection, behind the one lock every X helper takes.
static SESSION: Mutex<Option<X11>> = Mutex::new(None);

/// Run `f` on the retained connection, connecting first where there is none, and drop the
/// connection on any failure other than an X protocol error. Blocking; call through
/// `on_x11` from async code.
pub fn with_x11<T>(f: impl FnOnce(&mut X11) -> Result<T>) -> Result<T> {
    let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let mut x = X11::connect(BLOCKING_TIMEOUT)?;
        x.retain()?;
        x.sync()?;
        x.note_configured_refresh();
        x.reap_retained_predecessors();
        *slot = Some(x);
    }
    let x = slot.as_mut().expect("connection present");
    let result = f(x);
    if let Err(e) = &result
        && !e.is_protocol()
    {
        *slot = None;
    }
    result
}

/// Close and forget the retained connection so the next call reconnects.
pub fn drop_connection() {
    *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// `with_x11` on a blocking thread of the runtime.
pub async fn on_x11<T: Send + 'static>(
    f: impl FnOnce(&mut X11) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || with_x11(f)).await?
}

/// Keep a desktop's background window at the screen's origin while the desktop takes in a
/// new arrangement.
///
/// pcmanfm-qt draws one window over the union of the screens on X11 and, told of the
/// screens one at a time, first moves it to the primary's new place and then grows it to
/// the union; Openbox keeps the top or left edge of a window growing that way on the monitor
/// most of it is on, so a display added above or left of the primary leaves the grown window
/// at the primary's offset with the union's size, blank on the new display and showing it
/// the primary's share of the wallpaper. A desktop window reaching past the screen is asked,
/// as a pager's move of its own corner, to sit at the origin, which a manager grants since
/// nothing grows. The desktop's asks follow the manager's notices by a moment of their own,
/// so the screen is watched for `settle`, on a connection of this call's own since it runs
/// beside the layout's thread.
///
/// Returns how many windows were seated.
pub fn seat_desktop_windows_blocking(settle: Duration) -> usize {
    let mut x = match X11::connect(BLOCKING_TIMEOUT) {
        Ok(x) => x,
        Err(e) => {
            debug!(target: "display", "No X connection to watch the desktop window on ({e}).");
            return 0;
        }
    };
    let mut seated: HashSet<Window> = HashSet::new();
    let watch = |x: &mut X11, seated: &mut HashSet<Window>| -> Result<()> {
        let list_atom = x.atom("_NET_CLIENT_LIST")?;
        let kind_atom = x.atom("_NET_WM_WINDOW_TYPE")?;
        let desktop_atom = x.atom("_NET_WM_WINDOW_TYPE_DESKTOP")?;
        let flags = move_flags();
        let deadline = Instant::now() + settle;
        loop {
            let (screen_w, screen_h) = x.root_size()?;
            for wid in x.prop32(x.root, list_atom, AtomEnum::ANY)? {
                let Ok(kind) = x.prop32(wid, kind_atom, AtomEnum::ANY) else {
                    continue;
                };
                if !kind.contains(&desktop_atom) {
                    continue;
                }
                let Ok((at_x, at_y, w, h)) = x.window_rect(wid) else {
                    continue;
                };
                if (at_x, at_y) != (0, 0) && (at_x + w > screen_w || at_y + h > screen_h) {
                    x.send_to_manager(wid, "_NET_MOVERESIZE_WINDOW", [flags, 0, 0, 0, 0])?;
                    x.flush()?;
                    seated.insert(wid);
                }
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(MANAGER_POLL);
        }
    };
    if let Err(e) = watch(&mut x, &mut seated) {
        debug!(target: "display", "Stopped watching the desktop window ({e}).");
    }
    if !seated.is_empty() {
        debug!(target: "display", "Asked the window manager to seat {} desktop window(s) at the origin.", seated.len());
    }
    seated.len()
}

/// Watch for a desktop window the arrangement just applied left away from the origin,
/// beside the layout's own thread so no display waits on the desktop's own reaction.
pub fn seat_desktop_windows() {
    let spawned = std::thread::Builder::new()
        .name("selkies-desktop-seat".into())
        .spawn(|| {
            seat_desktop_windows_blocking(DESKTOP_SETTLE);
        });
    if let Err(e) = spawned {
        debug!(target: "display", "Desktop window watch not started: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_physical_size_is_read_past_any_rate_lists() {
        let mut reply = vec![0u8; 32];
        reply[20..22].copy_from_slice(&2u16.to_ne_bytes());
        reply[22..24].copy_from_slice(&1u16.to_ne_bytes());
        // Two rates per size: more words of rates than x11rb's parser allows for.
        reply[28..30].copy_from_slice(&8u16.to_ne_bytes());
        for (w, h, mm_w, mm_h) in [(640u16, 480u16, 170u16, 127u16), (1920, 1080, 508, 286)] {
            for field in [w, h, mm_w, mm_h] {
                reply.extend_from_slice(&field.to_ne_bytes());
            }
        }
        assert_eq!(current_screen_mm(&reply), Some((508, 286)));
        reply[22..24].copy_from_slice(&2u16.to_ne_bytes());
        assert_eq!(current_screen_mm(&reply), None, "no current size");
        assert_eq!(current_screen_mm(&reply[..20]), None, "a short reply");
    }

    /// Resize the harness display and read the realized geometry back, then restore it.
    #[test]
    #[ignore = "needs an X server with RandR on DISPLAY"]
    fn live_resize_round_trip() {
        let before = with_x11(|x| x.query_randr()).expect("query");
        let (w, h) = before.current;
        let realized =
            with_x11(|x| x.resize_on_display(1280, 720, Some(60.0), None)).expect("resize");
        assert_eq!((realized.0, realized.1), (1280, 720));
        assert!(realized.2 > 59.0 && realized.2 < 61.0, "{}", realized.2);
        let after = with_x11(|x| x.query_randr()).expect("query");
        assert_eq!(after.current, (1280, 720));
        assert_eq!(after.output_name, before.output_name);
        assert!(
            before
                .resolutions
                .iter()
                .all(|r| after.resolutions.contains(r)),
            "a resize takes no mode off the output: {:?} vs {:?}",
            before.resolutions,
            after.resolutions
        );
        with_x11(|x| x.resize_on_display(w, h, None, None)).expect("restore");
        assert_eq!(
            with_x11(|x| x.query_randr()).expect("query").current,
            before.current
        );
    }

    /// Pluggable outputs are detected, laid out, and retired on the harness display.
    #[test]
    #[ignore = "needs the XLibre Xvfb with pluggable outputs on DISPLAY"]
    fn live_output_layout() {
        let before = with_x11(|x| x.query_randr()).expect("query").current;
        let pluggable = with_x11(|x| x.has_pluggable_outputs()).expect("probe");
        if !pluggable {
            eprintln!("no pluggable outputs on this server; skipping the layout");
            return;
        }
        let layouts: Layouts = [
            (
                PRIMARY_DISPLAY.to_string(),
                super::super::Layout::new(0, 0, 1280, 720),
            ),
            (
                "display2".to_string(),
                super::super::Layout::new(1280, 0, 1024, 768),
            ),
        ]
        .into_iter()
        .collect();
        let staged = with_x11(|x| x.output_stage(&layouts)).expect("stage");
        assert_eq!(
            staged, None,
            "a display added beside a primary that stays needs no stage"
        );
        with_x11(|x| x.apply_output_layout(&layouts, 2304, 768, Some(60.0))).expect("layout");
        assert_eq!(
            with_x11(|x| x.query_randr()).expect("query").current,
            (2304, 768)
        );
        with_x11(|x| x.retire_outputs()).expect("retire");
        with_x11(|x| x.resize_on_display(before.0, before.1, None, None)).expect("restore");
    }

    /// End-to-end RandR lifecycle of `--agent-screen` against an isolated XLibre `Xvfb :97`:
    /// startup realization on `screen_2`, `_SELKIES_AGENT_SCREEN` atom + in-process rect cache,
    /// single-display resize, dual-display `#display2` layout (keeping `screen_1` for `display2`
    /// and `screen_2` for `__agent__`), secondary retirement, and clean disablement.
    #[test]
    #[ignore = "requires XLibre Xvfb with pluggable RandR outputs on PATH"]
    fn agent_screen_lifecycle_on_xvfb_97() {
        if crate::http::testing::rerun_alone(
            "display::x11::tests::agent_screen_lifecycle_on_xvfb_97",
        ) {
            return;
        }
        let xvfb_bin = std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join("Xvfb"))
                    .find(|p| p.is_file())
            })
            .expect("Xvfb binary on PATH");
        assert!(
            std::os::unix::net::UnixStream::connect("/tmp/.X11-unix/X97").is_err(),
            "display :97 is already live"
        );
        let _ = std::fs::remove_file("/tmp/.X11-unix/X97");
        let _ = std::fs::remove_file("/tmp/.X97-lock");
        struct XvfbGuard(std::process::Child);
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                drop_connection();
                let pid = nix::unistd::Pid::from_raw(self.0.id() as i32);
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
                for _ in 0..40 {
                    if let Ok(Some(_)) = self.0.try_wait() {
                        let _ = std::fs::remove_file("/tmp/.X11-unix/X97");
                        let _ = std::fs::remove_file("/tmp/.X97-lock");
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                let _ = self.0.kill();
                let _ = self.0.wait();
                let _ = std::fs::remove_file("/tmp/.X11-unix/X97");
                let _ = std::fs::remove_file("/tmp/.X97-lock");
            }
        }
        let child = std::process::Command::new(&xvfb_bin)
            .args([":97", "-screen", "0", "8192x4096x24", "-nolisten", "tcp"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn Xvfb :97");
        let _guard = XvfbGuard(child);
        for _ in 0..60 {
            if std::os::unix::net::UnixStream::connect("/tmp/.X11-unix/X97").is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Safe inside rerun_alone's dedicated single-test child process.
        unsafe { std::env::set_var("DISPLAY", ":97") };
        drop_connection();

        let startup_rect = with_x11(|x| x.configure_agent_screen(Some((1920, 1080))))
            .expect("configure startup agent screen")
            .expect("agent screen rect");
        assert_eq!(startup_rect, (8200, 4104, 1920, 1080));
        assert_eq!(
            crate::display::agent_screen_rect(),
            Some(pixelflux::wm::Rect::new(8200, 4104, 1920, 1080))
        );
        assert_eq!(
            with_x11(|x| x.read_agent_screen_prop()).expect("read prop"),
            Some((8200, 4104, 1920, 1080))
        );
        with_x11(|x| {
            let st = x.connected_output_state()?;
            let all = x.all_pluggable_outputs(&st.res, st.out_id)?;
            let user_spare = x.pluggable_outputs(&st.res, st.out_id)?;
            let screen_2 = all
                .iter()
                .find(|(_, n)| n == "screen_2")
                .map(|(id, _)| *id)
                .expect("screen_2 exists");
            assert!(
                !user_spare.contains(&screen_2),
                "screen_2 is reserved for agent_screen"
            );
            assert_eq!(
                x.output_crtc_rect(screen_2, st.res.config_timestamp)?,
                Some((8200, 4104, 1920, 1080))
            );
            Ok(())
        })
        .expect("verify screen_2 reservation");

        // Single-display resize (including as invoked by standalone `selkies resize` with no CLI
        // `--agent-screen`, reading `_SELKIES_AGENT_SCREEN` off root): returns primary's size
        // while shifting `screen_2` to +1608+908 inside a 3528x1988 root.
        let (rw, rh, rate) = with_x11(|x| x.resize_on_display(1600, 900, Some(60.0), None))
            .expect("resize 1600x900");
        assert_eq!((rw, rh), (1600, 900));
        assert!(rate > 59.0 && rate < 61.0);
        assert_eq!(
            with_x11(|x| x.primary_crtc_size()).expect("primary crtc"),
            Some((1600, 900))
        );
        assert_eq!(
            with_x11(|x| x.root_size()).expect("root size"),
            (3528, 1988)
        );
        assert_eq!(
            with_x11(|x| x.read_agent_screen_prop()).expect("prop after resize"),
            Some((1608, 908, 1920, 1080))
        );
        assert_eq!(
            crate::display::agent_screen_rect(),
            Some(pixelflux::wm::Rect::new(1608, 908, 1920, 1080))
        );

        // Multi-display layout: `#display2` gets `screen_1` and shifts `screen_2` to +2888+908.
        let layouts: Layouts = [
            (
                PRIMARY_DISPLAY.to_string(),
                super::super::Layout::new(0, 0, 1600, 900),
            ),
            (
                "display2".to_string(),
                super::super::Layout::new(1600, 0, 1280, 720),
            ),
        ]
        .into_iter()
        .collect();
        with_x11(|x| x.apply_output_layout(&layouts, 2880, 900, Some(60.0)))
            .expect("apply dual layout");
        assert_eq!(
            with_x11(|x| x.root_size()).expect("dual root size"),
            (4808, 1988)
        );
        assert_eq!(
            with_x11(|x| x.read_agent_screen_prop()).expect("prop after dual"),
            Some((2888, 908, 1920, 1080))
        );
        assert_eq!(
            crate::display::agent_screen_rect(),
            Some(pixelflux::wm::Rect::new(2888, 908, 1920, 1080))
        );
        with_x11(|x| {
            let st = x.connected_output_state()?;
            let all = x.all_pluggable_outputs(&st.res, st.out_id)?;
            let screen_1 = all
                .iter()
                .find(|(_, n)| n == "screen_1")
                .map(|(id, _)| *id)
                .unwrap();
            let screen_2 = all
                .iter()
                .find(|(_, n)| n == "screen_2")
                .map(|(id, _)| *id)
                .unwrap();
            assert_eq!(
                x.output_crtc_rect(screen_1, st.res.config_timestamp)?,
                Some((1600, 0, 1280, 720))
            );
            assert_eq!(
                x.output_crtc_rect(screen_2, st.res.config_timestamp)?,
                Some((2888, 908, 1920, 1080))
            );
            // Pointer barriers must confine relative motion to user displays (no leak into
            // dead zone or agent screen).
            use x11rb::protocol::xtest::ConnectionExt as _;
            x.conn
                .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 1580, 880)?;
            x.sync()?;
            for _ in 0..30 {
                x.conn.xtest_fake_input(
                    x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    x.root,
                    5,
                    5,
                    0,
                )?;
            }
            x.sync()?;
            let qp = x.conn.query_pointer(x.root)?.reply()?;
            assert!(
                qp.root_x < 1600 && qp.root_y < 900,
                "pointer escaped user display to ({}, {})",
                qp.root_x,
                qp.root_y
            );
            Ok(())
        })
        .expect("verify screen_1 and screen_2 coexistence");

        // Teardown of `#display2`: unplugs `screen_1` while keeping `screen_2` alive at +1608+908.
        with_x11(|x| x.retire_outputs()).expect("retire secondary");
        assert_eq!(
            with_x11(|x| x.read_agent_screen_prop()).expect("prop after retire"),
            Some((1608, 908, 1920, 1080))
        );
        assert_eq!(
            with_x11(|x| x.root_size()).expect("root after retire"),
            (3528, 1988)
        );

        // Disable `--agent-screen`: deletes `_SELKIES_AGENT_SCREEN`, clears in-process cache,
        // unplugs `screen_2`, shrinks root.
        assert_eq!(
            with_x11(|x| x.configure_agent_screen(None)).expect("disable agent screen"),
            None
        );
        assert_eq!(crate::display::agent_screen_rect(), None);
        assert_eq!(
            with_x11(|x| x.read_agent_screen_prop()).expect("prop deleted"),
            None
        );
        assert_eq!(
            with_x11(|x| x.root_size()).expect("root restored"),
            (1600, 900)
        );
        with_x11(|x| {
            assert!(x.pointer_barriers.is_empty());
            // Operator-plugged screen_2 without _SELKIES_AGENT_SCREEN must not be unplugged.
            let st = x.connected_output_state()?;
            let ts = st.res.config_timestamp;
            let all = x.all_pluggable_outputs(&st.res, st.out_id)?;
            if let Some(screen_2) = select_agent_output(&all) {
                let mut pool = st.pool;
                x.size_screen_if_changed(2880, 900)?;
                x.realize_output_at(
                    &mut pool,
                    &OutputTarget {
                        out_id: screen_2,
                        ts,
                        rect: (1600, 0, 1280, 720),
                        refresh: None,
                        used_crtcs: &[st.oi.crtc],
                        plug_if_needed: true,
                    },
                )?;
                assert_eq!(x.configure_agent_screen(None)?, None);
                assert_eq!(
                    x.output_crtc_rect(screen_2, ts)?,
                    Some((1600, 0, 1280, 720)),
                    "operator's screen_2 must stay alive when _SELKIES_AGENT_SCREEN is absent"
                );
            }
            Ok(())
        })
        .expect("verify operator screen_2 preservation");
    }

    fn spawn_xvfb_for_test(display: &str, extra_args: &[&str]) -> impl Drop {
        let xvfb_bin = std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join("Xvfb"))
                    .find(|p| p.is_file())
            })
            .expect("Xvfb binary on PATH");
        let num = display.trim_start_matches(':');
        let sock = format!("/tmp/.X11-unix/X{num}");
        let lock = format!("/tmp/.X{num}-lock");
        assert!(
            std::os::unix::net::UnixStream::connect(&sock).is_err(),
            "display {display} is already live"
        );
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&lock);
        struct Guard {
            child: std::process::Child,
            sock: String,
            lock: String,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                drop_connection();
                let pid = nix::unistd::Pid::from_raw(self.child.id() as i32);
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
                for _ in 0..40 {
                    if let Ok(Some(_)) = self.child.try_wait() {
                        let _ = std::fs::remove_file(&self.sock);
                        let _ = std::fs::remove_file(&self.lock);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_file(&self.sock);
                let _ = std::fs::remove_file(&self.lock);
            }
        }
        let mut args = vec![display, "-screen", "0", "8192x4096x24", "-nolisten", "tcp"];
        args.extend_from_slice(extra_args);
        let child = std::process::Command::new(&xvfb_bin)
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        for _ in 0..60 {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            std::os::unix::net::UnixStream::connect(&sock).is_ok(),
            "Xvfb {display} did not start"
        );
        // SAFETY: test runs in an isolated process via rerun_alone.
        unsafe { std::env::set_var("DISPLAY", display) };
        Guard { child, sock, lock }
    }

    #[test]
    #[ignore = "requires XLibre Xvfb with pluggable RandR outputs on PATH"]
    fn pointer_barriers_destroyed_when_connection_drops_on_xvfb_96() {
        if crate::http::testing::rerun_alone(
            "display::x11::tests::pointer_barriers_destroyed_when_connection_drops_on_xvfb_96",
        ) {
            return;
        }
        let _xvfb = spawn_xvfb_for_test(":96", &[]);
        with_x11(|x| x.resize_on_display(1280, 720, Some(60.0), None)).expect("initial resize");
        let agent_rect = with_x11(|x| x.configure_agent_screen(Some((640, 480))))
            .expect("enable agent screen")
            .expect("agent screen must be realized on Xvfb :96");
        assert_eq!(agent_rect, (1288, 728, 640, 480));
        // Verify barrier blocks motion past x=1280 while connection is alive, and that the
        // root itself extends past 1280 so root bounds alone cannot explain confinement.
        with_x11(|x| {
            use x11rb::protocol::xtest::ConnectionExt as _;
            assert_eq!(x.root_size()?, (1928, 1208));
            x.conn
                .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 1270, 360)?;
            x.sync()?;
            for _ in 0..20 {
                x.conn.xtest_fake_input(
                    x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    x.root,
                    5,
                    0,
                    0,
                )?;
            }
            x.sync()?;
            let qp = x.conn.query_pointer(x.root)?.reply()?;
            assert!(
                qp.root_x < 1280,
                "barrier should confine pointer below 1280, got {}",
                qp.root_x
            );
            Ok(())
        })
        .expect("verify active barrier");

        // Drop barrier_conn directly without sending DeletePointerBarrier and without dropping
        // or reconnecting the retained X11 session (no Drop::drop cleanup, no reap_retained_predecessors).
        // The X server's DestroyAll close-down mode must destroy the barriers on socket close so
        // motion across x=1280 succeeds immediately within the existing 1928x1208 root.
        with_x11(|x| {
            use x11rb::protocol::xtest::ConnectionExt as _;
            let bconn = x
                .barrier_conn
                .take()
                .expect("dedicated barrier connection must exist");
            x.pointer_barriers.clear();
            drop(bconn);
            std::thread::sleep(Duration::from_millis(50));
            x.sync()?;
            x.conn
                .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 1270, 360)?;
            x.sync()?;
            for _ in 0..20 {
                x.conn.xtest_fake_input(
                    x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    x.root,
                    5,
                    0,
                    0,
                )?;
            }
            x.sync()?;
            let qp = x.conn.query_pointer(x.root)?.reply()?;
            assert!(
                qp.root_x >= 1300,
                "stale barrier survived DestroyAll socket close at x={}",
                qp.root_x
            );
            Ok(())
        })
        .expect("verify DestroyAll destroyed barriers on barrier_conn close");
    }

    #[test]
    #[ignore = "requires XLibre Xvfb with pluggable RandR outputs on PATH"]
    fn pointer_warped_inside_user_output_on_shrink_xvfb_95() {
        if crate::http::testing::rerun_alone(
            "display::x11::tests::pointer_warped_inside_user_output_on_shrink_xvfb_95",
        ) {
            return;
        }
        let _xvfb = spawn_xvfb_for_test(":95", &[]);
        with_x11(|x| x.resize_on_display(1600, 900, Some(60.0), None)).expect("initial 1600x900");
        let agent_rect = with_x11(|x| x.configure_agent_screen(Some((640, 480))))
            .expect("enable agent screen")
            .expect("agent screen must be realized on Xvfb :95");
        assert_eq!(agent_rect, (1608, 908, 640, 480));
        // Park pointer near the old bottom-right edge of the user output.
        with_x11(|x| {
            x.conn
                .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 1580, 880)?;
            x.sync()
        })
        .expect("warp near edge");

        // Shrink user output to 1280x720 while agent screen stays active.
        with_x11(|x| x.resize_on_display(1280, 720, Some(60.0), None)).expect("shrink to 1280x720");
        with_x11(|x| {
            assert_eq!(x.read_agent_screen_prop()?, Some((1288, 728, 640, 480)));
            let (rw, rh) = x.root_size()?;
            assert!(
                rw >= 1928 && rh >= 1208,
                "root {rw}x{rh} must still span agent screen so only pointer warp clamps to 1280x720"
            );
            let qp = x.conn.query_pointer(x.root)?.reply()?;
            assert!(
                qp.root_x >= 0 && qp.root_x < 1280 && qp.root_y >= 0 && qp.root_y < 720,
                "pointer escaped user output on shrink to ({}, {})",
                qp.root_x,
                qp.root_y
            );
            Ok(())
        })
        .expect("verify pointer clamped inside user output");
    }

    #[test]
    #[ignore = "requires XLibre Xvfb with pluggable RandR outputs on PATH"]
    fn pointer_barriers_renewed_on_resize_with_one_spare_output_xvfb_94() {
        if crate::http::testing::rerun_alone(
            "display::x11::tests::pointer_barriers_renewed_on_resize_with_one_spare_output_xvfb_94",
        ) {
            return;
        }
        let _xvfb = spawn_xvfb_for_test(":94", &[]);
        with_x11(|x| x.resize_on_display(1024, 768, Some(60.0), None)).expect("initial resize");
        let agent_rect = with_x11(|x| x.configure_agent_screen(Some((640, 480))))
            .expect("enable agent screen")
            .expect("agent screen must be realized on Xvfb :94");
        assert_eq!(agent_rect, (1032, 776, 640, 480));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        rt.block_on(async {
            // Logical-monitor layout (the path taken when only 1 spare output exists and is
            // reserved for --agent-screen).
            let mut l1 = std::collections::BTreeMap::new();
            l1.insert(
                PRIMARY_DISPLAY.to_string(),
                crate::display::Layout {
                    x: 0,
                    y: 0,
                    w: 1024,
                    h: 768,
                },
            );
            l1.insert(
                "display2".to_string(),
                crate::display::Layout {
                    x: 1024,
                    y: 0,
                    w: 640,
                    h: 768,
                },
            );
            assert!(
                crate::display::monitors::apply_monitor_layout(&mut l1, 1664, 768, Some(60.0))
                    .await,
                "first dual layout"
            );

            // Resize wider to 1920x720: barriers must renew to the new x=1920 edge (not stay at 1664).
            let mut l2 = std::collections::BTreeMap::new();
            l2.insert(
                PRIMARY_DISPLAY.to_string(),
                crate::display::Layout {
                    x: 0,
                    y: 0,
                    w: 1280,
                    h: 720,
                },
            );
            l2.insert(
                "display2".to_string(),
                crate::display::Layout {
                    x: 1280,
                    y: 0,
                    w: 640,
                    h: 720,
                },
            );
            assert!(
                crate::display::monitors::apply_monitor_layout(&mut l2, 1920, 720, Some(60.0))
                    .await,
                "resized dual layout"
            );
        });

        with_x11(|x| {
            use x11rb::protocol::xtest::ConnectionExt as _;
            assert_eq!(x.read_agent_screen_prop()?, Some((1928, 728, 640, 480)));
            assert_eq!(x.root_size()?, (2568, 1208));
            // Pointer must cross the old x=1664 edge freely and be stopped at the new x=1920 edge.
            x.conn
                .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 1650, 360)?;
            x.sync()?;
            for _ in 0..70 {
                x.conn.xtest_fake_input(
                    x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    x.root,
                    5,
                    0,
                    0,
                )?;
            }
            x.sync()?;
            let qp = x.conn.query_pointer(x.root)?.reply()?;
            assert!(
                qp.root_x >= 1664 && qp.root_x < 1920,
                "expected pointer past old 1664 edge and confined below 1920, got {}",
                qp.root_x
            );
            Ok(())
        })
        .expect("verify barriers renewed on resize with 1 spare output");
    }
}
