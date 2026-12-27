/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! xdg-desktop-portal client: one `RemoteDesktop` (or `ScreenCast`) session on the session bus
//! that hands out the PipeWire streams of the host's monitors and takes input events for its
//! seat. Compositors without the privileged wlroots protocols (GNOME, KDE) expose both only this
//! way, through their portal backend, so this is the rung host capture falls to when the registry
//! lacks capture or virtual-input globals.
//!
//! Every portal call that ends in a `Response` signal is made through [`PortalSession::request`],
//! which subscribes to the request object the portal will answer on before calling, as the
//! handle-token convention requires; a consent dialog the backend shows blocks that call until
//! the user answers. Input notifications go to an input thread of the session's own, so no
//! caller waits on the bus round trip, and it makes each once the one before it is answered: the
//! frontend handles every method call on a thread pool, so two in flight together reach the
//! backend in either order (a click's release before its press, which leaves the button held).
//! Each public call runs its async zbus calls to completion with
//! [`zbus::block_on`] on the calling thread; between calls zbus drives the connection from a
//! helper thread of its own, so a `Response` that lands meanwhile is queued for the stream that
//! subscribed to it. A restore token the backend hands back is kept under the
//! user's state directory, so a session reopened to change the cursor mode, and every later
//! start on this machine, needs no second consent; a backend that hands out none (KDE) shows
//! no dialog to an unsandboxed app in the first place.
//!
//! A host with no monitor at all, as a headless GNOME Shell starts, has nothing a portal
//! session could share, and GNOME's backend asks through a dialog nobody can answer there. Where
//! Mutter's own `org.gnome.Mutter.RemoteDesktop` and `org.gnome.Mutter.ScreenCast` services offer
//! every method the session calls ([`mutter_session_offered`]), that host's one display goes to
//! them instead ([`PortalSession::open_mutter`]), the way xdg-desktop-portal-gnome forwards a
//! session, without its dialog and without a restore token: a remote-desktop session carries the
//! input and a screen-cast session linked to it records a virtual monitor, whose stream is read
//! through the user's own PipeWire socket. Mutter calls these interfaces private and keeps their
//! `Version` while methods come and go, so the methods themselves are read by introspection. The
//! virtual monitor is recorded as a platform monitor (`is-platform`), as the shell needs to treat
//! it as its screen. Its scale travels with its size, as a tag on the stream
//! (`pwcapture::scale_tag`). Mutter takes the pointer's absolute position in the stream's pixels.
//! The remote-desktop session carries the clipboard too, where it offers the methods for one
//! ([`MutterOffers::carries_clipboard`], `mutterclip`), since such a Mutter offers its clients no
//! data-control protocol.
//! Where the remote-desktop session offers `SetKeymap`, its keymap can be set for text the
//! host's layouts lack ([`MutterKeymap`], driven by `eiclient`).

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};

use zbus::export::futures_core::Stream;
use zbus::proxy::SignalStream;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Variant};

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";

pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;
pub const CURSOR_HIDDEN: u32 = 1;
pub const CURSOR_EMBEDDED: u32 = 2;
pub const CURSOR_METADATA: u32 = 4;
const SOURCE_MONITOR: u32 = 1;
pub const SOURCE_VIRTUAL: u32 = 4;
const PERSIST_UNTIL_REVOKED: u32 = 2;

type Options<'a> = HashMap<&'a str, Variant<'a>>;

/// A `Notify*` method for the input thread, and the call that makes it.
type NotifyCall<P = Proxy<'static>> = (&'static str, Box<dyn FnOnce(&P) + Send>);

const MOTION_ABSOLUTE: &str = "NotifyPointerMotionAbsolute";

const MUTTER_RD: &str = "org.gnome.Mutter.RemoteDesktop";
const MUTTER_RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const MUTTER_RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const MUTTER_SC: &str = "org.gnome.Mutter.ScreenCast";
const MUTTER_SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
const MUTTER_SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const MUTTER_SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";
/// Mutter's `NotifyPointerAxis` flag that closes a scroll series.
const MUTTER_AXIS_FINISH: u32 = 1;
/// How long a direct session waits for Mutter to name its stream's PipeWire node.
const MUTTER_STREAM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// The methods [`PortalSession::open_mutter`] calls, by the interface that carries them.
const MUTTER_METHODS: &[(&str, &[&str])] = &[
    (MUTTER_RD, &["CreateSession"]),
    (MUTTER_SC, &["CreateSession"]),
    (
        MUTTER_RD_SESSION,
        &[
            "Start",
            "Stop",
            "ConnectToEIS",
            "NotifyPointerMotionAbsolute",
            "NotifyPointerMotionRelative",
            "NotifyPointerButton",
            "NotifyPointerAxis",
            "NotifyPointerAxisDiscrete",
            "NotifyKeyboardKeysym",
            "NotifyKeyboardKeycode",
        ],
    ),
    (MUTTER_SC_SESSION, &["RecordVirtual", "Start", "Stop"]),
];

/// A method Mutter's remote-desktop session has had since the release (50) whose virtual monitors
/// take their scale from the stream (`pwcapture::scale_tag`), which no interface names, and the
/// one a direct session sets a keymap with ([`PortalSession::keymap_setter`]). Its presence is
/// the whole test: Mutter 50.1 leaves `KeymapCapabilities` empty while `SetKeymap` takes XKB.
const MUTTER_SCALES: &[(&str, &[&str])] = &[(MUTTER_RD_SESSION, &["SetKeymap"])];

/// The methods `mutterclip` calls on the remote-desktop session to carry its clipboard.
const MUTTER_CLIPBOARD: &[(&str, &[&str])] = &[(
    MUTTER_RD_SESSION,
    &[
        "EnableClipboard",
        "SetSelection",
        "SelectionRead",
        "SelectionWrite",
        "SelectionWriteDone",
    ],
)];

/// What a Mutter whose own session is offered ([`mutter_session_offered`]) does beyond the
/// methods every direct session calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MutterOffers {
    /// Its virtual monitors take their scale from the stream that consumes them.
    pub scales_monitor: bool,
    /// Its remote-desktop session carries the clipboard.
    pub carries_clipboard: bool,
}

/// Whether Mutter's own services on the session bus offer every method a direct session calls;
/// the error names what is missing, or the step that refused. The answer says what more that
/// Mutter does, each read from the methods its session offers.
///
/// The session interfaces exist only on a session, so a remote-desktop session and a
/// screen-cast session linked to it are created to be read, on a connection of their own:
/// neither adds a device or a monitor before `Start`, and Mutter, which refuses `Stop` to a
/// session not started, removes both when that connection closes. Mutter refuses `CreateSession` while the shell inhibits
/// remote access, as an ordinary desktop does, and that refusal is this answer.
pub fn mutter_session_offered() -> Result<MutterOffers, String> {
    zbus::block_on(async {
        let conn = Connection::session()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        for name in [MUTTER_RD, MUTTER_SC] {
            if !name_owned(&conn, name).await {
                return Err(format!("{name} has no owner on the session bus"));
            }
        }
        let services = introspect(&conn, MUTTER_RD, MUTTER_RD_PATH).await?
            + &introspect(&conn, MUTTER_SC, MUTTER_SC_PATH).await?;
        lacking(&services, &MUTTER_METHODS[..2])?;
        let rd = Proxy::new(&conn, MUTTER_RD, MUTTER_RD_PATH, MUTTER_RD)
            .await
            .map_err(|e| e.to_string())?;
        let path: OwnedObjectPath = rd
            .call("CreateSession", &())
            .await
            .map_err(|e| format!("Mutter RemoteDesktop.CreateSession: {e}"))?;
        let session = Proxy::new(&conn, MUTTER_RD, path.clone(), MUTTER_RD_SESSION)
            .await
            .map_err(|e| e.to_string())?;
        let sessions = async {
            let id: String = session
                .get_property("SessionId")
                .await
                .map_err(|e| format!("Mutter RemoteDesktop SessionId: {e}"))?;
            let mut props = Options::new();
            props.insert("remote-desktop-session-id", Variant::from(id));
            let sc = Proxy::new(&conn, MUTTER_SC, MUTTER_SC_PATH, MUTTER_SC)
                .await
                .map_err(|e| e.to_string())?;
            let linked: OwnedObjectPath = sc
                .call("CreateSession", &(props,))
                .await
                .map_err(|e| format!("Mutter ScreenCast.CreateSession: {e}"))?;
            Ok::<_, String>(
                introspect(&conn, MUTTER_RD, path.as_str()).await?
                    + &introspect(&conn, MUTTER_SC, linked.as_str()).await?,
            )
        }
        .await;
        let sessions = sessions?;
        lacking(&sessions, &MUTTER_METHODS[2..])?;
        Ok(MutterOffers {
            scales_monitor: lacking(&sessions, MUTTER_SCALES).is_ok(),
            carries_clipboard: lacking(&sessions, MUTTER_CLIPBOARD).is_ok(),
        })
    })
}

/// The introspection data of `path` on `dest`.
async fn introspect(conn: &Connection, dest: &str, path: &str) -> Result<String, String> {
    let proxy = Proxy::new(conn, dest, path, "org.freedesktop.DBus.Introspectable")
        .await
        .map_err(|e| e.to_string())?;
    proxy
        .call("Introspect", &())
        .await
        .map_err(|e| format!("{dest} {path} Introspect: {e}"))
}

/// The `wanted` methods introspection data `xml` lacks, each as `interface.method`, as the
/// error that names them.
fn lacking(xml: &str, wanted: &[(&str, &[&str])]) -> Result<(), String> {
    let mut missing = Vec::new();
    for (iface, methods) in wanted {
        let body = xml
            .split(&format!("<interface name=\"{iface}\">"))
            .nth(1)
            .and_then(|rest| rest.split("</interface>").next())
            .unwrap_or_default();
        for method in *methods {
            if !body.contains(&format!("<method name=\"{method}\"")) {
                missing.push(format!("{iface}.{method}"));
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("Mutter lacks {}", missing.join(", ")))
    }
}

/// The Mutter sessions behind a direct session: the remote-desktop one where it drives input,
/// the screen-cast one, and its virtual monitor's stream.
struct MutterDirect {
    remote: Option<Proxy<'static>>,
    screencast: Proxy<'static>,
    stream: String,
    /// Mutter's `Closed` on the session that drives the pair: the remote-desktop one where there
    /// is one, since a screen-cast session linked to it announces no end of its own.
    closed: Option<Mutex<SignalStream<'static>>>,
    /// Whether Mutter answered `Start`: it refuses `Stop` to a session not started.
    started: bool,
    /// Whether the remote-desktop session has `SetKeymap`, by its own introspection.
    set_keymap: bool,
}

/// A portal cursor mode bit as Mutter's `cursor-mode` value (hidden 0, embedded 1, metadata 2).
fn mutter_cursor_mode(mode: u32) -> u32 {
    match mode {
        CURSOR_HIDDEN => 0,
        CURSOR_METADATA => 2,
        _ => 1,
    }
}

/// One monitor stream the portal started: its PipeWire node and, where the backend says,
/// its logical position and size in the compositor's coordinate space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalStream {
    pub node_id: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
    /// The portal source type behind the stream (1 monitor, 2 window, 4 virtual), when sent.
    pub source_type: Option<u32>,
}

/// A started portal session: its streams, the devices it may drive, and the token that
/// restores it without a dialog.
pub struct PortalSession {
    conn: Connection,
    screencast: Proxy<'static>,
    remote: Option<Proxy<'static>>,
    session: OwnedObjectPath,
    pub streams: Vec<PortalStream>,
    pub devices: u32,
    /// The cursor mode the session streams with, as [`resolve_cursor_mode`] chose it.
    pub cursor_mode: u32,
    /// The `AvailableCursorModes` the portal offered when the session selected its sources;
    /// [`CURSOR_EMBEDDED`] alone for a session that captures nothing.
    pub cursor_modes: u32,
    pub restore_token: Option<String>,
    /// RemoteDesktop interface version, 0 when the session drives no input. `ConnectToEIS`
    /// exists from version 2.
    pub rd_version: u32,
    /// KDE's backend serves the session: it reads a smooth scroll's vertical axis negated.
    kde: bool,
    /// Mutter's remote-desktop service runs on the session bus, which every GNOME backend hands
    /// input to: it reads `NotifyPointerMotionAbsolute` in the stream's pixels, which
    /// xdg-desktop-portal-gnome passes the spec's logical point on as.
    pub mutter: bool,
    /// Whether dropping the session closes it on the portal: not while `open` still runs it
    /// inside its `zbus::block_on`, which a second one inside would panic on.
    armed: bool,
    /// The input thread's queue, from the first `Notify*` call on.
    notify_tx: OnceLock<mpsc::Sender<NotifyCall>>,
    /// Mutter's own sessions, where this one bypasses the portal ([`Self::open_mutter`]).
    direct: Option<MutterDirect>,
}

/// The `types` a session selects: every monitor, or one virtual monitor the compositor
/// creates for the session and removes with it.
pub fn source_types_options(virtual_only: bool) -> u32 {
    if virtual_only {
        SOURCE_VIRTUAL
    } else {
        SOURCE_MONITOR
    }
}

/// The cursor mode a session asking for `want` gets from a portal offering `available`
/// (`CURSOR_*` bits): `want` itself where offered, else the other mode that still shows a
/// cursor (an embedded cursor for metadata, metadata the consumer draws from for an embedded
/// one), then a hidden cursor, and an embedded one where the portal names no mode at all.
pub fn resolve_cursor_mode(want: u32, available: u32) -> u32 {
    [want, CURSOR_EMBEDDED, CURSOR_METADATA, CURSOR_HIDDEN]
        .into_iter()
        .find(|m| available & m != 0)
        .unwrap_or(CURSOR_EMBEDDED)
}

/// A `session_handle_token` no other session of this process has used.
fn next_session_token() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    format!(
        "pixelflux{}s{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn opt_u32(o: &mut Options<'_>, key: &'static str, v: u32) {
    o.insert(key, Variant::U32(v));
}

/// Whether `path` is absolute and free of `..`: the XDG Base Directory specification has a
/// relative path in its variables ignored.
fn sound_path(path: &std::path::Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

/// Where the portal's restore token lives between runs: `$XDG_STATE_HOME/pixelflux`, or
/// `~/.local/state/pixelflux` where that is unset or not absolute. A session on a virtual
/// monitor keeps its own (`virtual_only`): a token restores the selection it was handed out
/// for, so the two kinds of session would otherwise replace each other's on every start.
fn token_path(virtual_only: bool) -> Option<std::path::PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").map(std::path::PathBuf::from) {
        Some(dir) if sound_path(&dir) => dir,
        _ => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join(token_file(virtual_only)))
}

/// The restore token's file under the state directory, for a session on the host's monitors
/// or on a virtual monitor (`token_path`).
fn token_file(virtual_only: bool) -> &'static str {
    if virtual_only {
        "pixelflux/portal-virtual-restore-token"
    } else {
        "pixelflux/portal-restore-token"
    }
}

/// The restore token an earlier session of the same kind saved (`token_path`), if any.
pub fn saved_restore_token(virtual_only: bool) -> Option<String> {
    let path = token_path(virtual_only)?;
    if !sound_path(&path) {
        return None;
    }
    let token = std::fs::read_to_string(path).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Keep a restore token for the next session (a token is single-use, so the newest replaces
/// the one that opened this session).
pub fn save_restore_token(virtual_only: bool, token: &str) {
    let Some(path) = token_path(virtual_only) else {
        return;
    };
    if !sound_path(&path) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, token) {
        eprintln!(
            "[HostCapture] portal restore token not saved to {}: {e}",
            path.display()
        );
    }
}

/// Drop the saved restore token for this session kind. The portal spends a token when it
/// translates it in SelectSources/SelectDevices, so a failed attempt must not leave the spent
/// token behind for the next attempt.
pub fn clear_restore_token(virtual_only: bool) {
    let Some(path) = token_path(virtual_only) else {
        return;
    };
    if !sound_path(&path) {
        return;
    }
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "[HostCapture] portal restore token not removed from {}: {e}",
            path.display()
        );
    }
}

/// Add the saved token to a portal options map and drop the saved copy: the portal is about to
/// spend it, and a fresh token is only written once Start succeeds.
fn offer_restore_token(options: &mut Options<'_>, restore_token: Option<&str>, virtual_only: bool) {
    if let Some(t) = restore_token {
        options.insert("restore_token", Variant::from(t.to_string()));
        clear_restore_token(virtual_only);
    }
}

fn value_i32(v: &Variant<'_>) -> Option<i32> {
    match v {
        Variant::I32(x) => Some(*x),
        Variant::U32(x) => Some(*x as i32),
        Variant::Variant(inner) => value_i32(inner),
        _ => None,
    }
}

fn value_pair(v: &Variant<'_>) -> Option<(i32, i32)> {
    match v {
        Variant::Structure(s) if s.fields().len() == 2 => {
            Some((value_i32(&s.fields()[0])?, value_i32(&s.fields()[1])?))
        }
        Variant::Variant(inner) => value_pair(inner),
        _ => None,
    }
}

/// The `a(ua{sv})` stream list of a `Start` response.
fn parse_streams(v: &Variant<'_>) -> Vec<PortalStream> {
    let mut out = Vec::new();
    let Variant::Array(arr) = v else { return out };
    for item in arr.iter() {
        let Variant::Structure(s) = item else {
            continue;
        };
        let fields = s.fields();
        let Some(Variant::U32(node_id)) = fields.first() else {
            continue;
        };
        let mut stream = PortalStream {
            node_id: *node_id,
            position: None,
            size: None,
            source_type: None,
        };
        if let Some(Variant::Dict(d)) = fields.get(1) {
            for (k, val) in d.iter() {
                let Variant::Str(k) = k else { continue };
                match k.as_str() {
                    "position" => stream.position = value_pair(val),
                    "size" => stream.size = value_pair(val),
                    "source_type" => {
                        stream.source_type = match val {
                            Variant::U32(t) => Some(*t),
                            Variant::Variant(inner) => match &**inner {
                                Variant::U32(t) => Some(*t),
                                _ => None,
                            },
                            _ => None,
                        }
                    }
                    _ => {}
                }
            }
        }
        out.push(stream);
    }
    out
}

/// The next message of `stream`, or `None` once it ends.
async fn next_message<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// The next message of `stream`, or `None` once it ends or `within` has passed: a thread of its
/// own wakes the wait at the deadline, since zbus's runtime offers no timer.
async fn next_message_within<S: Stream + Unpin>(
    stream: &mut S,
    within: std::time::Duration,
) -> Option<S::Item> {
    let expired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut armed = false;
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(item) = Pin::new(&mut *stream).poll_next(cx) {
            return std::task::Poll::Ready(item);
        }
        if expired.load(Ordering::Acquire) {
            return std::task::Poll::Ready(None);
        }
        if !armed {
            armed = true;
            let (flag, waker) = (expired.clone(), cx.waker().clone());
            let _ = std::thread::Builder::new()
                .name("pf-mutter-wait".into())
                .spawn(move || {
                    std::thread::sleep(within);
                    flag.store(true, Ordering::Release);
                    waker.wake();
                });
        }
        std::task::Poll::Pending
    })
    .await
}

/// Whether `name` has an owner on the bus `conn` is on.
pub(crate) async fn name_owned(conn: &Connection, name: &str) -> bool {
    let Ok(bus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    bus.name_has_owner(name).await.unwrap_or(false)
}

impl PortalSession {
    /// Open and start a session. `devices` (`DEVICE_*` bits) selects what input the session
    /// drives — zero opens a plain ScreenCast session; `capture` asks for every monitor as its
    /// own stream with `cursor_mode` (`CURSOR_*`), downgraded to what the portal offers. The
    /// call returns once the portal (and any dialog it shows) has answered; a session the
    /// portal created before a later step failed is closed before the error returns.
    pub fn open(
        capture: bool,
        devices: u32,
        cursor_mode: u32,
        restore_token: Option<&str>,
    ) -> Result<Self, String> {
        zbus::block_on(async {
            let mut this = Self::connect(devices, cursor_mode).await?;
            if let Err(e) = this.start(capture, devices, restore_token, false).await {
                this.close().await;
                return Err(e);
            }
            this.armed = true;
            Ok(this)
        })
    }

    /// A capture-only session on one virtual monitor: the compositor creates the monitor
    /// for this session, sizes it to the format its stream is consumed at, and removes it
    /// when the session closes.
    pub fn open_virtual(cursor_mode: u32, restore_token: Option<&str>) -> Result<Self, String> {
        zbus::block_on(async {
            let mut this = Self::connect(0, cursor_mode).await?;
            if let Err(e) = this.start(true, 0, restore_token, true).await {
                this.close().await;
                return Err(e);
            }
            this.armed = true;
            Ok(this)
        })
    }

    /// The session bus and the portal interfaces a session with `devices` speaks to, before
    /// any session exists.
    async fn connect(devices: u32, cursor_mode: u32) -> Result<Self, String> {
        let conn = Connection::session()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        let screencast = Proxy::new(&conn, DESKTOP, DESKTOP_PATH, SCREENCAST_IFACE)
            .await
            .map_err(|e| e.to_string())?;
        let remote = if devices != 0 {
            Some(
                Proxy::new(&conn, DESKTOP, DESKTOP_PATH, REMOTE_DESKTOP_IFACE)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        Ok(Self {
            conn,
            screencast,
            remote,
            session: OwnedObjectPath::default(),
            streams: Vec::new(),
            devices: 0,
            cursor_mode,
            cursor_modes: CURSOR_EMBEDDED,
            restore_token: None,
            rd_version: 0,
            kde: false,
            mutter: false,
            armed: false,
            notify_tx: OnceLock::new(),
            direct: None,
        })
    }

    /// A session on a virtual monitor straight through Mutter's own API, for a host with no
    /// monitor where [`mutter_session_offered`]: a remote-desktop session where `devices`
    /// (`DEVICE_*` bits) asks for input, a screen-cast session linked to it, `RecordVirtual`,
    /// and `Start`, answered once Mutter names the stream's node. A session a later step failed
    /// in ends with the session's own connection, which Mutter answers by removing it; one
    /// already started is stopped first.
    pub fn open_mutter(devices: u32, cursor_mode: u32) -> Result<Self, String> {
        zbus::block_on(Self::connect_mutter(devices, cursor_mode))
    }

    /// The steps of [`Self::open_mutter`].
    async fn connect_mutter(devices: u32, cursor_mode: u32) -> Result<Self, String> {
        // Mutter answers each of these calls at once; one it never answers must not hold up input
        // or the clipboard for good.
        let conn = zbus::connection::Builder::session()
            .method_timeout(crate::wayland::wlclient::IO_TIMEOUT)
            .build()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        let remote = if devices != 0 {
            let rd = Proxy::new(&conn, MUTTER_RD, MUTTER_RD_PATH, MUTTER_RD)
                .await
                .map_err(|e| e.to_string())?;
            let path: OwnedObjectPath = rd
                .call("CreateSession", &())
                .await
                .map_err(|e| format!("Mutter RemoteDesktop.CreateSession: {e}"))?;
            Some(
                Proxy::new(&conn, MUTTER_RD, path, MUTTER_RD_SESSION)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        let mut this = Self {
            conn: conn.clone(),
            screencast: Proxy::new(&conn, MUTTER_SC, MUTTER_SC_PATH, MUTTER_SC)
                .await
                .map_err(|e| e.to_string())?,
            remote: remote.clone(),
            session: OwnedObjectPath::default(),
            streams: Vec::new(),
            devices: 0,
            cursor_mode,
            cursor_modes: CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA,
            restore_token: None,
            rd_version: 0,
            kde: false,
            mutter: false,
            armed: false,
            notify_tx: OnceLock::new(),
            direct: None,
        };
        match this.start_mutter(remote, devices).await {
            Ok(()) => {
                this.armed = true;
                Ok(this)
            }
            Err(e) => {
                if this.direct.as_ref().is_some_and(|d| d.started) {
                    this.close().await;
                }
                Err(e)
            }
        }
    }

    /// The steps of [`Self::connect_mutter`] after the remote-desktop session exists.
    async fn start_mutter(
        &mut self,
        remote: Option<Proxy<'static>>,
        devices: u32,
    ) -> Result<(), String> {
        let mut props = Options::new();
        if let Some(rd) = &remote {
            let id: String = rd
                .get_property("SessionId")
                .await
                .map_err(|e| format!("Mutter RemoteDesktop SessionId: {e}"))?;
            props.insert("remote-desktop-session-id", Variant::from(id));
        }
        let path: OwnedObjectPath = self
            .screencast
            .call("CreateSession", &(props,))
            .await
            .map_err(|e| format!("Mutter ScreenCast.CreateSession: {e}"))?;
        let screencast = Proxy::new(&self.conn, MUTTER_SC, path, MUTTER_SC_SESSION)
            .await
            .map_err(|e| e.to_string())?;
        self.direct = Some(MutterDirect {
            remote: remote.clone(),
            screencast: screencast.clone(),
            stream: String::new(),
            closed: None,
            started: false,
            set_keymap: false,
        });
        let mut options = Options::new();
        opt_u32(
            &mut options,
            "cursor-mode",
            mutter_cursor_mode(self.cursor_mode),
        );
        options.insert("is-platform", Variant::Bool(true));
        let stream: OwnedObjectPath = screencast
            .call("RecordVirtual", &(options,))
            .await
            .map_err(|e| format!("Mutter ScreenCast.RecordVirtual: {e}"))?;
        let stream_proxy = Proxy::new(&self.conn, MUTTER_SC, stream.clone(), MUTTER_SC_STREAM)
            .await
            .map_err(|e| e.to_string())?;
        let mut added = stream_proxy
            .receive_signal("PipeWireStreamAdded")
            .await
            .map_err(|e| e.to_string())?;
        let closed = remote
            .as_ref()
            .unwrap_or(&screencast)
            .receive_signal("Closed")
            .await
            .map_err(|e| e.to_string())?;
        if let Some(d) = self.direct.as_mut() {
            d.stream = stream.to_string();
            d.closed = Some(Mutex::new(closed));
        }
        match &remote {
            Some(rd) => rd.call::<_, _, ()>("Start", &()).await,
            None => screencast.call::<_, _, ()>("Start", &()).await,
        }
        .map_err(|e| format!("Mutter Start: {e}"))?;
        if let Some(d) = self.direct.as_mut() {
            d.started = true;
        }
        if let Some(rd) = &remote {
            let offered = introspect(&self.conn, MUTTER_RD, rd.path().as_str())
                .await
                .map(|xml| lacking(&xml, MUTTER_SCALES).is_ok());
            if let (Ok(offered), Some(d)) = (offered, self.direct.as_mut()) {
                d.set_keymap = offered;
            }
        }
        let msg = next_message_within(&mut added, MUTTER_STREAM_DEADLINE)
            .await
            .ok_or("Mutter named no PipeWire node for the virtual monitor")?;
        let (node_id,): (u32,) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("PipeWireStreamAdded: {e}"))?;
        let parameters: HashMap<String, OwnedVariant> = stream_proxy
            .get_property("Parameters")
            .await
            .unwrap_or_default();
        let pair = |key: &str| parameters.get(key).and_then(|v| value_pair(v));
        self.streams = vec![PortalStream {
            node_id,
            position: pair("position"),
            size: pair("size"),
            source_type: Some(SOURCE_VIRTUAL),
        }];
        if remote.is_some() {
            self.devices = devices & (DEVICE_KEYBOARD | DEVICE_POINTER);
            self.rd_version = 2;
        }
        Ok(())
    }

    /// Create the session, select its sources and devices, and start it (`open`).
    async fn start(
        &mut self,
        capture: bool,
        devices: u32,
        restore_token: Option<&str>,
        virtual_only: bool,
    ) -> Result<(), String> {
        let sc_version: u32 = self
            .screencast
            .get_property("version")
            .await
            .map_err(|e| format!("no ScreenCast portal: {e}"))?;
        let opener = self
            .remote
            .clone()
            .unwrap_or_else(|| self.screencast.clone());
        let rd_version: u32 = match &self.remote {
            Some(rd) => rd
                .get_property("version")
                .await
                .map_err(|e| format!("no RemoteDesktop portal: {e}"))?,
            None => 0,
        };
        self.rd_version = rd_version;
        let mut options = Options::new();
        options.insert("session_handle_token", Variant::from(next_session_token()));
        let (_, results) = self
            .request("CreateSession", options, async |o| {
                opener.call("CreateSession", &(o,)).await
            })
            .await?;
        let session = results
            .get("session_handle")
            .and_then(|v| match &**v {
                Variant::Str(s) => OwnedObjectPath::try_from(s.as_str()).ok(),
                Variant::ObjectPath(p) => Some(p.clone().into()),
                _ => None,
            })
            .ok_or("CreateSession returned no session handle")?;
        self.session = session;

        // Persistence rides SelectDevices on a remote-desktop session and SelectSources on a
        // plain screencast one; a backend without the option ignores it.
        let persist_on_sources = self.remote.is_none() && sc_version >= 4;
        let persist_on_devices = self.remote.is_some() && rd_version >= 2;
        if capture {
            let available: u32 = self
                .screencast
                .get_property("AvailableCursorModes")
                .await
                .unwrap_or(CURSOR_EMBEDDED);
            self.cursor_modes = available;
            self.cursor_mode = resolve_cursor_mode(self.cursor_mode, available);
            let mut options = Options::new();
            opt_u32(&mut options, "types", source_types_options(virtual_only));
            options.insert("multiple", Variant::Bool(!virtual_only));
            if sc_version >= 2 {
                opt_u32(&mut options, "cursor_mode", self.cursor_mode);
            }
            if persist_on_sources {
                opt_u32(&mut options, "persist_mode", PERSIST_UNTIL_REVOKED);
                offer_restore_token(&mut options, restore_token, virtual_only);
            }
            let (sc, session) = (self.screencast.clone(), self.session.clone());
            self.request("SelectSources", options, async |o| {
                sc.call("SelectSources", &(&session, o)).await
            })
            .await?;
        }
        if let Some(rd) = self.remote.clone() {
            let available: u32 = rd
                .get_property("AvailableDeviceTypes")
                .await
                .unwrap_or(DEVICE_KEYBOARD | DEVICE_POINTER);
            let mut options = Options::new();
            opt_u32(&mut options, "types", devices & available);
            if persist_on_devices {
                opt_u32(&mut options, "persist_mode", PERSIST_UNTIL_REVOKED);
                offer_restore_token(&mut options, restore_token, virtual_only);
            }
            let session = self.session.clone();
            self.request("SelectDevices", options, async |o| {
                rd.call("SelectDevices", &(&session, o)).await
            })
            .await?;
        }
        let session = self.session.clone();
        let (_, results) = self
            .request("Start", Options::new(), async |o| {
                opener.call("Start", &(&session, "", o)).await
            })
            .await?;
        if let Some(v) = results.get("streams") {
            self.streams = parse_streams(v);
        }
        if let Some(Variant::U32(d)) = results.get("devices").map(|v| &**v) {
            self.devices = *d;
        }
        if let Some(Variant::Str(t)) = results.get("restore_token").map(|v| &**v) {
            self.restore_token = Some(t.to_string());
            save_restore_token(virtual_only, t);
        }
        if capture && self.streams.is_empty() {
            return Err("the portal started no monitor stream".into());
        }
        // The backend has answered Start, so it runs by now; the frontend names none.
        self.kde = self.remote.is_some()
            && name_owned(&self.conn, "org.freedesktop.impl.portal.desktop.kde").await;
        self.mutter =
            self.remote.is_some() && name_owned(&self.conn, "org.gnome.Mutter.RemoteDesktop").await;
        Ok(())
    }

    /// Whether the ScreenCast portal offers virtual monitors (`AvailableSourceTypes`).
    pub fn virtual_available() -> bool {
        zbus::block_on(async {
            let Ok(conn) = Connection::session().await else {
                return false;
            };
            let Ok(screencast) = Proxy::new(&conn, DESKTOP, DESKTOP_PATH, SCREENCAST_IFACE).await
            else {
                return false;
            };
            screencast
                .get_property::<u32>("AvailableSourceTypes")
                .await
                .is_ok_and(|t| t & SOURCE_VIRTUAL != 0)
        })
    }

    /// Whether a ScreenCast portal answers on the session bus; the error says which step
    /// did not, since a bus nobody listens on and a portal without a backend read the same.
    pub fn probe() -> Result<(), String> {
        zbus::block_on(async {
            let conn = Connection::session()
                .await
                .map_err(|e| format!("session bus: {e}"))?;
            let screencast = Proxy::new(&conn, DESKTOP, DESKTOP_PATH, SCREENCAST_IFACE)
                .await
                .map_err(|e| e.to_string())?;
            screencast
                .get_property::<u32>("version")
                .await
                .map(|_| ())
                .map_err(|e| format!("no ScreenCast portal: {e}"))
        })
    }

    /// A method whose result arrives as a `Response` on a request object: subscribe to the
    /// request path the handle token names before the call `call` makes with the completed
    /// options, then wait for the answer.
    async fn request(
        &self,
        method: &str,
        mut options: Options<'_>,
        call: impl AsyncFnOnce(&Options<'_>) -> zbus::Result<OwnedObjectPath>,
    ) -> Result<(u32, HashMap<String, OwnedVariant>), String> {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        let token = format!(
            "pixelflux{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let sender = self
            .conn
            .unique_name()
            .ok_or("bus connection has no unique name")?
            .as_str()
            .to_string();
        let path = request_path(&sender, &token);
        options.insert("handle_token", Variant::from(token.clone()));
        let request = Proxy::new(&self.conn, DESKTOP, path.as_str(), REQUEST_IFACE)
            .await
            .map_err(|e| e.to_string())?;
        let mut responses = request
            .receive_signal("Response")
            .await
            .map_err(|e| e.to_string())?;
        let handle = call(&options).await.map_err(|e| format!("{method}: {e}"))?;
        if handle.as_str() != path {
            // A portal predating handle tokens answers on the path it returned.
            let request = Proxy::new(&self.conn, DESKTOP, handle.as_str(), REQUEST_IFACE)
                .await
                .map_err(|e| e.to_string())?;
            responses = request
                .receive_signal("Response")
                .await
                .map_err(|e| e.to_string())?;
        }
        let msg = next_message(&mut responses)
            .await
            .ok_or_else(|| format!("{method}: the request closed without a response"))?;
        let (code, results): (u32, HashMap<String, OwnedVariant>) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("{method}: {e}"))?;
        match code {
            0 => Ok((code, results)),
            1 => Err(format!("{method}: the user canceled the portal dialog")),
            _ => Err(format!("{method}: the portal refused (response {code})")),
        }
    }

    /// The session's `SetKeymap`: a direct session whose Mutter has it (50 and later), not a
    /// portal session, whose backend hands no keymap on. Only once the session is started, and
    /// on the session's own proxy, so every call comes from the connection that created the
    /// session, the peer Mutter may require to own it.
    pub(crate) fn keymap_setter(&self) -> Option<MutterKeymap> {
        let d = self.direct.as_ref().filter(|d| d.started && d.set_keymap)?;
        d.remote.clone().map(MutterKeymap)
    }

    /// Whether this session is driven by Mutter, directly or through GNOME's portal backend.
    pub(crate) fn on_mutter(&self) -> bool {
        self.mutter || self.direct.is_some()
    }

    /// Whether this session is Mutter's own ([`Self::open_mutter`]), not the portal's.
    pub(crate) fn mutter_own(&self) -> bool {
        self.direct.is_some()
    }

    /// Whether this session can hand out an EIS socket: a RemoteDesktop session (input was
    /// granted) on a backend new enough to carry `ConnectToEIS`.
    pub fn eis_capable(&self) -> bool {
        self.remote.is_some() && self.devices != 0 && self.rd_version >= 2
    }

    /// The EIS socket for this session's seat. A backend that answers hands input over libei
    /// from here on and refuses the `Notify*` methods, so this is called once, at open, and
    /// only when the injector is committed to. A direct session asks only once started, from
    /// the connection that created it, as for [`Self::keymap_setter`].
    pub fn connect_to_eis(&self) -> Result<OwnedFd, String> {
        let rd = self.remote.as_ref().ok_or("session drives no input")?;
        if let Some(d) = &self.direct {
            if !d.started {
                return Err("Mutter session not started".into());
            }
            let mut options = Options::new();
            opt_u32(&mut options, "device-types", self.devices);
            let fd: zbus::OwnedFd = zbus::block_on(rd.call("ConnectToEIS", &(options,)))
                .map_err(|e| format!("Mutter ConnectToEIS: {e}"))?;
            return Ok(fd.into());
        }
        let fd: zbus::OwnedFd =
            zbus::block_on(rd.call("ConnectToEIS", &(self.session.clone(), Options::new())))
                .map_err(|e| format!("ConnectToEIS: {e}"))?;
        Ok(fd.into())
    }

    /// The PipeWire connection the streams live on, opened by the portal with the node
    /// permissions of this session.
    ///
    /// A direct session has no portal to open one: its streams are read through the user's own
    /// PipeWire socket, `$PIPEWIRE_REMOTE` or `pipewire-0` under `XDG_RUNTIME_DIR`.
    pub fn open_pipewire_remote(&self) -> Result<OwnedFd, String> {
        if self.direct.is_some() {
            let dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is unset")?;
            let name = std::env::var_os("PIPEWIRE_REMOTE").unwrap_or_else(|| "pipewire-0".into());
            let path = std::path::Path::new(&dir).join(name);
            let stream = std::os::unix::net::UnixStream::connect(&path)
                .map_err(|e| format!("PipeWire at {}: {e}", path.display()))?;
            return Ok(stream.into());
        }
        let fd: zbus::OwnedFd = zbus::block_on(self.screencast.call(
            "OpenPipeWireRemote",
            &(self.session.clone(), Options::new()),
        ))
        .map_err(|e| format!("OpenPipeWireRemote: {e}"))?;
        Ok(fd.into())
    }

    /// Queue a `Notify*` call for the input thread, started by the first.
    fn notify<B>(&self, method: &'static str, args: B)
    where
        B: serde::Serialize + zbus::DynamicType + Send + 'static,
    {
        let Some(rd) = &self.remote else { return };
        let tx = self.notify_tx.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let rd = rd.clone();
            let _ = std::thread::Builder::new()
                .name("pf-portal-input".into())
                .spawn(move || notify_loop(rd, rx));
            tx
        });
        let _ = tx.send((
            method,
            Box::new(move |rd: &Proxy<'static>| {
                let _ = zbus::block_on(rd.call_method(method, &args));
            }),
        ));
    }

    /// Absolute pointer motion in the logical coordinate space of the stream `node`, the `size`
    /// it announced: the portal frontend refuses a point outside that size.
    pub fn pointer_motion_abs(&self, node: u32, x: f64, y: f64) {
        if let Some(d) = &self.direct {
            self.notify(MOTION_ABSOLUTE, (d.stream.clone(), x, y));
            return;
        }
        self.notify(
            MOTION_ABSOLUTE,
            (self.session.clone(), Options::new(), node, x, y),
        );
    }

    pub fn pointer_motion(&self, dx: f64, dy: f64) {
        if self.direct.is_some() {
            self.notify("NotifyPointerMotionRelative", (dx, dy));
            return;
        }
        self.notify(
            "NotifyPointerMotion",
            (self.session.clone(), Options::new(), dx, dy),
        );
    }

    /// Button by evdev code.
    pub fn pointer_button(&self, button: i32, pressed: bool) {
        if self.direct.is_some() {
            self.notify("NotifyPointerButton", (button, pressed));
            return;
        }
        self.notify(
            "NotifyPointerButton",
            (
                self.session.clone(),
                Options::new(),
                button,
                u32::from(pressed),
            ),
        );
    }

    /// Smooth scroll by logical pixels, positive down and right as on `wl_pointer`; `finish`
    /// closes the scroll series. KDE's backend negates the vertical axis it is handed and drops
    /// `finish` (xdg-desktop-portal-kde's `requestPointerAxis`, 5.27 through master), where
    /// GNOME's passes both on, so it is handed the axis negated.
    pub fn pointer_axis(&self, dx: f64, dy: f64, finish: bool) {
        if self.direct.is_some() {
            let flags = if finish { MUTTER_AXIS_FINISH } else { 0 };
            self.notify("NotifyPointerAxis", (dx, dy, flags));
            return;
        }
        let mut options = Options::new();
        options.insert("finish", Variant::Bool(finish));
        let dy = if self.kde { -dy } else { dy };
        self.notify("NotifyPointerAxis", (self.session.clone(), options, dx, dy));
    }

    /// Wheel steps: `axis` 0 vertical, 1 horizontal.
    pub fn pointer_axis_discrete(&self, axis: u32, steps: i32) {
        if self.direct.is_some() {
            self.notify("NotifyPointerAxisDiscrete", (axis, steps));
            return;
        }
        self.notify(
            "NotifyPointerAxisDiscrete",
            (self.session.clone(), Options::new(), axis, steps),
        );
    }

    pub fn keysym(&self, keysym: i32, pressed: bool) {
        if self.direct.is_some() {
            if let Ok(sym) = u32::try_from(keysym) {
                self.notify("NotifyKeyboardKeysym", (sym, pressed));
            }
            return;
        }
        self.notify(
            "NotifyKeyboardKeysym",
            (
                self.session.clone(),
                Options::new(),
                keysym,
                u32::from(pressed),
            ),
        );
    }

    /// Key by evdev keycode, in the host's own layout.
    pub fn keycode(&self, keycode: i32, pressed: bool) {
        if self.direct.is_some() {
            if let Ok(code) = u32::try_from(keycode) {
                self.notify("NotifyKeyboardKeycode", (code, pressed));
            }
            return;
        }
        self.notify(
            "NotifyKeyboardKeycode",
            (
                self.session.clone(),
                Options::new(),
                keycode,
                u32::from(pressed),
            ),
        );
    }
}

impl PortalSession {
    /// Mutter's own remote-desktop session behind a direct one, which carries the clipboard
    /// (`mutterclip`). None for a portal session, and for a direct one that drives no input.
    pub(crate) fn mutter_remote(&self) -> Option<Proxy<'static>> {
        self.direct.as_ref()?.remote.clone()
    }

    /// Whether Mutter has ended a direct session, as its "stop" button in GNOME's top bar does:
    /// the stream then only pauses, so nothing else says so. Never true of a portal session.
    pub fn ended(&self) -> bool {
        let Some(closed) = self.direct.as_ref().and_then(|d| d.closed.as_ref()) else {
            return false;
        };
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        Pin::new(&mut *closed.lock().unwrap())
            .poll_next(&mut cx)
            .is_ready()
    }

    /// Close the session on the portal, if one was created; a direct session stops Mutter's,
    /// which removes its virtual monitor.
    async fn close(&self) {
        if let Some(d) = &self.direct {
            let _ = match &d.remote {
                Some(rd) => rd.call_noreply("Stop", &()).await,
                None => d.screencast.call_noreply("Stop", &()).await,
            };
            return;
        }
        if let Ok(session) =
            Proxy::new(&self.conn, DESKTOP, self.session.as_str(), SESSION_IFACE).await
        {
            let _ = session.call_noreply("Close", &()).await;
        }
    }
}

/// The keymap text, NUL-terminated, in a memfd for `SetKeymap`, sealed against shrinking,
/// growing and writing so Mutter may map it while this side still holds it.
///
/// Not against further seals: Mutter 50.1 dereferences a null pointer on a keymap memfd that
/// already carries `F_SEAL_SEAL`, so the seal usually advised last crashes the Shell. The
/// three seals already make the content immutable.
pub(crate) fn keymap_memfd(text: &str) -> Result<OwnedFd, String> {
    use std::io::{Seek, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    let fd = crate::memfd_create(
        c"pixelflux-keymap",
        libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
    );
    if fd < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.write_all(text.as_bytes())
        .and_then(|()| file.write_all(&[0]))
        .and_then(|()| file.rewind())
        .map_err(|e| format!("write keymap memfd: {e}"))?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(format!(
            "seal keymap memfd: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(file.into())
}

/// The options of a `SetKeymap` call: an XKB keymap (`keymap-type` 0, `xkb-keymap-format` 1)
/// from `keymap`'s memfd that starts on its layout index, and is not locked; with no keymap,
/// none, which has Mutter put its own keymap back.
///
/// The layout index is the one the user is on: without it Mutter starts the keymap on its
/// first layout, so a user on their second one is switched back (measured on 50.1). A lock
/// would outlive a Selkies that died, and stop the user's own layout switching while it held.
fn set_keymap_options(keymap: Option<(&OwnedFd, u32)>) -> Options<'_> {
    let mut options = Options::new();
    if let Some((fd, layout)) = keymap {
        opt_u32(&mut options, "keymap-type", 0);
        opt_u32(&mut options, "xkb-keymap-format", 1);
        options.insert("xkb-keymap", Variant::from(zbus::Fd::from(fd)));
        opt_u32(&mut options, "xkb-keymap-layout-index", layout);
        options.insert("lock-keymap", Variant::Bool(false));
    }
    options
}

/// A direct session's `SetKeymap`, where its Mutter has one.
pub(crate) struct MutterKeymap(Proxy<'static>);

impl crate::wayland::eiclient::KeymapSetter for MutterKeymap {
    fn set(&self, keymap: Option<&str>, layout: u32) -> Result<(), String> {
        MutterKeymap::set(self, keymap, layout)
    }
}

impl MutterKeymap {
    /// Set `keymap` (XKB text) to start on layout `layout`, or give Mutter its own keymap back
    /// with `None`. Blocks until Mutter answers, which it does once the replacement keyboard
    /// is on the session's EIS seat.
    pub(crate) fn set(&self, keymap: Option<&str>, layout: u32) -> Result<(), String> {
        let fd = keymap.map(keymap_memfd).transpose()?;
        let options = set_keymap_options(fd.as_ref().map(|fd| (fd, layout)));
        zbus::block_on(self.0.call::<_, _, ()>("SetKeymap", &(options,)))
            .map_err(|e| format!("Mutter SetKeymap: {e}"))
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        if self.armed {
            zbus::block_on(self.close());
        }
    }
}

/// The input thread: each `Notify*` call once the one before it is answered, an absolute motion
/// with another queued behind it left out; it ends with the session's queue.
fn notify_loop<P>(rd: P, rx: mpsc::Receiver<NotifyCall<P>>) {
    let mut next = rx.recv().ok();
    while let Some((method, call)) = next.take() {
        next = rx.try_recv().ok();
        if method == MOTION_ABSOLUTE && next.as_ref().is_some_and(|(m, _)| *m == MOTION_ABSOLUTE) {
            continue;
        }
        call(&rd);
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

/// The request object the portal answers a call from `sender` with `token` on.
fn request_path(sender: &str, token: &str) -> String {
    format!(
        "{DESKTOP_PATH}/request/{}/{token}",
        sender.trim_start_matches(':').replace('.', "_")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Type as _;
    use zbus::wire::StructureBuilder;
    use zbus::{Array, Dict, Structure};

    /// A wanted mode the portal offers is taken; one it lacks falls to the other mode that
    /// still shows a cursor before a hidden one, and a portal naming no mode streams embedded.
    #[test]
    fn a_cursor_mode_the_portal_lacks_falls_to_one_that_still_shows_the_cursor() {
        let all = CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA;
        assert_eq!(resolve_cursor_mode(CURSOR_METADATA, all), CURSOR_METADATA);
        assert_eq!(resolve_cursor_mode(CURSOR_EMBEDDED, all), CURSOR_EMBEDDED);
        assert_eq!(
            resolve_cursor_mode(CURSOR_METADATA, CURSOR_HIDDEN | CURSOR_EMBEDDED),
            CURSOR_EMBEDDED
        );
        assert_eq!(
            resolve_cursor_mode(CURSOR_EMBEDDED, CURSOR_HIDDEN | CURSOR_METADATA),
            CURSOR_METADATA
        );
        assert_eq!(
            resolve_cursor_mode(CURSOR_METADATA, CURSOR_HIDDEN),
            CURSOR_HIDDEN
        );
        assert_eq!(resolve_cursor_mode(CURSOR_METADATA, 0), CURSOR_EMBEDDED);
    }

    fn stream_value(node: u32, props: Vec<(&'static str, Variant<'static>)>) -> Variant<'static> {
        let mut dict = Dict::new(<&str>::SIGNATURE, Variant::SIGNATURE);
        for (k, v) in props {
            dict.append(Variant::from(k), Variant::Variant(Box::new(v)))
                .unwrap();
        }
        let st: Structure = StructureBuilder::new()
            .add_field(node)
            .append_field(Variant::Dict(dict))
            .build()
            .unwrap();
        Variant::Structure(st)
    }

    /// Introspection data the way Mutter's services answer it: a method of a session's interface
    /// counts only within that interface's element, and a method missing from it is named.
    #[test]
    fn a_method_mutter_lacks_is_named_from_its_introspection() {
        let xml = r#"<node>
  <interface name="org.gnome.Mutter.ScreenCast.Session">
    <method name="Start">
    </method>
    <method name="Stop"/>
  </interface>
  <interface name="org.gnome.Mutter.ScreenCast.Stream">
    <method name="RecordVirtual">
    </method>
  </interface>
</node>"#;
        assert_eq!(
            lacking(xml, &[(MUTTER_SC_SESSION, &["Start", "Stop"])]),
            Ok(())
        );
        assert_eq!(
            lacking(xml, &[(MUTTER_SC_SESSION, &["RecordVirtual", "Start"])]),
            Err("Mutter lacks org.gnome.Mutter.ScreenCast.Session.RecordVirtual".into())
        );
        assert_eq!(
            lacking(xml, &[(MUTTER_SC, &["CreateSession"])]),
            Err("Mutter lacks org.gnome.Mutter.ScreenCast.CreateSession".into())
        );
        let session = |method| {
            format!(
                r#"<interface name="{MUTTER_RD_SESSION}"><method name="{method}"/></interface>"#
            )
        };
        assert!(lacking(&session("SetKeymap"), MUTTER_SCALES).is_ok());
        assert!(lacking(&session("NotifyKeyboardKeycode"), MUTTER_SCALES).is_err());
        let methods = |names: &[&str]| {
            let methods: String = names
                .iter()
                .map(|m| format!(r#"<method name="{m}"/>"#))
                .collect();
            format!(r#"<interface name="{MUTTER_RD_SESSION}">{methods}</interface>"#)
        };
        let clipboard = MUTTER_CLIPBOARD[0].1;
        assert!(lacking(&methods(clipboard), MUTTER_CLIPBOARD).is_ok());
        assert_eq!(
            lacking(&methods(&clipboard[1..]), MUTTER_CLIPBOARD),
            Err("Mutter lacks org.gnome.Mutter.RemoteDesktop.Session.EnableClipboard".into())
        );
        assert!(lacking(&session("SetKeymap"), MUTTER_CLIPBOARD).is_err());
    }

    /// Mutter 50.1 crashes on a keymap whose memfd already carries `F_SEAL_SEAL` (mutter#5283),
    /// so the keymap is sealed against change alone, and holds the text with its NUL.
    #[test]
    fn a_keymap_is_sealed_against_change_and_left_open_to_more_seals() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        let fd = keymap_memfd("xkb_keymap {};").expect("memfd");
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        assert_eq!(
            seals,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE
        );
        let mut text = String::new();
        std::fs::File::from(fd)
            .read_to_string(&mut text)
            .expect("read back");
        assert_eq!(text, "xkb_keymap {};\0");
    }

    /// A keymap is set to start on the layout the user is on, as XKB text, and never locked: a
    /// lock outlives a Selkies that died and stops the user's own layout switching. A reset
    /// sends no option at all, which gives the keymap back to Mutter's own policy.
    #[test]
    fn set_keymap_starts_on_the_active_layout_and_never_locks() {
        let fd = keymap_memfd("xkb_keymap {};").expect("memfd");
        let options = set_keymap_options(Some((&fd, 1)));
        assert_eq!(options.get("keymap-type"), Some(&Variant::U32(0)));
        assert_eq!(options.get("xkb-keymap-format"), Some(&Variant::U32(1)));
        assert_eq!(
            options.get("xkb-keymap-layout-index"),
            Some(&Variant::U32(1))
        );
        assert_eq!(options.get("lock-keymap"), Some(&Variant::Bool(false)));
        assert!(matches!(options.get("xkb-keymap"), Some(Variant::Fd(_))));
        assert!(set_keymap_options(None).is_empty());
    }

    /// Mutter numbers its cursor modes where the portal sets bits, so each bit maps to its value.
    #[test]
    fn a_portal_cursor_mode_reaches_mutter_as_its_own_value() {
        assert_eq!(mutter_cursor_mode(CURSOR_HIDDEN), 0);
        assert_eq!(mutter_cursor_mode(CURSOR_EMBEDDED), 1);
        assert_eq!(mutter_cursor_mode(CURSOR_METADATA), 2);
    }

    #[test]
    fn source_types_monitor_by_default() {
        assert_eq!(source_types_options(false), SOURCE_MONITOR);
    }

    #[test]
    fn source_types_virtual() {
        assert_eq!(source_types_options(true), SOURCE_VIRTUAL);
    }

    /// A virtual-monitor session keeps its restore token apart from the monitors' session, so
    /// neither start replaces the token the other restores with.
    #[test]
    fn a_virtual_session_keeps_its_own_restore_token() {
        assert_ne!(token_file(true), token_file(false));
    }

    #[test]
    fn session_tokens_are_unique() {
        assert_ne!(next_session_token(), next_session_token());
    }

    /// A `Start` response's stream list parses into node ids with the optional geometry, as
    /// KDE (size only) and GNOME (position and size) send it.
    #[test]
    fn streams_parse_with_and_without_geometry() {
        let kde = stream_value(
            113,
            vec![
                ("size", Variant::from((1280i32, 720i32))),
                ("source_type", Variant::U32(1)),
            ],
        );
        let gnome = stream_value(
            42,
            vec![
                ("position", Variant::from((1920i32, 0i32))),
                ("size", Variant::from((1280i32, 720i32))),
            ],
        );
        let mut arr = Array::new(&kde.value_signature().clone());
        arr.append(kde).unwrap();
        arr.append(gnome).unwrap();
        let streams = parse_streams(&Variant::Array(arr));
        assert_eq!(
            streams,
            vec![
                PortalStream {
                    node_id: 113,
                    position: None,
                    size: Some((1280, 720)),
                    source_type: Some(1),
                },
                PortalStream {
                    node_id: 42,
                    position: Some((1920, 0)),
                    size: Some((1280, 720)),
                    source_type: None,
                },
            ]
        );
    }

    /// The request path follows the handle-token convention: the sender's unique name with
    /// its colon dropped and dots turned to underscores, then the token.
    #[test]
    fn request_path_follows_the_handle_token_convention() {
        assert_eq!(
            request_path(":1.42", "pixelflux7_3"),
            "/org/freedesktop/portal/desktop/request/1_42/pixelflux7_3"
        );
    }

    /// The input thread makes its calls in the order queued, an absolute motion with another
    /// behind it left out, and ends once the session's queue is gone.
    #[test]
    fn notify_calls_keep_their_order_and_runs_of_motion_end_at_their_last() {
        type Seen = std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>;
        let (tx, rx) = mpsc::channel::<NotifyCall<Seen>>();
        for (method, tag) in [
            (MOTION_ABSOLUTE, "motion 1"),
            (MOTION_ABSOLUTE, "motion 2"),
            ("NotifyPointerButton", "press"),
            ("NotifyPointerButton", "release"),
            (MOTION_ABSOLUTE, "motion 3"),
            ("NotifyPointerMotion", "relative 1"),
            ("NotifyPointerMotion", "relative 2"),
            (MOTION_ABSOLUTE, "motion 4"),
        ] {
            let call = move |seen: &Seen| seen.borrow_mut().push(tag);
            tx.send((method, Box::new(call))).unwrap();
        }
        drop(tx);
        let seen = Seen::default();
        notify_loop(seen.clone(), rx);
        assert_eq!(
            *seen.borrow(),
            [
                "motion 2",
                "press",
                "release",
                "motion 3",
                "relative 1",
                "relative 2",
                "motion 4"
            ]
        );
    }
}
